//! 安卓端：核心库与网盘模块编译进宿主进程，通过 JNI 给 Kotlin 调用。
//!
//! v2 协议/格式：目录由 `.fscindex` 加密索引描述，逻辑文件由 1..N 个物理密文分片组成；
//! 目录解析与多分片区间读取复用 `fsc-browse`。首批内嵌渠道：WebDAV / 天翼 / 蓝奏 / 百度 / 夸克。
//! 控制面通过 `Native.api(method, paramsJson) -> envelopeJson` 统一进出，数据面 `Native.read` 读明文区间。
#![allow(linker_messages)]

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use fsc_browse::{default_work_dir, is_missing_error, Browser, BrowseSource, OpenedFile};
use fsc_core::{Error, FileSource, ReadAt};
use fsc_plugin::{Backend, Entry as RemoteEntry, ReadError};
use fsc_auth::{account_label, Account};
use fsc_space::{ConflictPolicy, UploadOutcome};
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jint, jlong, jstring};
use jni::JNIEnv;
use serde::Serialize;
use serde_json::{json, Value};

/// 全局递增的文件句柄，避免多个会话之间句柄冲突。
static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);

/// 列表里的一项：`key` 是传给 open/list 的逻辑 key，`name` 是解密后的原始名。
#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub key: String,
    pub name: String,
    /// `file` 或 `dir`。
    pub kind: &'static str,
    pub size: u64,
    pub mtime: i64,
    pub mime: Option<String>,
}

/// 打开文件的信息快照（JNI/测试用）。
#[derive(Debug, Clone)]
pub struct FileInfo {
    pub name: String,
    pub mime: Option<String>,
    pub size: u64,
}

/// 网盘上的一个文件：按区间向内置的渠道 Backend 要密文。
struct RemoteSource {
    backend: Arc<dyn Backend>,
    path: String,
    size: u64,
    /// 退化后的本机密文：服务器不支持区间读取时整文件下载到这里。
    local: Mutex<Option<FileSource>>,
}

impl RemoteSource {
    fn new(backend: Arc<dyn Backend>, path: &str, size: u64) -> Self {
        Self {
            backend,
            path: path.to_string(),
            size,
            local: Mutex::new(None),
        }
    }

    fn download_all(&self) -> Result<FileSource, String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "fsc-remote-{}-{nanos:x}.bin",
            std::process::id()
        ));
        let mut file =
            std::fs::File::create(&path).map_err(|e| format!("创建临时文件失败：{e}"))?;
        let downloaded = self.backend.read_all(&self.path, &mut |piece: &[u8]| {
            file.write_all(piece).map_err(|e| e.to_string())
        });
        drop(file);
        if let Err(e) = downloaded {
            // 中途失败：半截密文不能留。
            let _ = std::fs::remove_file(&path);
            return Err(e.to_string());
        }
        let src = FileSource::open(&path).map_err(|e| format!("打开临时文件失败：{e}"))?;
        // 打开后立刻删：即使进程被杀也不留密文文件。
        let _ = std::fs::remove_file(&path);
        Ok(src)
    }
}

impl ReadAt for RemoteSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> fsc_core::Result<()> {
        let io_error = |e: String| Error::Io(std::io::Error::other(e));
        let mut local = self.local.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(src) = local.as_ref() {
            return src.read_exact_at(offset, buf);
        }
        let mut done = 0usize;
        while done < buf.len() {
            let want = buf.len() - done;
            match self
                .backend
                .read_range(&self.path, offset + done as u64, want as u32)
            {
                Ok(data) => {
                    if data.is_empty() {
                        return Err(Error::UnexpectedEof);
                    }
                    if data.len() > want {
                        return Err(Error::Io(std::io::Error::other("网盘返回的数据超出请求")));
                    }
                    buf[done..done + data.len()].copy_from_slice(&data);
                    done += data.len();
                }
                Err(ReadError::NoRange) => {
                    // 服务器不支持区间读取：整文件下载到本机（密文），之后按本机文件读。
                    let src = self.download_all().map_err(io_error)?;
                    let result = src.read_exact_at(offset, buf);
                    *local = Some(src);
                    return result;
                }
                Err(e) => return Err(io_error(e.to_string())),
            }
        }
        Ok(())
    }
}

/// 安卓侧的数据源：编译进来的渠道 Backend，不起插件进程、不走命名管道。
struct BackendSource {
    backend: Arc<dyn Backend>,
}

impl BrowseSource for BackendSource {
    fn list(&self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        self.backend.list(path)
    }

    fn stat(&self, path: &str) -> Result<RemoteEntry, String> {
        self.backend.stat(path)
    }

    fn open_read(&self, path: &str) -> Result<Box<dyn ReadAt>, String> {
        let size = self.backend.stat(path).map_err(|e| e.to_string())?.size;
        Ok(Box::new(RemoteSource::new(self.backend.clone(), path, size)))
    }
}

/// 一次网盘连接：v2 浏览引擎（内部可变，独立锁）、已打开的逻辑文件与共享的物理引用计数缓存。
/// 所有方法都是 `&self`，锁粒度只覆盖单次操作，便于上层不持全局锁做网络 IO（播放与上传/浏览互不阻塞）。
pub struct Session {
    backend: Arc<dyn Backend>,
    browser: Mutex<Browser>,
    files: Mutex<HashMap<i64, Arc<OpenedFile>>>,
    url: String,
    label: Mutex<String>,
    channel: String,
    ref_cache: Arc<fsc_space::RefCache>,
}

impl Session {
    fn from_backend(
        backend: Arc<dyn Backend>,
        url: &str,
        label: &str,
        channel: &str,
    ) -> Result<Self, String> {
        let source: Arc<dyn BrowseSource> = Arc::new(BackendSource {
            backend: backend.clone(),
        });
        let browser = Browser::new(source, fsc_core::builtin_root_key(), &default_work_dir())?;
        browser.check_work_dir()?;
        Ok(Self {
            backend,
            browser: Mutex::new(browser),
            files: Mutex::new(HashMap::new()),
            url: url.to_string(),
            label: Mutex::new(label.to_string()),
            channel: channel.to_string(),
            ref_cache: Arc::new(fsc_space::RefCache::new()),
        })
    }

