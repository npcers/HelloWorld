// 宿主侧：拉起插件进程，控制通道走 stdio，数据通道走命名管道。
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fsc_core::{Error, FileSource, ReadAt};
use serde_json::Value;

use crate::protocol::*;
use crate::traffic;

/// 数据通道上的失败：服务器不支持区间读取时单独报出来，宿主据此退化为整文件下载。
enum DataError {
    NoRange,
    Eof,
    Other(String),
}

impl From<String> for DataError {
    fn from(message: String) -> Self {
        DataError::Other(message)
    }
}

impl fmt::Display for DataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DataError::NoRange => write!(f, "网盘不支持区间读取"),
            DataError::Eof => write!(f, "数据提前结束"),
            DataError::Other(message) => write!(f, "{message}"),
        }
    }
}

/// 整文件降级下载的重试次数（含首次）：每次都换一个全新的临时文件。
const DOWNLOAD_ATTEMPTS: usize = 3;

/// 等一次应答的粒度：超时只是回头看一眼插件还活着没有，不是失败。
const REPLY_WAIT: Duration = Duration::from_secs(2);

/// 待取事件的条数上限。可续传上传每个句柄最多留几条（进度、完成、失败），
/// 这里给得宽一些，只用来兜住“没人认领的事件一直堆着”这种异常。
const MAX_PENDING_EVENTS: usize = 1024;

pub struct Plugin {
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    messages: Mutex<Receiver<Response>>,
    /// 插件发来的事件：读消息的线程直接放进来，上传线程各自取走自己那几条。
    events: Arc<Mutex<Vec<Event>>>,
    call_lock: Mutex<()>,
    next_id: AtomicU64,
    pipe_name: String,
    pipe: Mutex<Option<File>>,
    /// 握手时报上来的能力集：决定要不要走可续传上传等可选路径。
    capabilities: Vec<String>,
    /// 插件自述元数据（id / 显示名 / 登录方式等）。
    hello: HelloResult,
    /// 是否已确认该插件进程的 `MOVE` 能可靠地原子替换目标（首次保存回读校验通过后置 true）。
    /// 置 true 后同连接内的索引保存不再每次都回读整份索引做逐字段校验。
    move_verified: AtomicBool,
}

impl Plugin {
    pub fn spawn(path: &Path) -> Result<Arc<Self>, String> {
        Self::spawn_in(path, None)
    }

    /// 启动插件并注入 `FSC_DATA_DIR`（插件自持令牌/会话数据的目录：`<程序目录>\data\<渠道 id>`）。
    pub fn spawn_with_data_dir(path: &Path, data_dir: &Path) -> Result<Arc<Self>, String> {
        Self::spawn_in(path, Some(data_dir))
    }

