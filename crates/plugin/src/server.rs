// 插件侧：读 stdin 上的请求并应答，数据通道是一条只允许本机连接的命名管道。
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::fs::File;
#[cfg(windows)]
use std::io::Read;
#[cfg(windows)]
use std::os::windows::io::FromRawHandle;
#[cfg(windows)]
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::protocol::*;

#[cfg(windows)]
const PIPE_ACCESS_DUPLEX: u32 = 3;
#[cfg(windows)]
const PIPE_TYPE_BYTE: u32 = 0;
#[cfg(windows)]
const PIPE_READMODE_BYTE: u32 = 0;
#[cfg(windows)]
const PIPE_WAIT: u32 = 0;
#[cfg(windows)]
const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
#[cfg(windows)]
const ERROR_PIPE_CONNECTED: u32 = 535;
#[cfg(windows)]
const INVALID_HANDLE_VALUE: isize = -1;
#[cfg(windows)]
const PIPE_BUFFER: u32 = 64 * 1024;

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max_instances: u32,
        out_size: u32,
        in_size: u32,
        timeout: u32,
        attrs: *mut c_void,
    ) -> isize;
    fn ConnectNamedPipe(handle: isize, overlapped: *mut c_void) -> i32;
    fn GetLastError() -> u32;
}

/// 网盘插件要实现的能力。路径都是网盘上的绝对路径，以 `/` 开头。
///
/// 要求 `Sync`：读锁下会有多个线程同时调 `&self` 方法（数据通道的区间读与控制通道的
/// `list`/`stat` 并行）。实现里凡是可变状态都要自己用 `Mutex` 之类的原语保护。
pub trait Backend: Send + Sync {
    fn name(&self) -> &str;
    fn version(&self) -> &str;
    fn capabilities(&self) -> Vec<String>;
    /// 渠道唯一标识（与 `fsc-<id>.exe` 一致）；未迁移到协议 v2 的插件返回空串，宿主不会列出它。
    fn channel_id(&self) -> String {
        String::new()
    }
    /// 声明登录方式，宿主据此渲染通用登录面板。
    fn auth_methods(&self) -> Vec<AuthMethod> {
        Vec::new()
    }
    fn connect(&mut self, url: &str, username: &str, password: &str) -> Result<(), String>;
    fn connect_with_extra(&mut self, url: &str, username: &str, password: &str, extra: &str) -> Result<(), String> { let _ = extra; self.connect(url, username, password) }
    fn stat(&self, path: &str) -> Result<Entry, String>;
    fn list(&self, path: &str) -> Result<Vec<Entry>, String>;
    /// 读一段密文：最多 `length` 字节，读到文件末尾就少给。
    fn read_range(&self, path: &str, offset: u64, length: u32) -> Result<Vec<u8>, ReadError>;
    /// 整文件读：服务器不支持区间读取时用；边读边把密文交给 sink。
    fn read_all(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), ReadError>;
    /// 建一个写入目标；宿主按顺序写密文，`finish` 时提交。不提交就丢弃等于放弃。
    fn create(&self, path: &str, size: u64) -> Result<Box<dyn Upload>, String>;
    fn mkdir(&self, path: &str) -> Result<(), String>;
    fn remove(&self, path: &str) -> Result<(), String>;
    fn rename(&self, from: &str, to: &str) -> Result<(), String>;
    fn quota(&self) -> Result<QuotaResult, String>;
    /// 当前登录账号的真实用户名/显示名（如天翼登录名），用于已保存账号的默认名称。
    /// 不支持的网盘返回空串。
    fn account_name(&self) -> Result<String, String> {
        Ok(String::new())
    }
    /// 改写文件里的一段（长度不变）；不支持的后端报错，宿主据此退回整文件重传。
    fn write_range(&self, _path: &str, _offset: u64, _data: &[u8]) -> Result<(), String> {
        Err("网盘插件不支持按区间改写".to_string())
    }
    /// 通用认证操作：二维码/短信/密码登录、滑块 Cookie 导入等，由各渠道插件自行实现。
    fn auth(&self, _op: &str, _params: Value) -> Result<Value, String> {
        Err("网盘插件不支持认证操作".to_string())
    }
    /// 丢弃插件内部的目录/文件列表等缓存（用户手动刷新时宿主调用）；无缓存的插件无需覆写。
    fn refresh(&self) {}
    /// 只让某个目录（网盘真实路径）的实际列表缓存失效，供单级轻对账读取云端最新列表；
    /// 其余缓存（文件直链、路径→id 映射等）保留，避免对账把后续索引读取的缓存全部打掉。
    fn invalidate_dir(&self, _path: &str) {}
    /// 批量预热文件直链缓存（路径为网盘物理路径）：支持批量接口的渠道覆写为一次请求取多个直链；
    /// 不支持的渠道空实现。失败或部分失败不影响后续正常读取（读取路径自身会解析直链并缓存）。
    fn prefetch_links(&self, _paths: &[String]) {}
    /// 单个物理密文分片大小上限（MiB）；需要按渠道限制分块大小时覆写（如蓝奏云 100）。
    fn max_part_mb(&self) -> Option<u32> {
        None
    }
}