    /// 兼容旧单测/旧调用：WebDAV 直连。
    pub fn connect(url: &str, user: &str, pass: &str) -> Result<Self, String> {
        let mut backend = fsc_webdav::WebdavBackend::default();
        backend.connect(url, user, pass)?;
        let backend: Arc<dyn Backend> = Arc::new(backend);
        Self::from_backend(backend, url, "", "webdav")
    }

    fn label(&self) -> String {
        self.label
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_label(&self, label: String) {
        *self.label.lock().unwrap_or_else(|e| e.into_inner()) = label;
    }

    /// 刷新：让渠道丢弃内部缓存（如直链/列表），并清空浏览引擎的目录/索引缓存。
    pub fn refresh(&self) {
        self.backend.refresh();
        self.browser
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_cache();
    }

    /// 构造一个与该会话共享 Backend 与引用计数缓存的空间写操作句柄（可在锁外调用）。
    /// 加密分块/物理分片上限取共享设置（与桌面 settings.json 同格式）。
    fn space(&self) -> Result<fsc_space::Space, String> {
        let settings = settings_snapshot();
        Ok(fsc_space::Space::new(
            self.backend.clone(),
            fsc_core::builtin_root_key(),
            &default_work_dir(),
        )?
        .with_ref_cache(self.ref_cache.clone())
        .with_chunk_size(settings.chunk_size_bytes())
        .with_part_size(settings.part_size_bytes()))
    }

    /// 列目录：逻辑 key（`"/"` 表示工作目录根），返回解密后的原名与条目 key。
    pub fn list(&self, path: &str) -> Result<Vec<Item>, String> {
        let entries = {
            let mut browser = self.browser.lock().unwrap_or_else(|e| e.into_inner());
            browser.list(path)?
        };
        Ok(entries
            .into_iter()
            .map(|e| Item {
                key: e.key,
                name: e.name,
                kind: if e.is_dir { "dir" } else { "file" },
                size: e.size,
                mtime: e.mtime,
                mime: e.mime,
            })
            .collect())
    }

    /// 打开一个逻辑文件（支持多物理分片），返回句柄。
    pub fn open(&self, path: &str) -> Result<i64, String> {
        let file = {
            let mut browser = self.browser.lock().unwrap_or_else(|e| e.into_inner());
            browser.open(path)?
        };
        let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(handle, Arc::new(file));
        Ok(handle)
    }

    fn file(&self, handle: i64) -> Option<Arc<OpenedFile>> {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .cloned()
    }

    /// 读明文区间：跨物理分片/容器块时按需解密，同一块第二次读起直接取缓存。
    pub fn read(&self, handle: i64, offset: u64, buf: &mut [u8]) -> Result<usize, String> {
        let file = self.file(handle).ok_or("文件已关闭")?;
        file.read_plain_at(offset, buf)
    }

    pub fn close(&self, handle: i64) {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle);
    }

    pub fn info(&self, handle: i64) -> Option<FileInfo> {
        self.file(handle).map(|f| FileInfo {
            name: f.name.clone(),
            mime: f.mime.clone(),
            size: f.size,
        })
    }

    /// 解密导出到本机文件（明文只进指定的目标文件，由 Kotlin 侧复制到用户可见目录后清理）。
    /// 先写同目录临时文件，完成后原子改名到 `dest`；失败/取消时删除临时文件，避免留下半截明文。
    /// 传入 `job` 时回调进度并响应取消。
    pub fn export_file(
        &self,
        key: &str,
        dest: &str,
        job: Option<&Arc<Job>>,
    ) -> Result<(), String> {
        // 防御性校验：导出路径不允许包含 `..` 段，文件名不能是空/`.`/`..`（调用方已做名称净化）。
        let dest_path = std::path::Path::new(dest);
        let bad_name = dest_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.is_empty() || n == "." || n == "..")
            .unwrap_or(true);
        if dest.trim().is_empty()
            || bad_name
            || dest_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("导出路径不合法".to_string());
        }
        let file = {
            let mut browser = self.browser.lock().unwrap_or_else(|e| e.into_inner());
            browser.open(key)?
        };
        let total = file.size;
        if let Some(j) = job {
            j.total.store(total, Ordering::Relaxed);
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = format!("{dest}.part-{nanos:x}");
        let write_result = (|| -> Result<(), String> {
            let out = std::fs::File::create(&tmp).map_err(|e| format!("创建导出文件失败：{e}"))?;
            let mut writer = std::io::BufWriter::new(out);
            match job {
                Some(j) => {
                    let mut counting = ExportWriter {
                        inner: &mut writer,
                        done: 0,
                        job: j,
                    };
                    file.decrypt_to(&mut counting).map_err(|e| {
                        if j.cancelled.load(Ordering::Relaxed) {
                            "已取消".to_string()
                        } else {
                            e
                        }
                    })?;
                }
                None => {
                    file.decrypt_to(&mut writer).map_err(|e| e.to_string())?;
                }
            }
            writer.flush().map_err(|e| format!("写入导出文件失败：{e}"))?;
            Ok(())
        })();
        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp, dest) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("保存导出文件失败：{e}"));
        }
        if let Some(j) = job {
            j.done.store(total, Ordering::Relaxed);
        }
        Ok(())
    }
}

/// 导出时统计已写明文字节并转发进度/取消的写入包装。
struct ExportWriter<'a> {
    inner: &'a mut std::io::BufWriter<std::fs::File>,
    done: u64,
    job: &'a Arc<Job>,
}

impl Write for ExportWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.job.cancelled.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("已取消"));
        }
        let n = self.inner.write(buf)?;
        self.done += n as u64;
        self.job.done.store(self.done, Ordering::Relaxed);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

// ───────── 渠道 / 账号 / 会话管理 ─────────

const CHANNEL_IDS: [&str; 6] = ["webdav", "tianyi", "lanzou", "baidu", "quark", "aliyun"];

