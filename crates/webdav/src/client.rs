// WebDAV 客户端：PROPFIND、带 Range 的 GET、PUT、MKCOL、DELETE、MOVE。
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine;
use fsc_plugin::{Entry, EntryKind, QuotaResult, ReadError};

use crate::xml::parse_multistatus;

const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/><D:getcontentlength/><D:getlastmodified/></D:prop></D:propfind>"#;
const QUOTA_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop><D:quota-used-bytes/><D:quota-available-bytes/></D:prop></D:propfind>"#;
const XML_TYPE: &str = "application/xml; charset=utf-8";

/// 网络层面失败后的重试次数（含首次）。
const RETRIES: usize = 3;

/// 分段上传的一段有多大。
const SEGMENT: u64 = 1024 * 1024;
/// 分段上传连续失败多少次就放弃（每次失败后都从网盘上已有的长度续传）。
const SEGMENT_RETRIES: usize = 5;

/// 弱网重试：只重试网络层面的失败，状态码错误与“不支持区间读取”直接返回。
fn with_retry<T>(mut op: impl FnMut() -> Result<T, ReadError>) -> Result<T, ReadError> {
    let mut attempt = 1usize;
    loop {
        match op() {
            Err(ReadError::Network(message)) if attempt < RETRIES => {
                eprintln!("[webdav] 第 {attempt} 次失败（{message}），稍后重试");
                std::thread::sleep(Duration::from_millis(500 * attempt as u64));
                attempt += 1;
            }
            other => return other,
        }
    }
}

enum Body<'a> {
    None,
    Bytes(&'a [u8]),
    File(File, u64),
    /// 任意来源的一段数据，声明的长度由调用方保证。
    Reader(Box<dyn Read>, u64),
}

/// 分段上传里一段的结果。
enum SegmentError {
    /// 网盘不接受带 Content-Range 的 PUT。
    Unsupported,
    /// 再试也没用的失败（没权限、空间不足、路径不对）。
    Fatal(String),
    /// 可能只是网络抖了：按网盘上已有的长度续传。
    Failed(String),
}

#[derive(Clone)]
pub struct Webdav {
    base: String,
    agent: ureq::Agent,
    /// 不跟随重定向的连接：DELETE、MOVE、PROPFIND 用，理由见 `run_strict`。
    strict: ureq::Agent,
    auth: Option<String>,
}