pub trait Upload: Write + Send {
    fn finish(self: Box<Self>) -> Result<(), String>;
    /// 可续传提交：边传边报进度，随时可以取消；不支持的后端沿用 `finish`。
    fn finish_resumable(self: Box<Self>, _control: UploadControl) -> Result<(), String> {
        self.finish()
    }
}

/// 可续传提交时的控制：取消标记与进度回调（参数是已上传字节数与总字节数）。
pub struct UploadControl {
    pub cancel: Arc<AtomicBool>,
    pub progress: Box<dyn FnMut(u64, u64) + Send>,
}

enum Handle {
    Read(String),
    Write(Box<dyn Upload>),
}

struct State {
    /// 读操作（stat/list/read_range/read_all/create…）只取读锁，互不排队；
    /// 只有 `connect` 要独占。用 Mutex 的话，一次慢的 `OP_READ_ALL`（边读边写管道）
    /// 会把控制通道上的 stat/list 一起堵住。
    backend: std::sync::RwLock<Box<dyn Backend>>,
    handles: Mutex<HashMap<u32, Handle>>,
    /// 正在可续传提交的写入句柄及其取消标记。
    uploads: Mutex<HashMap<u32, Arc<AtomicBool>>>,
    next_handle: AtomicU32,
    pipe_name: String,
}

static STDOUT: Mutex<Option<std::io::Stdout>> = Mutex::new(None);

fn write_line(line: &str) -> bool {
    let mut guard = STDOUT.lock().unwrap();
    let Some(out) = guard.as_mut() else {
        return false;
    };
    out.write_all(line.as_bytes())
        .and_then(|_| out.write_all(b"\n"))
        .and_then(|_| out.flush())
        .is_ok()
}

/// 插件主动发事件给宿主（上传进度等），任何线程都能调。
pub fn emit(event: impl Into<EventName>, params: Value) {
    let event = Event {
        event: event.into(),
        params,
    };
    if let Ok(line) = serde_json::to_string(&event) {
        write_line(&line);
    }
}

fn random_suffix() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn ok(id: u64, result: Value) -> Response {
    Response {
        id,
        result: Some(result),
        error: None,
    }
}

fn failed(id: u64, error: String) -> Response {
    Response {
        id,
        result: None,
        error: Some(error),
    }
}

fn from_params<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, String> {
    serde_json::from_value(params).map_err(|e| format!("参数无效：{e}"))
}

fn to_value<T: serde::Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|e| e.to_string())
}