fn new_backend(channel: &str) -> Result<Box<dyn Backend>, String> {
    match channel {
        "webdav" => Ok(Box::new(fsc_webdav::WebdavBackend::default())),
        "tianyi" => Ok(Box::new(fsc_tianyi::TianyiBackend::default())),
        "lanzou" => Ok(Box::new(fsc_lanzou::LanzouBackend::default())),
        "baidu" => Ok(Box::new(fsc_baidu::BaiduBackend::default())),
        "quark" => Ok(Box::new(fsc_quark::QuarkBackend::default())),
        "aliyun" => Ok(Box::new(fsc_aliyun::AliyunBackend::default())),
        other => Err(format!("未知渠道：{other}")),
    }
}

/// 确保网盘根目录下存在 `云上时光` 工作目录（缺失则创建）。
fn ensure_work_dir(backend: &dyn Backend) -> Result<String, String> {
    let path = default_work_dir();
    match backend.stat(&path) {
        Ok(e) if e.kind == fsc_plugin::EntryKind::Dir => Ok(path),
        Ok(_) => Err(format!("网盘根目录同名位置不是文件夹：{path}")),
        Err(e) if is_missing_error(&e) => {
            backend
                .mkdir(&path)
                .map_err(|err| format!("创建工作目录「{path}」失败：{err}"))?;
            Ok(path)
        }
        Err(e) => Err(format!("检查工作目录「{path}」失败：{e}")),
    }
}

struct State {
    data_dir: PathBuf,
    /// 会话 id → 会话句柄（`Arc` 克隆后可在不持全局锁的情况下做网络 IO）。
    sessions: HashMap<i64, Arc<Session>>,
    next_session: i64,
    /// 登录中的 Backend（auth 状态机），连接成功后移入会话。
    pending: HashMap<String, Box<dyn Backend>>,
    accounts: Vec<Account>,
}

impl State {
    fn load_accounts(dir: &PathBuf) -> Vec<Account> {
        fsc_auth::load_accounts(dir)
    }

    fn save_accounts(&self) -> Result<(), String> {
        fsc_auth::save_accounts(&self.data_dir, &self.accounts)
    }

    fn account_public(&self, a: &Account) -> Value {
        json!({
            "channel": a.channel,
            "url": a.url,
            "username": a.username,
            "extra": a.extra,
            "remark": a.remark,
            "name": a.name,
            "label": account_label(a),
            "connected": self.sessions.values().any(|s| s.url == a.url),
        })
    }
}

static STATE: RwLock<Option<State>> = RwLock::new(None);

/// 全局设置（与桌面 `settings.json` 同格式，安卓存于 `dataDir/settings.json`）。
static SETTINGS: RwLock<Option<fsc_settings::Settings>> = RwLock::new(None);

/// 维护操作（清理孤儿/修复索引）期间禁止上传/删除/改名/建目录，避免误删在途上传的分片。
static MAINTENANCE: AtomicBool = AtomicBool::new(false);

struct MaintenanceGuard;

impl Drop for MaintenanceGuard {
    fn drop(&mut self) {
        MAINTENANCE.store(false, Ordering::SeqCst);
    }
}

fn ensure_not_maintaining() -> Result<(), String> {
    if MAINTENANCE.load(Ordering::SeqCst) {
        return Err("正在执行维护操作，请稍后再试".to_string());
    }
    Ok(())
}

fn begin_maintenance() -> Result<MaintenanceGuard, String> {
    if MAINTENANCE.swap(true, Ordering::SeqCst) {
        return Err("已有维护操作正在进行，请稍候".to_string());
    }
    let guard = MaintenanceGuard;
    if !jobs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
    {
        return Err("有传输任务正在进行，请等待完成或取消后再操作".to_string());
    }
    Ok(guard)
}

fn settings_snapshot() -> fsc_settings::Settings {
    SETTINGS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

fn op_dir(dir: &str) -> String {
    let t = dir.trim();
    if t.is_empty() || t == "/" {
        default_work_dir()
    } else {
        t.to_string()
    }
}

fn state_read() -> std::sync::RwLockReadGuard<'static, Option<State>> {
    STATE.read().unwrap_or_else(|e| e.into_inner())
}

fn state_write() -> std::sync::RwLockWriteGuard<'static, Option<State>> {
    STATE.write().unwrap_or_else(|e| e.into_inner())
}

/// 取会话句柄：只在读锁内克隆 `Arc`，网络 IO 在锁外进行。
fn session_of(sid: i64) -> Result<Arc<Session>, String> {
    let guard = state_read();
    let state = guard
        .as_ref()
        .ok_or_else(|| "安卓内核尚未初始化".to_string())?;
    state
        .sessions
        .get(&sid)
        .cloned()
        .ok_or_else(|| "网盘空间已断开".to_string())
}

fn all_sessions() -> Result<Vec<Arc<Session>>, String> {
    let guard = state_read();
    let state = guard
        .as_ref()
        .ok_or_else(|| "安卓内核尚未初始化".to_string())?;
    Ok(state.sessions.values().cloned().collect())
}

/// 按句柄找已打开的文件：不持全局锁，读取/播放期间不会被上传或列目录阻塞。
fn file_of(handle: i64) -> Result<Arc<OpenedFile>, String> {
    for session in all_sessions()? {
        if let Some(file) = session.file(handle) {
            return Ok(file);
        }
    }
    Err("文件已关闭".to_string())
}

// ───────── 长任务（上传/导出 的进度与取消；按约定不做断点续传） ─────────

pub struct Job {
    done: AtomicU64,
    total: AtomicU64,
    cancelled: AtomicBool,
}

static JOBS: OnceLock<Mutex<HashMap<String, Arc<Job>>>> = OnceLock::new();

fn jobs() -> &'static Mutex<HashMap<String, Arc<Job>>> {
    JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn job_of(id: &str) -> Option<Arc<Job>> {
    jobs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned()
}

fn parse_policy(params: &Value) -> ConflictPolicy {
    match params.get("policy").and_then(Value::as_str).unwrap_or("error") {
        "rename" => ConflictPolicy::Rename,
        "overwrite" => ConflictPolicy::Overwrite,
        "skip" => ConflictPolicy::Skip,
        _ => ConflictPolicy::Error,
    }
}