impl Webdav {
    pub fn new(url: &str, username: &str, password: &str) -> Result<Self, String> {
        let base = url.trim().trim_end_matches('/').to_string();
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err("网盘地址要以 http:// 或 https:// 开头".to_string());
        }
        let builder = || -> Result<ureq::AgentBuilder, String> {
            let mut builder = ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(20))
                .timeout_read(Duration::from_secs(60))
                .timeout_write(Duration::from_secs(60));
            #[cfg(feature = "tls-native")]
            {
                // ureq 不会默认启用 native-tls：必须把连接器显式交给它，否则 https 一律报“没有 TLS 后端”。
                // 用系统证书（Windows 证书库），装进去的私有根证书也认。
                let connector =
                    native_tls::TlsConnector::new().map_err(|e| format!("初始化 TLS 失败：{e}"))?;
                builder = builder.tls_connector(std::sync::Arc::new(connector));
            }
            Ok(builder)
        };
        let agent = builder()?.build();
        let strict = builder()?.redirects(0).build();
        let auth = if username.is_empty() {
            None
        } else {
            let raw = format!("{username}:{password}");
            Some(format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(raw)
            ))
        };
        Ok(Self {
            base,
            agent,
            strict,
            auth,
        })
    }

    /// 发请求并返回状态码与应答体；非 2xx 也照常返回，由调用方按状态码判断。
    fn run(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Body,
    ) -> Result<(u16, Box<dyn Read>), String> {
        self.run_with(&self.agent, method, url, headers, body)
    }

    fn run_with(
        &self,
        agent: &ureq::Agent,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Body,
    ) -> Result<(u16, Box<dyn Read>), String> {
        let mut request = agent.request(method, url);
        for (key, value) in headers {
            request = request.set(key, value);
        }
        if let Some(auth) = &self.auth {
            request = request.set("Authorization", auth);
        }
        let result = match body {
            Body::None => request.call(),
            Body::Bytes(bytes) => request.send_bytes(bytes),
            Body::File(file, size) => request
                .set("Content-Length", &size.to_string())
                .send(file),
            Body::Reader(reader, size) => request
                .set("Content-Length", &size.to_string())
                .send(reader),
        };
        match result {
            Ok(response) => {
                let status = response.status();
                Ok((status, response.into_reader()))
            }
            Err(ureq::Error::Status(status, response)) => Ok((status, response.into_reader())),
            Err(ureq::Error::Transport(e)) => Err(format!("网络错误：{e}")),
        }
    }

    fn url(&self, path: &str, dir: bool) -> String {
        let mut out = String::with_capacity(self.base.len() + path.len() + 1);
        out.push_str(&self.base);
        for segment in normalize(path).split('/').filter(|s| !s.is_empty()) {
            out.push('/');
            encode_segment(&mut out, segment);
        }
        if dir && !out.ends_with('/') {
            out.push('/');
        }
        out
    }

    fn propfind(
        &self,
        path: &str,
        dir: bool,
        depth: &str,
        body: &'static str,
    ) -> Result<Vec<crate::xml::DavProp>, String> {
        let result = with_retry(|| {
            let ask = |dir: bool| {
                self.run_with(
                    &self.strict,
                    "PROPFIND",
                    &self.url(path, dir),
                    &[("Depth", depth), ("Content-Type", XML_TYPE)],
                    Body::Bytes(body.as_bytes()),
                )
                .map_err(ReadError::Network)
            };
            // 查单个条目时地址不带尾部斜杠：是目录就会被 301，改用带斜杠的地址再查一次。
            let (status, mut reader) = if dir { ask(true)? } else { self.run_strict(ask)? };
            if status != 207 {
                return Err(ReadError::Other(status_error(status)));
            }
            let mut xml = String::new();
            reader
                .read_to_string(&mut xml)
                .map_err(|e| ReadError::Network(format!("读取网盘应答失败：{e}")))?;
            parse_multistatus(&xml).map_err(ReadError::Other)
        });
        result.map_err(|e| e.to_string())
    }

    /// 验证地址与凭据：根目录必须能列出。
    pub fn check(&self) -> Result<(), String> {
        self.stat_at("/", true).map(|_| ())
    }

    /// 查一个文件或目录的信息。查文件时地址不能带尾部斜杠（真服务器对“文件 + 斜杠”返回 400）；
    /// 目录地址不带斜杠时会被 301，`propfind` 收到 3xx 会改用带斜杠的地址重查。
    pub fn stat(&self, path: &str) -> Result<Entry, String> {
        self.stat_at(path, false)
    }

    fn stat_at(&self, path: &str, dir: bool) -> Result<Entry, String> {
        let path = check_path(path)?;
        let props = self.propfind(&path, dir, "0", PROPFIND_BODY)?;
        let prop = props
            .into_iter()
            .next()
            .ok_or("网盘没有返回该路径的信息")?;
        Ok(entry_of(&prop))
    }

    pub fn list(&self, path: &str) -> Result<Vec<Entry>, String> {
        let path = check_path(path)?;
        let full = self.url(&path, true);
        let full_path = decode_path(path_of(&full));
        let props = self.propfind(&path, true, "1", PROPFIND_BODY)?;
        let mut entries = Vec::new();
        for prop in &props {
            let href = decode_path(&prop.href);
            let trimmed = href.trim_end_matches('/');
            let name = trimmed.rsplit('/').next().unwrap_or_default();
            // 列表里会包含目录自己，跳过它。
            if name.is_empty()
                || trimmed == full_path.trim_end_matches('/')
                || trimmed == path.as_str()
            {
                continue;
            }
            entries.push(Entry {
                name: name.to_string(),
                kind: if prop.is_dir {
                    EntryKind::Dir
                } else {
                    EntryKind::File
                },
                size: prop.size.unwrap_or(0),
                mtime: prop.mtime.unwrap_or(0),
            });
        }
        Ok(entries)
    }

    /// 读一段：最多 `length` 字节，读到文件末尾就少给。
    pub fn read_range(&self, path: &str, offset: u64, length: u32) -> Result<Vec<u8>, ReadError> {
        let path = check_path(path).map_err(ReadError::Other)?;
        let path = path.as_str();
        with_retry(|| {
            if length == 0 {
                return Ok(Vec::new());
            }
            let end = offset + length as u64 - 1;
            let range = format!("bytes={offset}-{end}");
            let (status, reader) = self
                .run(
                    "GET",
                    &self.url(path, false),
                    &[("Range", &range)],
                    Body::None,
                )
                .map_err(ReadError::Network)?;
            match status {
                206 => {
                    let mut reader = reader;
                    let mut out = Vec::with_capacity(length as usize);
                    {
                        let mut limited = (&mut reader).take(length as u64);
                        limited.read_to_end(&mut out).map_err(|e| {
                            ReadError::Network(format!("读取网盘数据失败：{e}"))
                        })?;
                    }
                    // 关键：把响应体读到 EOF（正常剩 0 字节），ureq 才会把连接放回连接池；
                    // 否则每次区间读都新建 TLS 连接，慢网盘上每个请求要多花几秒。
                    drain(&mut *reader);
                    Ok(out)
                }
                200 if offset == 0 => {
                    read_up_to(reader, length as usize).map_err(ReadError::Network)
                }
                200 => Err(ReadError::NoRange),
                416 => Ok(Vec::new()),
                code => Err(ReadError::Other(status_error(code))),
            }
        })
    }

    /// 整文件读取：不带 Range，边读边交给 sink；服务器不支持区间读取时用。
    ///
    /// sink 是按顺序追加写的：已经交出过数据就不能从头重试，否则重发的数据会接在后面。
    pub fn read_all(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), ReadError> {
        let path = check_path(path).map_err(ReadError::Other)?;
        let path = path.as_str();
        let mut sent = false;
        with_retry(|| {
            let (status, mut reader) = self
                .run("GET", &self.url(path, false), &[], Body::None)
                .map_err(ReadError::Network)?;
            if status != 200 {
                return Err(ReadError::Other(status_error(status)));
            }
            let mut buf = vec![0u8; 1024 * 1024];
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(n) => n,
                    Err(e) => {
                        let message = format!("读取网盘数据失败：{e}");
                        return Err(if sent {
                            ReadError::Other(message)
                        } else {
                            ReadError::Network(message)
                        });
                    }
                };
                if n == 0 {
                    break;
                }
                sink(&buf[..n]).map_err(ReadError::Other)?;
                sent = true;
            }
            Ok(())
        })
    }

    /// 上传一个本地文件：声明大小后整体 PUT。
    pub fn put_file(&self, path: &str, file: File, size: u64) -> Result<(), String> {
        let path = check_path(path)?;
        let path = path.as_str();
        let (status, mut reader) = self.run(
            "PUT",
            &self.url(path, false),
            &[("Content-Type", "application/octet-stream")],
            Body::File(file, size),
        )?;
        drain(&mut *reader);
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(status_error(status))
        }
    }

    /// 分段上传一个本地文件：每段带 `Content-Range`，每段之后核对网盘上的长度，
    /// 失败后从网盘上已有的长度续传；网盘不接受区间写就退回整体 PUT。
    ///
    /// 失败或取消时尽力删掉网盘上的半截文件。`progress` 在每段确认后报告已上传的字节数。
    pub fn put_resumable(
        &self,
        path: &str,
        file: &Path,
        size: u64,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64),
    ) -> Result<(), String> {
        let path = check_path(path)?;
        let path = path.as_str();
        let url = self.url(path, false);
        // 上一次失败可能留下了半截文件：从网盘上已有的长度接着传。
        let mut offset = self.remote_size(path).min(size);
        let mut segmented = true;
        let mut failures = 0usize;
        while segmented && offset < size {
            if cancel.load(Ordering::Relaxed) {
                self.discard(path);
                return Err("已取消".to_string());
            }
            let end = (offset + SEGMENT).min(size) - 1;
            match self.put_range(&url, file, offset, end, size) {
                Ok(()) => {
                    // 核对：网盘上的长度要正好接上这一段。
                    let now = self.remote_size(path);
                    if now == end + 1 || (now > end + 1 && now <= size) {
                        offset = now;
                        failures = 0;
                        progress(offset);
                    } else {
                        // 网盘没有按区间写：分段不可靠，退回整体上传。
                        segmented = false;
                    }
                }
                Err(SegmentError::Unsupported) => segmented = false,
                Err(SegmentError::Fatal(message)) => {
                    self.discard(path);
                    return Err(message);
                }
                Err(SegmentError::Failed(message)) => {
                    failures += 1;
                    if failures > SEGMENT_RETRIES {
                        self.discard(path);
                        return Err(message);
                    }
                    // 断点续传：网盘上已经有多少，就从那里接着传。
                    offset = self.remote_size(path).min(size);
                    std::thread::sleep(Duration::from_millis(500 * failures as u64));
                }
            }
        }
        if segmented && self.remote_size(path) == size {
            return Ok(());
        }
        // 整体上传：不带 Content-Range，网盘上有半截文件也会被覆盖掉。
        if cancel.load(Ordering::Relaxed) {
            self.discard(path);
            return Err("已取消".to_string());
        }
        let result = (|| {
            let reader = File::open(file).map_err(|e| format!("临时文件读取失败：{e}"))?;
            self.put_file(path, reader, size)?;
            if self.remote_size(path) != size {
                return Err("上传后网盘上的大小与本地不一致".to_string());
            }
            Ok(())
        })();
        if result.is_err() {
            self.discard(path);
        }
        result
    }

    /// 写文件的一段：带 `Content-Range`，从 `start` 写到 `end`（含）。
    fn put_range(
        &self,
        url: &str,
        file: &Path,
        start: u64,
        end: u64,
        total: u64,
    ) -> Result<(), SegmentError> {
        let mut handle = File::open(file)
            .map_err(|e| SegmentError::Fatal(format!("临时文件读取失败：{e}")))?;
        handle
            .seek(SeekFrom::Start(start))
            .map_err(|e| SegmentError::Fatal(e.to_string()))?;
        let len = end - start + 1;
        let range = format!("bytes {start}-{end}/{total}");
        let (status, mut reader) = self
            .run(
                "PUT",
                url,
                &[
                    ("Content-Type", "application/octet-stream"),
                    ("Content-Range", &range),
                ],
                Body::Reader(Box::new(handle.take(len)), len),
            )
            .map_err(SegmentError::Failed)?;
        drain(&mut *reader);
        match status {
            200..=299 => Ok(()),
            // 不认识 Content-Range，或不接受这种写法。
            400 | 405 | 411 | 416 | 501 => Err(SegmentError::Unsupported),
            401 | 403 | 404 | 507 => Err(SegmentError::Fatal(status_error(status))),
            _ => Err(SegmentError::Failed(status_error(status))),
        }
    }

    /// 网盘上这个文件现在有多长；不存在或查不到都当 0。
    fn remote_size(&self, path: &str) -> u64 {
        self.stat(path).map(|entry| entry.size).unwrap_or(0)
    }

    /// 半截密文不能留在网盘上；删不掉也没办法。
    fn discard(&self, path: &str) {
        let _ = self.remove(path);
    }

    /// 改写文件里的一段（长度不变）：带 `Content-Range` 的 PUT，写完再读回来核对。
    /// 网盘收下请求却没按区间写时返回错误，调用方据此退回整文件重传。
    pub fn write_range(&self, path: &str, offset: u64, data: &[u8]) -> Result<(), String> {
        let path = check_path(path)?;
        let path = path.as_str();
        let total = self.stat(path)?.size;
        if offset + data.len() as u64 > total {
            return Err("改写的区间超出了文件范围".to_string());
        }
        let end = offset + data.len() as u64 - 1;
        let range = format!("bytes {offset}-{end}/{total}");
        let (status, mut reader) = self.run(
            "PUT",
            &self.url(path, false),
            &[
                ("Content-Type", "application/octet-stream"),
                ("Content-Range", &range),
            ],
            Body::Bytes(data),
        )?;
        drain(&mut *reader);
        if !(200..300).contains(&status) {
            return Err(status_error(status));
        }
        let back = self
            .read_range(path, offset, data.len() as u32)
            .map_err(|e| e.to_string())?;
        if back != data {
            return Err("网盘没有按区间改写".to_string());
        }
        Ok(())
    }

    pub fn mkdir(&self, path: &str) -> Result<(), String> {
        let path = check_path(path)?;
        let path = path.as_str();
        let (status, mut reader) = self.run("MKCOL", &self.url(path, true), &[], Body::None)?;
        drain(&mut *reader);
        if (200..300).contains(&status) {
            Ok(())
        } else if status == 405 {
            Err("目录已存在".to_string())
        } else {
            Err(status_error(status))
        }
    }

    /// 发一个不能交给 ureq 自动跟随重定向的请求（DELETE、MOVE、PROPFIND）。
    ///
    /// ureq 遇到 301/302/303 会把非 GET/HEAD 的请求改成 GET、丢掉认证头再发一次，结果是 401；
    /// 目录地址不带尾部斜杠时网盘正是这样重定向的。`send` 的参数是“地址带不带尾部斜杠”：
    /// 收到 3xx 就改用带尾部斜杠的地址重发一次。
    fn run_strict<T, E>(
        &self,
        mut send: impl FnMut(bool) -> Result<(u16, T), E>,
    ) -> Result<(u16, T), E> {
        let (status, value) = send(false)?;
        if (300..400).contains(&status) {
            return send(true);
        }
        Ok((status, value))
    }

    pub fn remove(&self, path: &str) -> Result<(), String> {
        let path = check_path(path)?;
        let path = path.as_str();
        let (status, mut reader) = self.run_strict(|dir| {
            self.run_with(
                &self.strict,
                "DELETE",
                &self.url(path, dir),
                &[],
                Body::None,
            )
        })?;
        drain(&mut *reader);
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(status_error(status))
        }
    }

    pub fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let from = check_path(from)?;
        let from = from.as_str();
        let to = check_path(to)?;
        let to = to.as_str();
        let (status, mut reader) = self.run_strict(|dir| {
            let destination = self.url(to, dir);
            self.run_with(
                &self.strict,
                "MOVE",
                &self.url(from, dir),
                &[("Destination", &destination), ("Overwrite", "T")],
                Body::None,
            )
        })?;
        drain(&mut *reader);
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(status_error(status))
        }
    }

    pub fn quota(&self) -> Result<QuotaResult, String> {
        let props = self.propfind("/", true, "0", QUOTA_BODY)?;
        let prop = props.into_iter().next().ok_or("网盘没有返回配额信息")?;
        let total = match (prop.quota_used, prop.quota_available) {
            (Some(used), Some(available)) => Some(used + available),
            _ => None,
        };
        Ok(QuotaResult {
            used: prop.quota_used,
            total,
        })
    }
}