fn dispatch(state: &State, request: Request) -> Response {
    let id = request.id;
    let outcome = (|| -> Result<Value, String> {
        // connect 要独占（会换掉整个 backend）；其余操作共享读锁，互不排队。
        if request.method == Method::Connect {
            let params: ConnectParams = from_params(request.params)?;
            state
                .backend
                .write()
                .unwrap()
                .connect_with_extra(&params.url, &params.username, &params.password, &params.extra)?;
            return Ok(Value::Null);
        }
        let backend = state.backend.read().unwrap();
        match request.method {
            Method::Hello => to_value(HelloResult {
                protocol: PROTOCOL_VERSION,
                id: backend.channel_id(),
                name: backend.name().to_string(),
                version: backend.version().to_string(),
                capabilities: backend.capabilities(),
                pipe: state.pipe_name.clone(),
                auth: AuthSpec {
                    methods: backend.auth_methods(),
                },
                max_part_mb: backend.max_part_mb(),
            }),
            Method::Stat => {
                let params: PathParams = from_params(request.params)?;
                to_value(backend.stat(&params.path)?)
            }
            Method::List => {
                let params: PathParams = from_params(request.params)?;
                to_value(ListResult {
                    entries: backend.list(&params.path)?,
                })
            }
            Method::OpenRead => {
                let params: PathParams = from_params(request.params)?;
                let entry = backend.stat(&params.path)?;
                let handle = state.next_handle.fetch_add(1, Ordering::Relaxed);
                state
                    .handles
                    .lock()
                    .unwrap()
                    .insert(handle, Handle::Read(params.path));
                to_value(OpenReadResult {
                    handle,
                    size: entry.size,
                })
            }
            Method::OpenWrite => {
                let params: OpenWriteParams = from_params(request.params)?;
                let upload = backend.create(&params.path, params.size)?;
                let handle = state.next_handle.fetch_add(1, Ordering::Relaxed);
                state
                    .handles
                    .lock()
                    .unwrap()
                    .insert(handle, Handle::Write(upload));
                to_value(OpenWriteResult { handle })
            }
            Method::Close => {
                let params: HandleParams = from_params(request.params)?;
                state.handles.lock().unwrap().remove(&params.handle);
                Ok(Value::Null)
            }
            Method::Mkdir => {
                let params: PathParams = from_params(request.params)?;
                backend.mkdir(&params.path)?;
                Ok(Value::Null)
            }
            Method::Remove => {
                let params: PathParams = from_params(request.params)?;
                backend.remove(&params.path)?;
                Ok(Value::Null)
            }
            Method::Move => {
                let params: MoveParams = from_params(request.params)?;
                backend.rename(&params.from, &params.to)?;
                Ok(Value::Null)
            }
            Method::Quota => to_value(backend.quota()?),
            Method::AccountName => to_value(backend.account_name()?),
            Method::Auth => {
                let params: AuthParams = from_params(request.params)?;
                backend.auth(&params.op, params.params)
            }
            Method::Refresh => {
                backend.refresh();
                Ok(Value::Null)
            }
            Method::RefreshDir => {
                let params: PathParams = from_params(request.params)?;
                backend.invalidate_dir(&params.path);
                Ok(Value::Null)
            }
            Method::PrefetchLinks => {
                let params: PathsParams = from_params(request.params)?;
                backend.prefetch_links(&params.paths);
                Ok(Value::Null)
            }
            Method::WriteRange => {
                let params: WriteRangeParams = from_params(request.params)?;
                backend.write_range(&params.path, params.offset, &params.data)?;
                Ok(Value::Null)
            }
            // 取消走控制通道：数据通道被读操作占着时也能从这里收到取消。
            Method::UploadCancel => {
                let params: HandleParams = from_params(request.params)?;
                match state.uploads.lock().unwrap().get(&params.handle) {
                    Some(cancel) => {
                        cancel.store(true, Ordering::Relaxed);
                        Ok(Value::Null)
                    }
                    None => Err("没有这个正在进行的上传".to_string()),
                }
            }
            Method::Unknown(other) => Err(format!("未知方法：{other}")),
            // connect 需要独占写锁，已在 match 之前提前处理。
            Method::Connect => unreachable!("connect 已在上面独占处理"),
        }
    })();
    match outcome {
        Ok(result) => ok(id, result),
        Err(error) => failed(id, error),
    }
}

fn error_reply(message: &str) -> Vec<u8> {
    encode_reply(STATUS_ERROR, message.as_bytes())
}