/// 从请求参数构造上传输入源：安卓传 `fd`（ContentResolver 打开的 ParcelFileDescriptor，
/// 流式读取，不再把整份明文复制进 cache），兼容入口传 `localPath`。
fn upload_from_params(
    space: &fsc_space::Space,
    dir: &str,
    name: &str,
    mime: &str,
    policy: ConflictPolicy,
    params: &Value,
    job: Option<&Arc<Job>>,
) -> Result<UploadOutcome, String> {
    let progress = |done: u64, total: u64| {
        if let Some(j) = job {
            j.done.store(done, Ordering::Relaxed);
            j.total.store(total, Ordering::Relaxed);
        }
    };
    let cancelled = || {
        job.map(|j| j.cancelled.load(Ordering::Relaxed))
            .unwrap_or(false)
    };
    if let Some(fd) = params.get("fd").and_then(Value::as_i64) {
        #[cfg(unix)]
        {
            use std::os::unix::io::FromRawFd;
            // 不接管 fd 所有权：Kotlin 侧在本次调用返回后关闭 ParcelFileDescriptor。
            let file =
                unsafe { std::mem::ManuallyDrop::new(std::fs::File::from_raw_fd(fd as i32)) };
            let size = match params.get("size").and_then(Value::as_u64) {
                Some(s) => s,
                None => file
                    .metadata()
                    .map_err(|e| format!("读取文件大小失败：{e}"))?
                    .len(),
            };
            let mut reader: &std::fs::File = &file;
            return space.upload_encrypt_stream(
                dir, name, size, mime, &mut reader, policy, &progress, &cancelled,
            );
        }
        #[cfg(not(unix))]
        {
            let _ = fd;
            return Err("当前平台不支持按文件描述符上传".to_string());
        }
    }
    let local_path = params
        .get("localPath")
        .and_then(Value::as_str)
        .ok_or("缺少本地文件")?;
    let meta = std::fs::metadata(local_path).map_err(|e| format!("读取本地文件失败：{e}"))?;
    let mut file = std::fs::File::open(local_path).map_err(|e| format!("打开本地文件失败：{e}"))?;
    let size = params
        .get("size")
        .and_then(Value::as_u64)
        .unwrap_or(meta.len());
    space.upload_encrypt_stream(
        dir, name, size, mime, &mut file, policy, &progress, &cancelled,
    )
}

/// 建连：除短暂的注册表更新外，连接/建索引/落账号都在锁外进行（不阻塞正在进行的浏览与播放）。
fn connect_account(
    channel: &str,
    url: &str,
    username: &str,
    password: &str,
    extra: &str,
    remark: &str,
) -> Result<Value, String> {
    // 同一渠道登录中的 Backend 直接复用（短信/扫码/网页授权后的登录态在里面）；
    // 否则（保存账号重连 / WebDAV 表单）新建一个 Backend。
    let pending = {
        let mut guard = state_write();
        let state = guard
            .as_mut()
            .ok_or_else(|| "安卓内核尚未初始化".to_string())?;
        state.pending.remove(channel)
    };
    let mut backend = match pending {
        Some(b) => b,
        None => new_backend(channel)?,
    };
    backend.connect_with_extra(url, username, password, extra)?;
    let name = backend.name().to_string();
    let _ = ensure_work_dir(&*backend)?;
    let backend_arc: Arc<dyn Backend> = Arc::from(backend);
    let account = Account {
        channel: channel.to_string(),
        url: url.to_string(),
        username: username.to_string(),
        password: password.to_string(),
        extra: extra.to_string(),
        remark: remark.trim().to_string(),
        name: name.clone(),
    };
    let label = account_label(&account);
    let session = Session::from_backend(backend_arc, url, &label, channel)?;

    let mut guard = state_write();
    let state = guard
        .as_mut()
        .ok_or_else(|| "安卓内核尚未初始化".to_string())?;
    // 同 url 的旧会话先移除
    state.sessions.retain(|_, s| s.url != url);
    let sid = state.next_session;
    state.next_session += 1;
    if let Some(existing) = state.accounts.iter_mut().find(|a| a.url == url) {
        *existing = account;
    } else {
        state.accounts.push(account);
    }
    // 账号表落盘失败不阻断连接，只记录。
    if let Err(e) = state.save_accounts() {
        eprintln!("[android] 保存账号失败：{e}");
    }
    state.sessions.insert(sid, Arc::new(session));
    Ok(json!({
        "session": sid,
        "url": url,
        "label": label,
        "channel": channel,
        "name": name,
    }))
}

