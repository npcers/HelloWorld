//! WebDAV 插件：PROPFIND、带 Range 的 GET、PUT、MKCOL、DELETE、MOVE。
//!
//! 插件只搬运密文字节：网盘上看到的名字是随机名，目录名同样加密。
//! 上传先落到本机临时文件再整体 PUT（带 Content-Length，兼容不支持分块上传的网盘），传完即删。

mod client;
mod xml;

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

use fsc_plugin::{capability, Backend, Entry, QuotaResult, ReadError, Upload, UploadControl};

pub use client::{decode_path, normalize, Webdav};

#[derive(Default)]
pub struct WebdavBackend {
    client: Option<Webdav>,
}

impl WebdavBackend {
    fn client(&self) -> Result<&Webdav, String> {
        self.client.as_ref().ok_or_else(|| "还没有连接网盘".to_string())
    }
}

impl Backend for WebdavBackend {
    fn name(&self) -> &str {
        "WebDAV"
    }

    fn channel_id(&self) -> String {
        "webdav".to_string()
    }

    fn auth_methods(&self) -> Vec<fsc_plugin::AuthMethod> {
        use fsc_plugin::{AuthField, AuthMethod};
        vec![AuthMethod::Form {
            title: Some("账号登录".to_string()),
            fields: vec![
                AuthField {
                    key: "url".into(),
                    label: "WebDAV 地址".into(),
                    placeholder: Some("https://dav.example.com/remote.php/dav/files/我".into()),
                    secret: false,
                    required: true,
                },
                AuthField {
                    key: "username".into(),
                    label: "用户名".into(),
                    placeholder: None,
                    secret: false,
                    required: true,
                },
                AuthField {
                    key: "password".into(),
                    label: "密码".into(),
                    placeholder: None,
                    secret: true,
                    required: true,
                },
            ],
        }]
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn capabilities(&self) -> Vec<String> {
        [
            capability::READ_RANGE,
            capability::WRITE,
            capability::MKDIR,
            capability::REMOVE,
            capability::MOVE,
            capability::QUOTA,
            capability::UPLOAD_RESUMABLE,
        ]
        .iter()
        .map(|c| c.to_string())
        .collect()
    }

    fn connect(&mut self, url: &str, username: &str, password: &str) -> Result<(), String> {
        let client = Webdav::new(url, username, password)?;
        client.check()?;
        self.client = Some(client);
        Ok(())
    }

    fn auth(&self, op: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
        if op != fsc_plugin::auth_op::FORM_LOGIN {
            return Err(format!("未知认证操作：{op}"));
        }
        let field = |key: &str| -> String {
            params
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let url = field("url");
        let username = field("username");
        let password = params
            .get("password")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        if url.is_empty() {
            return Err("请填写 WebDAV 地址".to_string());
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("WebDAV 地址要以 http:// 或 https:// 开头".to_string());
        }
        let reply = fsc_plugin::AuthReply {
            status: "connected".to_string(),
            message: None,
            image: None,
            login_name: None,
            webview: None,
            account: Some(fsc_plugin::AccountSpec {
                url,
                username,
                password,
                extra: String::new(),
            }),
        };
        serde_json::to_value(reply).map_err(|e| e.to_string())
    }

    fn stat(&self, path: &str) -> Result<Entry, String> {
        self.client()?.stat(path)
    }

    fn list(&self, path: &str) -> Result<Vec<Entry>, String> {
        self.client()?.list(path)
    }

    fn read_range(&self, path: &str, offset: u64, length: u32) -> Result<Vec<u8>, ReadError> {
        self.client()
            .map_err(ReadError::Other)?
            .read_range(path, offset, length)
    }

    fn read_all(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), ReadError> {
        self.client()
            .map_err(ReadError::Other)?
            .read_all(path, sink)
    }

    fn create(&self, path: &str, size: u64) -> Result<Box<dyn Upload>, String> {
        let client = self.client()?.clone();
        let temp = std::env::temp_dir().join(format!(
            "fsc-upload-{}-{}.bin",
            std::process::id(),
            random_suffix()
        ));
        let file = File::create(&temp).map_err(|e| format!("创建临时文件失败：{e}"))?;
        Ok(Box::new(TempUpload {
            client,
            path: path.to_string(),
            size,
            written: 0,
            file: Some(file),
            temp,
        }))
    }

    fn mkdir(&self, path: &str) -> Result<(), String> {
        self.client()?.mkdir(path)
    }

    fn remove(&self, path: &str) -> Result<(), String> {
        self.client()?.remove(path)
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        self.client()?.rename(from, to)
    }

    fn quota(&self) -> Result<QuotaResult, String> {
        self.client()?.quota()
    }

    fn write_range(&self, path: &str, offset: u64, data: &[u8]) -> Result<(), String> {
        self.client()?.write_range(path, offset, data)
    }
}

struct TempUpload {
    client: Webdav,
    path: String,
    size: u64,
    written: u64,
    file: Option<File>,
    temp: PathBuf,
}

impl Write for TempUpload {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("上传已结束"))?;
        let n = file.write(buf)?;
        self.written += n as u64;
        // 写入本机临时文件的进度不报事件：它不带 handle，宿主取不出去，只会在事件队列里堆积。
        // 上传网盘的进度由 `UploadControl::progress` 报（finish_resumable）。
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

impl Upload for TempUpload {
    fn finish(mut self: Box<Self>) -> Result<(), String> {
        let mut file = self.file.take().ok_or("上传已结束")?;
        file.flush()
            .map_err(|e| format!("临时文件写入失败：{e}"))?;
        if self.written != self.size {
            let _ = std::fs::remove_file(&self.temp);
            return Err(format!(
                "上传字节数 {} 与声明的大小 {} 不一致",
                self.written, self.size
            ));
        }
        // 写句柄不能读，重新以只读打开再上传。
        let result = match File::open(&self.temp) {
            Ok(reader) => self.client.put_file(&self.path, reader, self.size),
            Err(e) => Err(format!("临时文件读取失败：{e}")),
        };
        let _ = std::fs::remove_file(&self.temp);
        result
    }

    /// 分段上传：每段之后核对，失败后续传，随时可以取消。
    fn finish_resumable(mut self: Box<Self>, mut control: UploadControl) -> Result<(), String> {
        let mut file = self.file.take().ok_or("上传已结束")?;
        file.flush()
            .map_err(|e| format!("临时文件写入失败：{e}"))?;
        drop(file);
        let result = if self.written != self.size {
            Err(format!(
                "上传字节数 {} 与声明的大小 {} 不一致",
                self.written, self.size
            ))
        } else {
            self.client.put_resumable(
                &self.path,
                &self.temp,
                self.size,
                &control.cancel,
                &mut |done| (control.progress)(done, self.size),
            )
        };
        let _ = std::fs::remove_file(&self.temp);
        result
    }
}

impl Drop for TempUpload {
    fn drop(&mut self) {
        // 没有提交就丢弃：临时文件不能留在盘上。
        if self.file.take().is_some() {
            let _ = std::fs::remove_file(&self.temp);
        }
    }
}

fn random_suffix() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