    fn spawn_in(path: &Path, data_dir: Option<&Path>) -> Result<Arc<Self>, String> {
        let mut command = Command::new(path);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = data_dir {
            let _ = std::fs::create_dir_all(dir);
            command.env("FSC_DATA_DIR", dir);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("启动插件失败（{}）：{e}", path.display()))?;
        let stdin = child.stdin.take().ok_or("插件没有标准输入")?;
        let stdout = child.stdout.take().ok_or("插件没有标准输出")?;
        let stderr = child.stderr.take().ok_or("插件没有标准错误")?;
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[plugin] {line}");
            }
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let reader_events = events.clone();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                match Message::parse(&line) {
                    Ok(Message::Response(response)) => {
                        if tx.send(response).is_err() {
                            break;
                        }
                    }
                    Ok(Message::Event(event)) => {
                        let mut events = reader_events.lock().unwrap();
                        // 上限：万一插件发来没人认领的事件，也不能把内存堆满。
                        if events.len() >= MAX_PENDING_EVENTS {
                            events.remove(0);
                        }
                        events.push(event);
                    }
                    Err(e) => eprintln!("[plugin] 无法解析的消息：{e}"),
                }
            }
        });
        let mut plugin = Plugin {
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
            messages: Mutex::new(rx),
            events,
            call_lock: Mutex::new(()),
            next_id: AtomicU64::new(1),
            pipe_name: String::new(),
            pipe: Mutex::new(None),
            capabilities: Vec::new(),
            hello: HelloResult {
                protocol: 0,
                id: String::new(),
                name: String::new(),
                version: String::new(),
                capabilities: Vec::new(),
                pipe: String::new(),
                auth: AuthSpec::default(),
                max_part_mb: None,
            },
            move_verified: AtomicBool::new(false),
        };
        let hello: HelloResult = serde_json::from_value(plugin.call(method::HELLO, Value::Null)?)
            .map_err(|e| format!("握手结果无效：{e}"))?;
        if hello.protocol != PROTOCOL_VERSION {
            return Err(format!(
                "插件协议版本 {} 与主程序 {} 不一致",
                hello.protocol, PROTOCOL_VERSION
            ));
        }
        plugin.pipe_name = hello.pipe.clone();
        plugin.capabilities = hello.capabilities.clone();
        plugin.hello = hello;
        Ok(Arc::new(plugin))
    }

    /// 握手时的插件自述元数据。
    pub fn hello(&self) -> &HelloResult {
        &self.hello
    }

    /// 插件说不支持某个能力（老插件干脆不认识能力这一项）。
    pub fn supports(&self, name: &str) -> bool {
        self.capabilities.iter().any(|c| c == name)
    }

    /// 该渠道物理分片大小上限（MiB）；未声明或为 0 表示不限制。
    pub fn max_part_mb(&self) -> Option<u32> {
        self.hello.max_part_mb.filter(|v| *v > 0)
    }

    pub fn call(&self, method: impl Into<Method>, params: Value) -> Result<Value, String> {
        let _guard = self.call_lock.lock().unwrap();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = Request::new(id, method, params);
        let mut line = serde_json::to_string(&request).map_err(|e| e.to_string())?;
        line.push('\n');
        {
            let mut stdin = self.stdin.lock().unwrap();
            stdin
                .write_all(line.as_bytes())
                .and_then(|_| stdin.flush())
                .map_err(|e| format!("写入插件失败：{e}"))?;
        }
        let messages = self.messages.lock().unwrap();
        loop {
            // 带超时地等：插件假死时不能把调用线程（和 call_lock）永远占住。
            match messages.recv_timeout(REPLY_WAIT) {
                Ok(response) if response.id == id => {
                    // 没有结果就是成功：空结果（null）反序列化后与缺省一样。
                    return match response.error {
                        Some(error) => Err(error),
                        None => Ok(response.result.unwrap_or(Value::Null)),
                    };
                }
                Ok(_) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if !self.alive() {
                        return Err("插件已退出".to_string());
                    }
                    // 还活着就接着等：慢请求（大目录的 list）本来就要几十秒。
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("插件已退出".to_string())
                }
            }
        }
    }

    /// 插件进程还在不在。
    pub fn alive(&self) -> bool {
        matches!(self.child.lock().unwrap().try_wait(), Ok(None))
    }

    /// 取走某个写入句柄的某类事件；没有就返回 None。
    fn take_upload_event(&self, name: &str, handle: u32) -> Option<Event> {
        let mut events = self.events.lock().unwrap();
        let index = events.iter().position(|event| {
            event.event == name
                && event.params.get("handle").and_then(Value::as_u64) == Some(handle as u64)
        })?;
        Some(events.remove(index))
    }

    fn call_typed<T: serde::de::DeserializeOwned>(
        &self,
        method: impl Into<Method>,
        params: Value,
    ) -> Result<T, String> {
        let value = self.call(method, params)?;
        serde_json::from_value(value).map_err(|e| format!("插件返回的数据无效：{e}"))
    }

    fn params<T: serde::Serialize>(value: &T) -> Result<Value, String> {
        serde_json::to_value(value).map_err(|e| e.to_string())
    }

    pub fn name(&self) -> String {
        self.hello.name.clone()
    }

    pub fn connect(&self, url: &str, username: &str, password: &str) -> Result<(), String> {
        self.connect_extra(url, username, password, "")
    }

    pub fn connect_extra(&self, url: &str, username: &str, password: &str, extra: &str) -> Result<(), String> {
        let params = ConnectParams {
            url: url.to_string(),
            username: username.to_string(),
            password: password.to_string(),
            extra: extra.to_string(),
        };
        self.call(method::CONNECT, Self::params(&params)?).map(|_| ())
    }

    /// 渠道通用认证操作（二维码/短信/密码登录等）。
    pub fn auth(&self, op: &str, params: Value) -> Result<Value, String> {
        let params = AuthParams {
            op: op.to_string(),
            params,
        };
        self.call(method::AUTH, Self::params(&params)?)
    }

    pub fn stat(&self, path: &str) -> Result<Entry, String> {
        let params = PathParams {
            path: path.to_string(),
        };
        self.call_typed(method::STAT, Self::params(&params)?)
    }

    pub fn list(&self, path: &str) -> Result<Vec<Entry>, String> {
        let params = PathParams {
            path: path.to_string(),
        };
        let result: ListResult = self.call_typed(method::LIST, Self::params(&params)?)?;
        Ok(result.entries)
    }

    pub fn open_read(self: &Arc<Self>, path: &str) -> Result<RemoteFile, String> {
        let params = PathParams {
            path: path.to_string(),
        };
        let result: OpenReadResult = self.call_typed(method::OPEN_READ, Self::params(&params)?)?;
        Ok(RemoteFile {
            plugin: self.clone(),
            handle: result.handle,
            size: result.size,
            local: Mutex::new(None),
        })
    }

    pub fn open_write(
        self: &Arc<Self>,
        path: &str,
        size: u64,
    ) -> Result<RemoteWriter, String> {
        let params = OpenWriteParams {
            path: path.to_string(),
            size,
        };
        let result: OpenWriteResult = self.call_typed(method::OPEN_WRITE, Self::params(&params)?)?;
        Ok(RemoteWriter {
            plugin: self.clone(),
            handle: result.handle,
            offset: 0,
            finished: false,
        })
    }

    pub fn mkdir(&self, path: &str) -> Result<(), String> {
        let params = PathParams {
            path: path.to_string(),
        };
        self.call(method::MKDIR, Self::params(&params)?).map(|_| ())
    }

    pub fn remove(&self, path: &str) -> Result<(), String> {
        let params = PathParams {
            path: path.to_string(),
        };
        self.call(method::REMOVE, Self::params(&params)?).map(|_| ())
    }

    pub fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let params = MoveParams {
            from: from.to_string(),
            to: to.to_string(),
        };
        self.call(method::MOVE, Self::params(&params)?).map(|_| ())
    }

    /// 改写网盘上文件里的一段；插件不支持时返回错误。
    pub fn write_range(&self, path: &str, offset: u64, data: &[u8]) -> Result<(), String> {
        let params = WriteRangeParams {
            path: path.to_string(),
            offset,
            data: data.to_vec(),
        };
        self.call(method::WRITE_RANGE, Self::params(&params)?)
            .map(|_| ())
    }

    /// 当前登录账号的真实用户名/显示名；插件不支持或查询失败时返回 None。
    pub fn account_name(&self) -> Option<String> {
        self.call(method::ACCOUNT_NAME, Value::Null)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
    }

    pub fn quota(&self) -> Result<QuotaResult, String> {
        self.call_typed(method::QUOTA, Value::Null)
    }

    /// 让插件丢弃内部缓存（目录/文件列表、路径→id 映射等），手动刷新目录时调用。
    /// 旧插件不认识该方法时返回错误，由调用方决定是否忽略。
    pub fn refresh(&self) -> Result<(), String> {
        self.call(method::REFRESH, Value::Null).map(|_| ())
    }

    /// 只让某个目录的实际列表缓存失效（对账用），保留直链/路径映射缓存。
    /// 旧插件不认识这个方法时退回全量 `refresh`。
    pub fn invalidate_dir(&self, path: &str) -> Result<(), String> {
        let params = PathParams {
            path: path.to_string(),
        };
        match self.call(method::REFRESH_DIR, Self::params(&params)?) {
            Ok(_) => Ok(()),
            Err(_) => self.refresh(),
        }
    }

    /// 批量预热文件直链缓存（路径为网盘物理路径）；不支持的渠道由插件空实现或旧插件返回未知方法（忽略）。
    pub fn prefetch_links(&self, paths: &[String]) -> Result<(), String> {
        if paths.is_empty() {
            return Ok(());
        }
        let params = PathsParams {
            paths: paths.to_vec(),
        };
        self.call(method::PREFETCH_LINKS, Self::params(&params)?)
            .map(|_| ())
    }

    /// 本连接是否已确认该插件的 MOVE 可以可靠替换目标（首次保存回读校验通过后为 true）。
    pub fn move_verified(&self) -> bool {
        self.move_verified.load(Ordering::Acquire)
    }

    pub fn mark_move_verified(&self) {
        self.move_verified.store(true, Ordering::Release);
    }

    fn with_pipe<T, E: From<String>>(
        &self,
        f: impl FnOnce(&mut File) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut guard = self.pipe.lock().unwrap();
        if guard.is_none() {
            let mut last = String::new();
            for _ in 0..100 {
                match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&self.pipe_name)
                {
                    Ok(file) => {
                        *guard = Some(file);
                        break;
                    }
                    Err(e) => {
                        last = e.to_string();
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
            if guard.is_none() {
                return Err(E::from(format!("连接插件数据通道失败：{last}")));
            }
        }
        f(guard.as_mut().expect("已连接"))
    }

    /// 数据通道上的一次往返。`length` 是读操作想取的字节数，也是写操作随后跟着的数据长度。
    fn exchange(
        &self,
        op: u32,
        handle: u32,
        offset: u64,
        length: u32,
        data: &[u8],
    ) -> Result<Vec<u8>, DataError> {
        if data.len() > MAX_FRAME || length as usize > MAX_FRAME {
            return Err(DataError::Other("单帧数据过大".to_string()));
        }
        self.with_pipe(|file| {
            let io = |e: std::io::Error| DataError::Other(format!("数据通道读写失败：{e}"));
            file.write_all(&encode_frame(op, handle, offset, length))
                .map_err(io)?;
            if op == OP_WRITE {
                file.write_all(data).map_err(io)?;
            }
            file.flush().map_err(io)?;
            let mut head = [0u8; 8];
            file.read_exact(&mut head).map_err(io)?;
            let status = u32::from_le_bytes(head[..4].try_into().expect("4 字节"));
            let len = u32::from_le_bytes(head[4..].try_into().expect("4 字节")) as usize;
            if len > MAX_FRAME {
                return Err(DataError::Other("插件返回的数据过大".to_string()));
            }
            let mut payload = vec![0u8; len];
            file.read_exact(&mut payload).map_err(io)?;
            match status {
                STATUS_OK | STATUS_EOF => Ok(payload),
                STATUS_NO_RANGE => Err(DataError::NoRange),
                _ => Err(DataError::Other(String::from_utf8_lossy(&payload).into_owned())),
            }
        })
    }

    /// 整文件读取：插件逐帧发密文，sink 按顺序收下。
    fn read_all_to(&self, handle: u32, sink: &mut dyn Write) -> Result<(), DataError> {
        self.with_pipe(|file| {
            let io = |e: std::io::Error| DataError::Other(format!("数据通道读写失败：{e}"));
            file.write_all(&encode_frame(OP_READ_ALL, handle, 0, 0))
                .map_err(io)?;
            file.flush().map_err(io)?;
            loop {
                let mut head = [0u8; 8];
                file.read_exact(&mut head).map_err(io)?;
                let status = u32::from_le_bytes(head[..4].try_into().expect("4 字节"));
                let len = u32::from_le_bytes(head[4..].try_into().expect("4 字节")) as usize;
                if len > MAX_FRAME {
                    return Err(DataError::Other("插件返回的数据过大".to_string()));
                }
                let mut payload = vec![0u8; len];
                file.read_exact(&mut payload).map_err(io)?;
                match status {
                    STATUS_OK => {
                        traffic::add_down(payload.len() as u64);
                        sink.write_all(&payload).map_err(io)?
                    }
                    STATUS_EOF => return Ok(()),
                    _ => {
                        return Err(DataError::Other(
                            String::from_utf8_lossy(&payload).into_owned(),
                        ))
                    }
                }
            }
        })
    }

    fn close_handle(&self, handle: u32) {
        let params = HandleParams { handle };
        if let Ok(params) = Self::params(&params) {
            let _ = self.call(method::CLOSE, params);
        }
    }

    /// 取消一个正在可续传提交的上传。走控制通道：数据通道正忙着别的读取时也能立刻送到。
    /// 旧插件不认识这个方法，退回数据通道上的 `OP_CANCEL`。
    fn cancel_upload(&self, handle: u32) {
        let params = HandleParams { handle };
        let sent = Self::params(&params)
            .map_err(|e| e.to_string())
            .and_then(|params| self.call(method::UPLOAD_CANCEL, params).map(|_| ()));
        if sent.is_err() {
            let _ = self.exchange(OP_CANCEL, handle, 0, 0, &[]);
        }
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        let _ = self.child.lock().unwrap().kill();
        let _ = self.child.lock().unwrap().wait();
    }
}

/// 网盘上的一个文件：按区间向插件要密文字节。
pub struct RemoteFile {
    plugin: Arc<Plugin>,
    handle: u32,
    size: u64,
    /// 退化后的本机密文：服务器不支持区间读取时整文件下载到这里。
    local: Mutex<Option<LocalCopy>>,
}

struct LocalCopy {
    src: FileSource,
    path: PathBuf,
}

impl RemoteFile {
    /// 是否已经退化为整文件下载。读取线程整段读取期间一直持着锁，界面不能等它：
    /// 拿不到锁就当还没退化。
    pub fn downloaded(&self) -> bool {
        self.local
            .try_lock()
            .map(|local| local.is_some())
            .unwrap_or(false)
    }

    fn read_remote(&self, offset: u64, buf: &mut [u8]) -> Result<(), DataError> {
        let mut done = 0usize;
        while done < buf.len() {
            let want = (buf.len() - done).min(MAX_FRAME);
            let data = self.plugin.exchange(
                OP_READ,
                self.handle,
                offset + done as u64,
                want as u32,
                &[],
            )?;
            if data.is_empty() {
                return Err(DataError::Eof);
            }
            if data.len() > want {
                return Err(DataError::Other("插件返回的数据超出请求".to_string()));
            }
            traffic::add_down(data.len() as u64);
            buf[done..done + data.len()].copy_from_slice(&data);
            done += data.len();
        }
        Ok(())
    }

    fn download_all(&self) -> Result<LocalCopy, String> {
        // 中途失败不能接着写：临时文件是按顺序追加的，只能换一个新文件从头再来。
        let mut last = String::new();
        for attempt in 1..=DOWNLOAD_ATTEMPTS {
            let path = std::env::temp_dir().join(format!(
                "fsc-remote-{}-{}.bin",
                std::process::id(),
                random_suffix()
            ));
            match self.download_into(&path) {
                Ok(copy) => return Ok(copy),
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    last = e;
                    if attempt < DOWNLOAD_ATTEMPTS {
                        std::thread::sleep(Duration::from_millis(500 * attempt as u64));
                    }
                }
            }
        }
        Err(last)
    }

    fn download_into(&self, path: &Path) -> Result<LocalCopy, String> {
        let mut file = File::create(path).map_err(|e| format!("创建临时文件失败：{e}"))?;
        self.plugin
            .read_all_to(self.handle, &mut file)
            .map_err(|e| e.to_string())?;
        drop(file);
        let src = FileSource::open(path).map_err(|e| format!("打开临时文件失败：{e}"))?;
        // 打开后立刻删：即使进程被杀也不留密文文件；删不掉时由 Drop 再清一次。
        let _ = std::fs::remove_file(path);
        Ok(LocalCopy {
            src,
            path: path.to_path_buf(),
        })
    }
}