/// 完整地址里的路径部分：去掉协议与主机。
fn path_of(url: &str) -> &str {
    match url.split_once("://") {
        Some((_, rest)) => match rest.find('/') {
            Some(index) => &rest[index..],
            None => "/",
        },
        None => url,
    }
}

fn entry_of(prop: &crate::xml::DavProp) -> Entry {
    let href = decode_path(&prop.href);
    let trimmed = href.trim_end_matches('/');
    Entry {
        name: trimmed.rsplit('/').next().unwrap_or_default().to_string(),
        kind: if prop.is_dir || prop.href.ends_with('/') {
            EntryKind::Dir
        } else {
            EntryKind::File
        },
        size: prop.size.unwrap_or(0),
        mtime: prop.mtime.unwrap_or(0),
    }
}

fn read_up_to(reader: Box<dyn Read>, n: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(n);
    reader
        .take(n as u64)
        .read_to_end(&mut out)
        .map_err(|e| format!("读取网盘数据失败：{e}"))?;
    Ok(out)
}

/// 把响应体读到 EOF 后丢弃：ureq 只有看到读完才会把连接放回连接池。
fn drain(reader: &mut dyn Read) {
    let mut sink = [0u8; 512];
    for _ in 0..64 {
        match reader.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(_) => continue,
        }
    }
}