fn handle_api(method: &str, params: Value) -> Result<Value, String> {
    match method {
        "init" => {
            let dir = params
                .get("dataDir")
                .and_then(Value::as_str)
                .ok_or("缺少 dataDir")?
                .trim()
                .to_string();
            if dir.is_empty() {
                return Err("dataDir 为空".to_string());
            }
            std::fs::create_dir_all(&dir).map_err(|e| format!("创建数据目录失败：{e}"))?;
            // 插件代码用 FSC_DATA_DIR 存令牌（data/<channel>/<uid>.tok）。
            std::env::set_var("FSC_DATA_DIR", &dir);
            let mut guard = state_write();
            if guard.is_none() {
                let path = PathBuf::from(&dir);
                let accounts = State::load_accounts(&path);
                let settings = fsc_settings::Settings::load_from(&path.join("settings.json")).normalized();
                *SETTINGS.write().unwrap_or_else(|e| e.into_inner()) = Some(settings);
                *guard = Some(State {
                    data_dir: path,
                    sessions: HashMap::new(),
                    next_session: 1,
                    pending: HashMap::new(),
                    accounts,
                });
            }
            Ok(json!({ "dataDir": dir }))
        }
        "settings_get" => {
            let s = settings_snapshot();
            serde_json::to_value(s).map_err(|e| e.to_string())
        }
        "settings_set" => {
            // 支持部分字段更新：把传入字段合并进当前设置后统一钳制并落盘。
            let current = serde_json::to_value(settings_snapshot()).map_err(|e| e.to_string())?;
            let mut merged = match current {
                Value::Object(map) => map,
                _ => serde_json::Map::new(),
            };
            if let Some(obj) = params.as_object() {
                for (k, v) in obj {
                    merged.insert(k.clone(), v.clone());
                }
            }
            let next = serde_json::from_value::<fsc_settings::Settings>(Value::Object(merged))
                .map_err(|e| format!("设置格式不正确：{e}"))?
                .normalized();
            let path = {
                let guard = state_read();
                guard
                    .as_ref()
                    .ok_or_else(|| "安卓内核尚未初始化".to_string())?
                    .data_dir
                    .join("settings.json")
            };
            next.save_to(&path)?;
            *SETTINGS.write().unwrap_or_else(|e| e.into_inner()) = Some(next.clone());
            serde_json::to_value(next).map_err(|e| e.to_string())
        }
        "channels" => {
            let mut out = Vec::new();
            for id in CHANNEL_IDS {
                let backend = new_backend(id)?;
                let methods = backend.auth_methods();
                out.push(json!({
                    "id": id,
                    "channelId": backend.channel_id(),
                    "name": backend.name(),
                    "methods": methods,
                }));
            }
            Ok(Value::Array(out))
        }
        "auth" => {
            let channel = params.get("channel").and_then(Value::as_str).ok_or("缺少 channel")?;
            let op = params.get("op").and_then(Value::as_str).ok_or("缺少 op")?;
            let op_params = params.get("params").cloned().unwrap_or(Value::Null);
            // 取出登录态在锁外做网络 IO，完成后放回（不持全局锁，避免阻塞浏览/播放）。
            let backend = {
                let mut guard = state_write();
                let state = guard
                    .as_mut()
                    .ok_or_else(|| "安卓内核尚未初始化".to_string())?;
                match state.pending.remove(channel) {
                    Some(b) => b,
                    None => new_backend(channel)?,
                }
            };
            let result = backend.auth(op, op_params);
            {
                let mut guard = state_write();
                if let Some(state) = guard.as_mut() {
                    state.pending.insert(channel.to_string(), backend);
                }
            }
            result
        }
        "auth_cancel" => {
            // 取消登录/切换渠道时清理 pending 里的后端，避免下次复用带过期二维码/会话状态的实例。
            let channel = params.get("channel").and_then(Value::as_str).unwrap_or("");
            let mut guard = state_write();
            if let Some(state) = guard.as_mut() {
                if channel.is_empty() {
                    state.pending.clear();
                } else {
                    state.pending.remove(channel);
                }
            }
            Ok(json!({ "ok": true }))
        }
        "update_account" => {
            let url = params
                .get("url")
                .and_then(Value::as_str)
                .ok_or("缺少 url")?
                .to_string();
            let remark = params
                .get("remark")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let mut guard = state_write();
            let state = guard
                .as_mut()
                .ok_or_else(|| "安卓内核尚未初始化".to_string())?;
            let updated = {
                let Some(acc) = state.accounts.iter_mut().find(|a| a.url == url) else {
                    return Err("找不到已保存账号".to_string());
                };
                acc.remark = remark;
                acc.clone()
            };
            let label = account_label(&updated);
            state.save_accounts()?;
            for s in state.sessions.values() {
                if s.url == url {
                    s.set_label(label.clone());
                }
            }
            Ok(state.account_public(&updated))
        }
        "refresh" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let session = session_of(sid)?;
            session.refresh();
            Ok(json!({ "ok": true }))
        }
        "quota" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let session = session_of(sid)?;
            let q = session.backend.quota()?;
            Ok(json!({ "used": q.used, "total": q.total }))
        }
        "maintain_scan" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let dir = op_dir(params.get("dir").and_then(Value::as_str).unwrap_or("/"));
            let session = session_of(sid)?;
            let space = session.space()?;
            let report = space.maintain_scan(&dir)?;
            serde_json::to_value(report).map_err(|e| e.to_string())
        }
        "maintain_clean_orphans" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let dir = op_dir(params.get("dir").and_then(Value::as_str).unwrap_or("/"));
            let _guard = begin_maintenance()?;
            let session = session_of(sid)?;
            let space = session.space()?;
            let msg = space.maintain_clean_orphans(&dir)?;
            Ok(json!({ "message": msg }))
        }
        "search" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let query = params.get("query").and_then(Value::as_str).unwrap_or("");
            let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
            let session = session_of(sid)?;
            let space = session.space()?;
            let hits = space.search(query, limit)?;
            serde_json::to_value(hits).map_err(|e| e.to_string())
        }
        "maintain_rebuild_dir_sizes" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let _guard = begin_maintenance()?;
            let session = session_of(sid)?;
            let space = session.space()?;
            let (changed, total) = space.maintain_rebuild_dir_sizes()?;
            Ok(json!({
                "message": format!("已重建目录大小：更新 {changed} 个目录索引，共 {total} 字节"),
            }))
        }
        "maintain_repair_index" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let dir = op_dir(params.get("dir").and_then(Value::as_str).unwrap_or("/"));
            let candidate = params
                .get("candidate")
                .and_then(Value::as_str)
                .ok_or("缺少 candidate")?
                .to_string();
            let _guard = begin_maintenance()?;
            let session = session_of(sid)?;
            let space = session.space()?;
            let msg = space.maintain_repair_index(&dir, &candidate)?;
            Ok(json!({ "message": msg }))
        }
        "connect" => {
            let channel = params.get("channel").and_then(Value::as_str).ok_or("缺少 channel")?.to_string();
            let url = params.get("url").and_then(Value::as_str).unwrap_or("").to_string();
            let username = params.get("username").and_then(Value::as_str).unwrap_or("").to_string();
            let password = params.get("password").and_then(Value::as_str).unwrap_or("").to_string();
            let extra = params.get("extra").and_then(Value::as_str).unwrap_or("").to_string();
            let remark = params.get("remark").and_then(Value::as_str).unwrap_or("").to_string();
            connect_account(&channel, &url, &username, &password, &extra, &remark)
        }
        "connect_saved" => {
            let url = params.get("url").and_then(Value::as_str).ok_or("缺少 url")?.to_string();
            let account = {
                let guard = state_read();
                let state = guard
                    .as_ref()
                    .ok_or_else(|| "安卓内核尚未初始化".to_string())?;
                state
                    .accounts
                    .iter()
                    .find(|a| a.url == url)
                    .cloned()
                    .ok_or_else(|| "找不到已保存账号".to_string())?
            };
            connect_account(
                &account.channel,
                &account.url,
                &account.username,
                &account.password,
                &account.extra,
                &account.remark,
            )
        }
        "accounts" => {
            let guard = state_read();
            let state = guard
                .as_ref()
                .ok_or_else(|| "安卓内核尚未初始化".to_string())?;
            let accounts: Vec<Value> = state.accounts.iter().map(|a| state.account_public(a)).collect();
            let mut sessions = Vec::new();
            for (sid, s) in &state.sessions {
                sessions.push(json!({
                    "session": sid,
                    "url": s.url,
                    "label": s.label(),
                    "channel": s.channel,
                }));
            }
            Ok(json!({ "accounts": accounts, "sessions": sessions }))
        }
        "remove_account" | "logout" => {
            let url = params.get("url").and_then(Value::as_str).unwrap_or("");
            let sid = params.get("session").and_then(Value::as_i64);
            let mut guard = state_write();
            let state = guard
                .as_mut()
                .ok_or_else(|| "安卓内核尚未初始化".to_string())?;
            if !url.is_empty() {
                state.accounts.retain(|a| a.url != url);
                let _ = state.save_accounts();
                state.sessions.retain(|_, s| s.url != url);
            }
            if let Some(id) = sid {
                state.sessions.remove(&id);
            }
            Ok(json!({ "ok": true }))
        }
        "mkdir" => {
            ensure_not_maintaining()?;
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let parent = op_dir(params.get("parent").and_then(Value::as_str).unwrap_or("/"));
            let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let session = session_of(sid)?;
            let space = session.space()?;
            let e = space.create_dir(&parent, &name)?;
            Ok(json!({ "name": e.name }))
        }
        "rename" => {
            ensure_not_maintaining()?;
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let key = params.get("key").and_then(Value::as_str).ok_or("缺少 key")?.to_string();
            let new_name = params.get("new_name").and_then(Value::as_str).unwrap_or("").to_string();
            let session = session_of(sid)?;
            let space = session.space()?;
            let msg = space.rename(&key, &new_name)?;
            Ok(json!({ "message": msg }))
        }
        "delete" => {
            ensure_not_maintaining()?;
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let keys: Vec<String> = params
                .get("keys")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            let job_id = params
                .get("job")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let session = session_of(sid)?;
            let space = session.space()?;
            let job = job_id.as_ref().map(|id| {
                let job = Arc::new(Job {
                    done: AtomicU64::new(0),
                    total: AtomicU64::new(keys.len() as u64),
                    cancelled: AtomicBool::new(false),
                });
                jobs()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id.clone(), job.clone());
                job
            });
            let progress = |done: u64, total: u64| {
                if let Some(j) = &job {
                    j.done.store(done, Ordering::Relaxed);
                    j.total.store(total, Ordering::Relaxed);
                }
            };
            let cancelled = || {
                job.as_ref()
                    .map(|j| j.cancelled.load(Ordering::Relaxed))
                    .unwrap_or(false)
            };
            let result = space.delete_with_progress(&keys, &progress, &cancelled);
            if let Some(id) = &job_id {
                jobs()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(id);
            }
            let msg = result?;
            Ok(json!({ "message": msg }))
        }
        "upload" => {
            ensure_not_maintaining()?;
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let dir = op_dir(params.get("dir").and_then(Value::as_str).unwrap_or("/"));
            let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let mime = params.get("mime").and_then(Value::as_str).unwrap_or("").to_string();
            let policy = parse_policy(&params);
            let job_id = params
                .get("job")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let session = session_of(sid)?;
            let space = session.space()?;
            let job = job_id.as_ref().map(|id| {
                let job = Arc::new(Job {
                    done: AtomicU64::new(0),
                    total: AtomicU64::new(params.get("size").and_then(Value::as_u64).unwrap_or(0)),
                    cancelled: AtomicBool::new(false),
                });
                jobs()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id.clone(), job.clone());
                job
            });
            let result = upload_from_params(&space, &dir, &name, &mime, policy, &params, job.as_ref());
            if let Some(id) = &job_id {
                jobs()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(id);
            }
            match result? {
                UploadOutcome::Uploaded(e) => {
                    Ok(json!({ "skipped": false, "name": e.name, "size": e.size }))
                }
                UploadOutcome::Skipped => Ok(json!({ "skipped": true })),
            }
        }
        "job_status" => {
            let id = params.get("job").and_then(Value::as_str).ok_or("缺少 job")?;
            match job_of(id) {
                Some(j) => Ok(json!({
                    "done": j.done.load(Ordering::Relaxed),
                    "total": j.total.load(Ordering::Relaxed),
                    "cancelled": j.cancelled.load(Ordering::Relaxed),
                })),
                None => Ok(json!({
                    "done": 0,
                    "total": 0,
                    "cancelled": false,
                    "finished": true,
                })),
            }
        }
        "job_cancel" => {
            let id = params.get("job").and_then(Value::as_str).ok_or("缺少 job")?;
            if let Some(j) = job_of(id) {
                j.cancelled.store(true, Ordering::Relaxed);
            }
            Ok(json!({ "ok": true }))
        }
        "export" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let key = params.get("key").and_then(Value::as_str).ok_or("缺少 key")?.to_string();
            let dest = params.get("dest").and_then(Value::as_str).ok_or("缺少导出路径")?.to_string();
            let job_id = params
                .get("job")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let session = session_of(sid)?;
            let job = job_id.as_ref().map(|id| {
                let job = Arc::new(Job {
                    done: AtomicU64::new(0),
                    total: AtomicU64::new(0),
                    cancelled: AtomicBool::new(false),
                });
                jobs()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id.clone(), job.clone());
                job
            });
            let result = session.export_file(&key, &dest, job.as_ref());
            if let Some(id) = &job_id {
                jobs()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(id);
            }
            result?;
            Ok(json!({ "ok": true }))
        }
        "list" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let path = params.get("path").and_then(Value::as_str).unwrap_or("/").to_string();
            let session = session_of(sid)?;
            let items = session.list(&path)?;
            Ok(serde_json::to_value(items).map_err(|e| e.to_string())?)
        }
        "open" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let key = params.get("key").and_then(Value::as_str).ok_or("缺少 key")?.to_string();
            let session = session_of(sid)?;
            let handle = session.open(&key)?;
            Ok(json!({ "handle": handle }))
        }
        "info" => {
            let handle = params.get("handle").and_then(Value::as_i64).ok_or("缺少 handle")?;
            let f = file_of(handle)?;
            Ok(json!({ "name": f.name, "mime": f.mime, "size": f.size }))
        }
        "close" => {
            let handle = params.get("handle").and_then(Value::as_i64).ok_or("缺少 handle")?;
            for session in all_sessions()? {
                session.close(handle);
            }
            Ok(json!({ "ok": true }))
        }
        other => Err(format!("未知方法：{other}")),
    }
}