impl ReadAt for RemoteFile {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> fsc_core::Result<()> {
        let io_error = |e: String| Error::Io(std::io::Error::other(e));
        let mut local = self.local.lock().unwrap();
        if let Some(copy) = local.as_ref() {
            return copy.src.read_exact_at(offset, buf);
        }
        match self.read_remote(offset, buf) {
            Ok(()) => Ok(()),
            Err(DataError::NoRange) => {
                // 服务器不支持区间读取：整文件下载到本机（密文），之后按本机文件读。
                let copy = self.download_all().map_err(io_error)?;
                let result = copy.src.read_exact_at(offset, buf);
                *local = Some(copy);
                result
            }
            Err(DataError::Eof) => Err(Error::UnexpectedEof),
            Err(DataError::Other(e)) => Err(io_error(e)),
        }
    }
}

impl Drop for RemoteFile {
    fn drop(&mut self) {
        if let Some(copy) = self.local.lock().unwrap().as_ref() {
            let _ = std::fs::remove_file(&copy.path);
        }
        self.plugin.close_handle(self.handle);
    }
}

/// 网盘上的一个写入目标：顺序写出密文，`finish` 时提交。
pub struct RemoteWriter {
    plugin: Arc<Plugin>,
    handle: u32,
    offset: u64,
    finished: bool,
}