#[cfg(windows)]
fn serve_pipe(state: Arc<State>) {
    let name: Vec<u16> = state
        .pipe_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            PIPE_BUFFER,
            PIPE_BUFFER,
            0,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        eprintln!("[plugin] 创建命名管道失败：{}", unsafe { GetLastError() });
        return;
    }
    let connected =
        unsafe { ConnectNamedPipe(handle, ptr::null_mut()) } != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
    if !connected {
        eprintln!("[plugin] 等待数据通道连接失败：{}", unsafe { GetLastError() });
        return;
    }
    let mut file = unsafe { File::from_raw_handle(handle as *mut c_void) };
    let mut frame = [0u8; FRAME_LEN];
    loop {
        if file.read_exact(&mut frame).is_err() {
            break;
        }
        let (op, handle, offset, length) = decode_frame(&frame);
        if length as usize > MAX_FRAME {
            let _ = file.write_all(&error_reply("单帧数据过大"));
            break;
        }
        let reply = match op {
            OP_READ => {
                let path = match state.handles.lock().unwrap().get(&handle) {
                    Some(Handle::Read(path)) => path.clone(),
                    _ => {
                        let _ = file.write_all(&error_reply("没有这个读取句柄"));
                        continue;
                    }
                };
                match state
                    .backend
                    .read()
                    .unwrap()
                    .read_range(&path, offset, length)
                {
                    Ok(data) => {
                        let status = if data.len() < length as usize {
                            STATUS_EOF
                        } else {
                            STATUS_OK
                        };
                        encode_reply(status, &data)
                    }
                    Err(ReadError::NoRange) => {
                        encode_reply(STATUS_NO_RANGE, "网盘不支持区间读取".as_bytes())
                    }
                    Err(e) => error_reply(&e.to_string()),
                }
            }
            OP_READ_ALL => {
                let path = match state.handles.lock().unwrap().get(&handle) {
                    Some(Handle::Read(path)) => path.clone(),
                    _ => {
                        let _ = file.write_all(&error_reply("没有这个读取句柄"));
                        continue;
                    }
                };
                // 不带 Range 一次取完：边读边发，末帧用 STATUS_EOF 收尾。
                // 读锁在这里整段持有：别的读操作（stat/list/read_range）照样能并行进来，
                // 只有 connect 会等它读完。这条路径是退化下载，本来就只有一次。
                let result = state
                    .backend
                    .read()
                    .unwrap()
                    .read_all(&path, &mut |piece: &[u8]| {
                        file.write_all(&encode_reply(STATUS_OK, piece))
                            .and_then(|_| file.flush())
                            .map_err(|e| e.to_string())
                    });
                match result {
                    Ok(()) => encode_reply(STATUS_EOF, &[]),
                    Err(e) => error_reply(&e.to_string()),
                }
            }
            OP_WRITE => {
                let mut data = vec![0u8; length as usize];
                if let Err(e) = file.read_exact(&mut data) {
                    eprintln!("[plugin] 数据通道读入失败：{e}");
                    break;
                }
                let mut handles = state.handles.lock().unwrap();
                match handles.get_mut(&handle) {
                    Some(Handle::Write(upload)) => match upload.write_all(&data) {
                        Ok(()) => encode_reply(STATUS_OK, &[]),
                        Err(e) => error_reply(&format!("写入失败：{e}")),
                    },
                    _ => error_reply("没有这个写入句柄"),
                }
            }
            OP_FINISH => {
                let upload = match state.handles.lock().unwrap().remove(&handle) {
                    Some(Handle::Write(upload)) => upload,
                    _ => {
                        let _ = file.write_all(&error_reply("没有这个写入句柄"));
                        continue;
                    }
                };
                match upload.finish() {
                    Ok(()) => encode_reply(STATUS_OK, &[]),
                    Err(e) => error_reply(&e),
                }
            }
            OP_FINISH_RESUMABLE => {
                let upload = match state.handles.lock().unwrap().remove(&handle) {
                    Some(Handle::Write(upload)) => upload,
                    _ => {
                        let _ = file.write_all(&error_reply("没有这个写入句柄"));
                        continue;
                    }
                };
                // 收下就应答：真正的上传在独立线程里做，不占着数据通道，别的读取照常进行。
                let cancel = Arc::new(AtomicBool::new(false));
                state.uploads.lock().unwrap().insert(handle, cancel.clone());
                let state = state.clone();
                std::thread::spawn(move || {
                    let control = UploadControl {
                        cancel,
                        progress: Box::new(move |done, total| {
                            if let Ok(params) = to_value(UploadProgressParams {
                                handle,
                                done,
                                total,
                            }) {
                                emit(event::UPLOAD_PROGRESS, params);
                            }
                        }),
                    };
                    let result = upload.finish_resumable(control);
                    state.uploads.lock().unwrap().remove(&handle);
                    match result {
                        Ok(()) => {
                            if let Ok(params) = to_value(UploadDoneParams { handle }) {
                                emit(event::UPLOAD_DONE, params);
                            }
                        }
                        Err(error) => {
                            if let Ok(params) = to_value(UploadFailedParams { handle, error }) {
                                emit(event::UPLOAD_FAILED, params);
                            }
                        }
                    }
                });
                encode_reply(STATUS_OK, &[])
            }
            OP_CANCEL => {
                if let Some(cancel) = state.uploads.lock().unwrap().get(&handle) {
                    cancel.store(true, Ordering::Relaxed);
                }
                encode_reply(STATUS_OK, &[])
            }
            _ => error_reply("未知操作"),
        };
        if file.write_all(&reply).and_then(|_| file.flush()).is_err() {
            break;
        }
    }
}

/// 命名管道只在 Windows 上做；安卓把网盘模块编译进宿主进程，不起插件进程。
#[cfg(not(windows))]
fn serve_pipe(_state: Arc<State>) {}

/// 接管标准输入输出并开始服务；宿主关闭标准输入时退出进程。
pub fn serve(backend: Box<dyn Backend>) -> ! {
    let state = Arc::new(State {
        backend: std::sync::RwLock::new(backend),
        handles: Mutex::new(HashMap::new()),
        uploads: Mutex::new(HashMap::new()),
        next_handle: AtomicU32::new(1),
        pipe_name: format!(
            r"\\.\pipe\fsc-{}-{}",
            std::process::id(),
            random_suffix()
        ),
    });
    *STDOUT.lock().unwrap() = Some(std::io::stdout());
    let pipe_state = state.clone();
    std::thread::spawn(move || serve_pipe(pipe_state));

    for line in BufReader::new(std::io::stdin()).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Request>(&line) {
            Ok(request) => dispatch(&state, request),
            Err(e) => failed(0, format!("无法解析的请求：{e}")),
        };
        let Ok(line) = serde_json::to_string(&response) else {
            break;
        };
        if !write_line(&line) {
            break;
        }
    }
    std::process::exit(0);
}