/// JNI 边界：Rust 的 panic 不能穿过 C 的调用栈，拦下来变成错误返回。
fn guarded<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err("内部错误".to_string()))
}

fn to_jstring(env: &JNIEnv, text: &str) -> jstring {
    env.new_string(text)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn read_string(env: &mut JNIEnv, text: &JString) -> Result<String, String> {
    env.get_string(text)
        .map(|s| s.into())
        .map_err(|e| e.to_string())
}

/// 统一控制面：`api(method, paramsJson)` 返回 `{"ok":true,"data":...}` 或 `{"ok":false,"error":"..."}`。
#[no_mangle]
pub extern "system" fn Java_com_fsc_android_Native_api<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    method: JString<'local>,
    params: JString<'local>,
) -> jstring {
    let mut env = env;
    let result = guarded(|| {
        let method = read_string(&mut env, &method)?;
        let params_text = read_string(&mut env, &params)?;
        let params_value: Value = if params_text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&params_text).map_err(|e| format!("参数不是合法 JSON：{e}"))?
        };
        match handle_api(&method, params_value) {
            Ok(data) => Ok(serde_json::to_string(&json!({ "ok": true, "data": data })).map_err(|e| e.to_string())?),
            Err(e) => Ok(serde_json::to_string(&json!({ "ok": false, "error": e })).map_err(|e| e.to_string())?),
        }
    });
    let text = match result {
        Ok(text) => text,
        Err(e) => json!({ "ok": false, "error": e }).to_string(),
    };
    to_jstring(&env, &text)
}