impl RemoteWriter {
    pub fn finish(mut self) -> Result<(), String> {
        self.finished = true;
        self.plugin
            .exchange(OP_FINISH, self.handle, 0, 0, &[])
            .map_err(|e| e.to_string())
            .map(|_| ())
    }

    /// 提交：插件支持可续传分段上传时走它（带进度、可取消），否则整体上传。
    /// `done` 报进度：已上传到网盘的字节数是 `base` 加上本次上传的字节数；`cancel` 置位时请求取消。
    pub fn finish_with(
        mut self,
        cancel: &AtomicBool,
        done: &AtomicU64,
        base: u64,
    ) -> Result<(), String> {
        self.finished = true;
        // 只看握手时报上来的能力：不靠“试一下这个操作”来判断。试错的代价是
        // 插件可能已经收下并起了后台线程，宿主却以为不支持而再整体 PUT 一遍。
        if !self.plugin.supports(capability::UPLOAD_RESUMABLE) {
            return self.finish();
        }
        self.plugin
            .exchange(OP_FINISH_RESUMABLE, self.handle, 0, 0, &[])
            .map_err(|e| e.to_string())?;
        let mut cancel_sent = false;
        loop {
            while let Some(event) = self
                .plugin
                .take_upload_event(event::UPLOAD_PROGRESS, self.handle)
            {
                if let Ok(params) = serde_json::from_value::<UploadProgressParams>(event.params) {
                    done.store(base + params.done, Ordering::Relaxed);
                }
            }
            if self
                .plugin
                .take_upload_event(event::UPLOAD_DONE, self.handle)
                .is_some()
            {
                done.store(base + self.offset, Ordering::Relaxed);
                return Ok(());
            }
            if let Some(event) = self
                .plugin
                .take_upload_event(event::UPLOAD_FAILED, self.handle)
            {
                let error = serde_json::from_value::<UploadFailedParams>(event.params)
                    .map(|params| params.error)
                    .unwrap_or_else(|_| "上传失败".to_string());
                return Err(error);
            }
            if !self.plugin.alive() {
                return Err("插件已退出".to_string());
            }
            if !cancel_sent && cancel.load(Ordering::Relaxed) {
                cancel_sent = true;
                self.plugin.cancel_upload(self.handle);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn written(&self) -> u64 {
        self.offset
    }
}

impl Write for RemoteWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        for chunk in buf.chunks(MAX_FRAME) {
            self.plugin
                .exchange(
                    OP_WRITE,
                    self.handle,
                    self.offset,
                    chunk.len() as u32,
                    chunk,
                )
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            self.offset += chunk.len() as u64;
            traffic::add_up(chunk.len() as u64);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for RemoteWriter {
    fn drop(&mut self) {
        if !self.finished {
            // 没有提交就丢弃：让插件放弃这次上传。
            self.plugin.close_handle(self.handle);
        }
    }
}

fn random_suffix() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