fn status_error(code: u16) -> String {
    match code {
        401 => "用户名或密码不对（401）".to_string(),
        403 => "没有权限（403）".to_string(),
        404 => "路径不存在（404）".to_string(),
        405 => "网盘不允许该操作（405）".to_string(),
        409 => "父目录不存在（409）".to_string(),
        507 => "网盘空间不足（507）".to_string(),
        _ => format!("网盘返回 HTTP {code}"),
    }
}

/// 校验并规范化路径：拒绝 `..` 路径段（防穿越），忽略 `.` 段，去重斜杠（根目录保留为 `/`）。
pub fn check_path(path: &str) -> Result<String, String> {
    let mut out = String::with_capacity(path.len() + 1);
    for segment in path.split('/').filter(|s| !s.is_empty()) {
        if segment == ".." {
            return Err("路径不能包含 ..".to_string());
        }
        if segment == "." {
            continue;
        }
        out.push('/');
        out.push_str(segment);
    }
    if out.is_empty() {
        out.push('/');
    }
    Ok(out)
}

/// 绝对路径、去重斜杠、去掉结尾斜杠（根目录保留为 `/`）。
pub fn normalize(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 1);
    for segment in path.split('/').filter(|s| !s.is_empty()) {
        out.push('/');
        out.push_str(segment);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

fn encode_segment(out: &mut String, segment: &str) {
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
}

pub fn decode_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&path[i + 1..i + 3], 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths() {
        assert_eq!(normalize(""), "/");
        assert_eq!(normalize("/"), "/");
        assert_eq!(normalize("a//b/"), "/a/b");
        assert_eq!(normalize("/a/b/c"), "/a/b/c");
        assert_eq!(check_path("/a/./b/").unwrap(), "/a/b");
        assert_eq!(check_path("").unwrap(), "/");
        assert!(check_path("/a/../b").is_err());
        assert!(check_path("..").is_err());
    }

    #[test]
    fn encodes_and_decodes_segments() {
        let mut out = String::new();
        encode_segment(&mut out, "a b%c.d");
        assert_eq!(out, "a%20b%25c.d");
        assert_eq!(decode_path("/dav/a%20b%25c.d"), "/dav/a b%c.d");
        assert_eq!(decode_path("/dav/%E4%B8%AD"), "/dav/中");
        assert_eq!(decode_path("/dav/%zz"), "/dav/%zz");
    }

    #[test]
    fn takes_path_out_of_urls() {
        assert_eq!(path_of("http://h:8080/dav/a"), "/dav/a");
        assert_eq!(path_of("http://h"), "/");
        assert_eq!(path_of("/dav/a"), "/dav/a");
    }
}