/// 读明文区间到 `buf[off..off+len]`，返回读到的字节数；出错返回 -1。
#[no_mangle]
pub extern "system" fn Java_com_fsc_android_Native_read<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    offset: jlong,
    buf: JByteArray<'local>,
    off: jint,
    len: jint,
) -> jint {
    if len <= 0 || offset < 0 {
        return 0;
    }
    guarded(|| {
        let file = file_of(handle)?;
        let mut plain = vec![0u8; len as usize];
        let n = file.read_plain_at(offset as u64, &mut plain)?;
        // JNI 的字节数组是 i8。
        let bytes: &[i8] = unsafe { std::slice::from_raw_parts(plain.as_ptr() as *const i8, n) };
        env.set_byte_array_region(&buf, off, bytes)
            .map_err(|e| e.to_string())?;
        Ok(n as jint)
    })
    .unwrap_or(-1)
}


#[cfg(test)]
mod tests {
    use super::*;
    use fsc_browse::{encode_index, join_path, IndexEntry, IndexFile, INDEX_NAME, INDEX_VERSION};
    use fsc_core::{encrypt_stream, random_name, EntryKind, EncryptOptions, RootKey, DEFAULT_CHUNK_SIZE};

    #[path = "../../../webdav/tests/common/mod.rs"]
    mod common;

    use common::{Server, Store};

    const WORK: &str = "/云上时光";

    /// 把一个明文片段加密成一个 v2 容器字节（不含元数据；名称/分片只在 .fscindex 里）。
    fn container(root: &RootKey, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        encrypt_stream(
            &mut &data[..],
            data.len() as u64,
            root,
            &EncryptOptions {
                chunk_size: DEFAULT_CHUNK_SIZE,
            },
            &mut out,
        )
        .unwrap();
        out
    }

    /// 往虚拟网盘目录写入一个逻辑文件（按 `part_bytes` 拆成多个物理分片），返回索引条目。
    fn store_file(
        store: &mut Store,
        dir: &str,
        name: &str,
        data: &[u8],
        part_bytes: usize,
        root: &RootKey,
    ) -> IndexEntry {
        let mut parts = Vec::new();
        let chunks: Vec<&[u8]> = data.chunks(part_bytes.max(1)).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let pname = format!("{}-{i}", random_name());
            store.put(&join_path(dir, &pname), &container(root, chunk));
            parts.push(pname);
        }
        IndexEntry {
            name: name.to_string(),
            kind: EntryKind::File,
            phys: String::new(),
            parts,
            size: data.len() as u64,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        }
    }

    fn write_index(store: &mut Store, dir: &str, entries: Vec<IndexEntry>, root: &RootKey) {
        store.mkdir(dir);
        let idx = IndexFile {
            version: INDEX_VERSION,
            entries,
        };
        store.put(
            &join_path(dir, INDEX_NAME),
            &encode_index(&idx, root).unwrap(),
        );
    }

    /// 初始化的 v2 假网盘：工作目录 `/云上时光` 下有
    /// - 文件「视频.mp4」（3MiB+123，拆成 2 个物理分片）
    /// - 文件「说明.txt」（hello）
    /// - 目录「照片」（物理名 dirphys，里面有一个文件「风景.jpg」）
    fn seeded(ignore_range: bool) -> (Server, RootKey) {
        let root = fsc_core::builtin_root_key();
        let mut store = Store::new();
        store.mkdir(WORK);
        let dir_phys = "dirphys0001";
        store.mkdir(&join_path(WORK, dir_phys));

        let video: Vec<u8> = vec![7u8; 3 * 1024 * 1024 + 123];
        let txt = b"hello";
        let photo = b"jpeg-bytes";
        let video_entry = store_file(&mut store, WORK, "视频.mp4", &video, 1024 * 1024 + 37, &root);
        let txt_entry = store_file(&mut store, WORK, "说明.txt", txt, 1024 * 1024, &root);
        let dir_entry = IndexEntry {
            name: "照片".to_string(),
            kind: EntryKind::Dir,
            phys: dir_phys.to_string(),
            parts: Vec::new(),
            size: 0,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        };
        let photo_entry = store_file(
            &mut store,
            &join_path(WORK, dir_phys),
            "风景.jpg",
            photo,
            1024 * 1024,
            &root,
        );
        write_index(&mut store, WORK, vec![dir_entry, txt_entry, video_entry], &root);
        write_index(
            &mut store,
            &join_path(WORK, dir_phys),
            vec![photo_entry],
            &root,
        );
        if ignore_range {
            store.ignore_range = true;
        }
        let server = Server::start(store);
        (server, root)
    }

    fn item<'a>(items: &'a [Item], name: &str) -> &'a Item {
        items
            .iter()
            .find(|i| i.name == name)
            .unwrap_or_else(|| panic!("列表里没有 {name}：{:?}", items.iter().map(|i| &i.name).collect::<Vec<_>>()))
    }

    #[test]
    fn lists_v2_index_and_reads_multipart_plaintext() {
        let (server, _root) = seeded(false);
        let session = Session::connect(&server.url, "", "").unwrap();
        let items = session.list("/").unwrap();
        assert_eq!(items.len(), 3);
        // 目录在前
        assert_eq!(items[0].name, "照片");
        assert_eq!(items[0].kind, "dir");
        assert_eq!(item(&items, "视频.mp4").kind, "file");
        assert_eq!(item(&items, "视频.mp4").size, (3 * 1024 * 1024 + 123) as u64);
        assert_eq!(item(&items, "说明.txt").key.starts_with(WORK), true);

        // 多物理分片逻辑文件：整文件读取跨分片
        let video_key = item(&items, "视频.mp4").key.clone();
        let handle = session.open(&video_key).unwrap();
        let info = session.info(handle).unwrap();
        assert_eq!(info.name, "视频.mp4");
        assert_eq!(info.size, (3 * 1024 * 1024 + 123) as u64);
        let size = info.size as usize;
        let mut plain = vec![0u8; size];
        let mut done = 0;
        while done < size {
            let n = session.read(handle, done as u64, &mut plain[done..]).unwrap();
            assert!(n > 0);
            done += n;
        }
        assert_eq!(plain, vec![7u8; size]);
        // 读过的块再读：直接取缓存。
        let mut again = vec![0u8; 100];
        assert_eq!(session.read(handle, 0, &mut again).unwrap(), 100);
        assert_eq!(again, vec![7u8; 100]);
        session.close(handle);
        assert!(session.read(handle, 0, &mut again).is_err());

        // 小文件
        let h2 = session.open(&item(&items, "说明.txt").key).unwrap();
        let mut small = vec![0u8; 5];
        assert_eq!(session.read(h2, 0, &mut small).unwrap(), 5);
        assert_eq!(&small, b"hello");
        session.close(h2);
    }

    #[test]
    fn list_always_refreshes_from_latest_index() {
        let (server, root) = seeded(false);
        let session = Session::connect(&server.url, "", "").unwrap();
        let first = session.list("/").unwrap();
        assert_eq!(item(&first, "说明.txt").size, 5);

        // 模拟电脑端更新了同一目录的 .fscindex（重命名/替换同名文件）：重新列目录应直接读到新索引。
        let mut store = server.store.lock().unwrap();
        let video: Vec<u8> = vec![7u8; 3 * 1024 * 1024 + 123];
        let video_entry = store_file(&mut store, WORK, "视频.mp4", &video, 1024 * 1024 + 37, &root);
        let dir_entry = IndexEntry {
            name: "照片".to_string(),
            kind: EntryKind::Dir,
            phys: "dirphys0001".to_string(),
            parts: Vec::new(),
            size: 0,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        };
        let txt_entry = store_file(&mut store, WORK, "说明2.txt", b"world", 1024 * 1024, &root);
        write_index(&mut store, WORK, vec![dir_entry, txt_entry, video_entry], &root);
        drop(store);

        let second = session.list("/").unwrap();
        assert!(second.iter().any(|i| i.name == "说明2.txt"));
        assert!(!second.iter().any(|i| i.name == "说明.txt"));
    }

    #[test]
    fn falls_back_to_whole_file_when_range_unsupported() {
        let (server, _root) = seeded(true);
        let session = Session::connect(&server.url, "", "").unwrap();
        let items = session.list("/").unwrap();
        let handle = session.open(&item(&items, "视频.mp4").key).unwrap();
        let size = session.info(handle).unwrap().size as usize;
        // 非零偏移：服务器忽略 Range，触发整文件下载。
        let mut middle = vec![0u8; 2 * 1024 * 1024 + 5];
        assert_eq!(
            session.read(handle, 1_000_000, &mut middle).unwrap(),
            middle.len()
        );
        assert_eq!(middle, vec![7u8; middle.len()]);
        let mut tail = vec![0u8; 100];
        session
            .read(handle, size as u64 - 100, &mut tail)
            .unwrap();
        assert_eq!(tail, vec![7u8; 100]);
        session.close(handle);

        let leftovers: Vec<_> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(&format!("fsc-remote-{}-", std::process::id()))
            })
            .collect();
        assert!(leftovers.is_empty(), "临时文件没删干净：{leftovers:?}");
    }

    #[test]
    fn lists_nested_directory_with_original_names() {
        let (server, _root) = seeded(false);
        let session = Session::connect(&server.url, "", "").unwrap();
        let items = session.list("/").unwrap();
        let photos = item(&items, "照片");
        assert_eq!(photos.kind, "dir");
        let inner = session.list(&photos.key).unwrap();
        assert_eq!(inner.len(), 1);
        assert_eq!(inner[0].name, "风景.jpg");
        assert_eq!(inner[0].kind, "file");
        assert_eq!(inner[0].size, 10);
        // 目录不能按文件打开
        assert!(session.open(&photos.key).is_err());
    }
}
