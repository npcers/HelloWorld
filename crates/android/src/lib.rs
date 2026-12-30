//! 安卓端：核心库与网盘模块编译进宿主进程，通过 JNI 给 Kotlin 调用。
//!
//! v2 协议/格式：目录由 `.fscindex` 加密索引描述，逻辑文件由 1..N 个物理密文分片组成；
//! 目录解析与多分片区间读取复用 `fsc-browse`。首批内嵌渠道：WebDAV / 天翼 / 蓝奏 / 百度 / 夸克。
//! 控制面通过 `Native.api(method, paramsJson) -> envelopeJson` 统一进出，数据面 `Native.read` 读明文区间。
#![allow(linker_messages)]

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use fsc_browse::{default_work_dir, Browser, BrowseSource, OpenedFile};
use fsc_core::{Error, FileSource, ReadAt};
use fsc_plugin::{Backend, Entry as RemoteEntry, ReadError};
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jint, jlong, jstring};
use jni::JNIEnv;
use serde::{Deserialize, Serialize};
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

/// 一次网盘连接：v2 浏览引擎、已打开的逻辑文件与根密钥。
pub struct Session {
    browser: Browser,
    files: HashMap<i64, OpenedFile>,
}

impl Session {
    fn from_backend(backend: Arc<dyn Backend>) -> Result<Self, String> {
        let source: Arc<dyn BrowseSource> = Arc::new(BackendSource { backend });
        let browser = Browser::new(source, fsc_core::builtin_root_key(), &default_work_dir())?;
        browser.check_work_dir()?;
        Ok(Self {
            browser,
            files: HashMap::new(),
        })
    }

    /// 兼容旧单测/旧调用：WebDAV 直连。
    pub fn connect(url: &str, user: &str, pass: &str) -> Result<Self, String> {
        let mut backend = fsc_webdav::WebdavBackend::default();
        backend.connect(url, user, pass)?;
        let backend: Arc<dyn Backend> = Arc::new(backend);
        Self::from_backend(backend)
    }

    /// 列目录：逻辑 key（`"/"` 表示工作目录根），返回解密后的原名与条目 key。
    pub fn list(&mut self, path: &str) -> Result<Vec<Item>, String> {
        let entries = self.browser.list(path)?;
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
    pub fn open(&mut self, path: &str) -> Result<i64, String> {
        let file = self.browser.open(path)?;
        let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
        self.files.insert(handle, file);
        Ok(handle)
    }

    /// 读明文区间：跨物理分片/容器块时按需解密，同一块第二次读起直接取缓存。
    pub fn read(&self, handle: i64, offset: u64, buf: &mut [u8]) -> Result<usize, String> {
        let file = self.files.get(&handle).ok_or("文件已关闭")?;
        file.read_plain_at(offset, buf)
    }

    pub fn close(&mut self, handle: i64) {
        self.files.remove(&handle);
    }

    pub fn info(&self, handle: i64) -> Option<FileInfo> {
        self.files.get(&handle).map(|f| FileInfo {
            name: f.name.clone(),
            mime: f.mime.clone(),
            size: f.size,
        })
    }

    /// 解密导出到本机文件（明文只进指定的目标文件，由 Kotlin 侧复制到用户可见目录后清理）。
    pub fn export_file(&mut self, key: &str, dest: &str) -> Result<(), String> {
        let file = self.browser.open(key)?;
        let out = std::fs::File::create(dest).map_err(|e| format!("创建导出文件失败：{e}"))?;
        let mut writer = std::io::BufWriter::new(out);
        file.decrypt_to(&mut writer).map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| format!("写入导出文件失败：{e}"))?;
        Ok(())
    }
}

// ───────── 渠道 / 账号 / 会话管理 ─────────

/// 已保存账号（页面展示不含 password）。
#[derive(Clone, Serialize, Deserialize)]
struct Account {
    channel: String,
    url: String,
    username: String,
    password: String,
    #[serde(default)]
    extra: String,
    #[serde(default)]
    remark: String,
    /// 渠道短名（天翼/蓝奏/百度/夸克/WebDAV），显示用。
    #[serde(default)]
    name: String,
}

const CHANNEL_IDS: [&str; 5] = ["webdav", "tianyi", "lanzou", "baidu", "quark"];
const ACCOUNTS_AAD: &[u8] = b"fsc-android-accounts-v1";

fn new_backend(channel: &str) -> Result<Box<dyn Backend>, String> {
    match channel {
        "webdav" => Ok(Box::new(fsc_webdav::WebdavBackend::default())),
        "tianyi" => Ok(Box::new(fsc_tianyi::TianyiBackend::default())),
        "lanzou" => Ok(Box::new(fsc_lanzou::LanzouBackend::default())),
        "baidu" => Ok(Box::new(fsc_baidu::BaiduBackend::default())),
        "quark" => Ok(Box::new(fsc_quark::QuarkBackend::default())),
        other => Err(format!("未知渠道：{other}")),
    }
}

fn is_missing(e: &str) -> bool {
    let low = e.to_ascii_lowercase();
    e.contains("找不到") || e.contains("不存在") || low.contains("not found") || low.contains("404")
}

/// 确保网盘根目录下存在 `云上时光` 工作目录（缺失则创建）。
fn ensure_work_dir(backend: &dyn Backend) -> Result<String, String> {
    let path = "/云上时光";
    match backend.stat(path) {
        Ok(e) if e.kind == fsc_plugin::EntryKind::Dir => Ok(path.to_string()),
        Ok(_) => Err("网盘根目录同名位置不是文件夹：/云上时光".to_string()),
        Err(e) if is_missing(&e) => {
            backend
                .mkdir(path)
                .map_err(|err| format!("创建工作目录「云上时光」失败：{err}"))?;
            Ok(path.to_string())
        }
        Err(e) => Err(format!("检查工作目录「云上时光」失败：{e}")),
    }
}

struct State {
    data_dir: PathBuf,
    sessions: HashMap<i64, Session>,
    /// 会话 id → 账号 url；以及显示信息。
    session_urls: HashMap<i64, String>,
    session_labels: HashMap<i64, String>,
    session_channels: HashMap<i64, String>,
    next_session: i64,
    /// 登录中的 Backend（auth 状态机），连接成功后移入会话。
    pending: HashMap<String, Box<dyn Backend>>,
    /// 会话对应的已连接 Backend（写操作/导出重命名删除上传用）。
    backends: HashMap<i64, Arc<dyn Backend>>,
    accounts: Vec<Account>,
}

impl State {
    fn accounts_file(&self) -> PathBuf {
        self.data_dir.join("accounts.dat")
    }

    fn load_accounts(dir: &PathBuf) -> Vec<Account> {
        let path = dir.join("accounts.dat");
        let Ok(bytes) = std::fs::read(&path) else {
            return Vec::new();
        };
        let root = fsc_core::builtin_root_key();
        let Ok(plain) = fsc_core::open_blob(&root, ACCOUNTS_AAD, &bytes) else {
            return Vec::new();
        };
        serde_json::from_slice::<Vec<Account>>(&plain).unwrap_or_default()
    }

    fn save_accounts(&self) -> Result<(), String> {
        let json = serde_json::to_vec(&self.accounts).map_err(|e| e.to_string())?;
        let root = fsc_core::builtin_root_key();
        let blob = fsc_core::seal_blob(&root, ACCOUNTS_AAD, &json);
        std::fs::create_dir_all(&self.data_dir).map_err(|e| format!("创建数据目录失败：{e}"))?;
        let path = self.accounts_file();
        let tmp = self
            .data_dir
            .join(format!("accounts.{}.tmp", fsc_core::random_name()));
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(&tmp, &blob).map_err(|e| format!("写入账号失败：{e}"))?;
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return Err("保存账号失败".to_string());
        }
        Ok(())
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
            "connected": self.sessions.values().len() > 0 && self.session_urls.values().any(|u| u == &a.url),
        })
    }

    fn connect_account(
        &mut self,
        channel: &str,
        url: &str,
        username: &str,
        password: &str,
        extra: &str,
        remark: &str,
    ) -> Result<Value, String> {
        // 同一渠道登录中的 Backend 直接复用（短信/扫码/网页授权后的登录态在里面）；
        // 否则（保存账号重连 / WebDAV 表单）新建一个 Backend。
        let mut backend = match self.pending.remove(channel) {
            Some(b) => b,
            None => new_backend(channel)?,
        };
        backend.connect_with_extra(url, username, password, extra)?;
        let name = backend.name().to_string();
        let work_dir = ensure_work_dir(&*backend)?;
        drop(work_dir);
        let backend_arc: Arc<dyn Backend> = Arc::from(backend);
        let session = Session::from_backend(backend_arc.clone())?;

        // 同 url 的旧会话先移除
        let stale: Vec<i64> = self
            .session_urls
            .iter()
            .filter(|(_, u)| u.as_str() == url)
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.sessions.remove(&id);
            self.session_urls.remove(&id);
            self.session_labels.remove(&id);
            self.session_channels.remove(&id);
            self.backends.remove(&id);
        }

        let sid = self.next_session;
        self.next_session += 1;
        let account = Account {
            channel: channel.to_string(),
            url: url.to_string(),
            username: username.to_string(),
            password: password.to_string(),
            extra: extra.to_string(),
            remark: remark.trim().to_string(),
            name: name.clone(),
        };
        if let Some(existing) = self.accounts.iter_mut().find(|a| a.url == url) {
            *existing = account.clone();
        } else {
            self.accounts.push(account.clone());
        }
        // 账号表落盘失败不阻断连接，只记录。
        if let Err(e) = self.save_accounts() {
            eprintln!("[android] 保存账号失败：{e}");
        }
        let label = account_label(&account);
        self.sessions.insert(sid, session);
        self.backends.insert(sid, backend_arc);
        self.session_urls.insert(sid, url.to_string());
        self.session_labels.insert(sid, label.clone());
        self.session_channels.insert(sid, channel.to_string());
        Ok(json!({
            "session": sid,
            "url": url,
            "label": label,
            "channel": channel,
            "name": name,
        }))
    }
}

fn account_label(a: &Account) -> String {
    let who = if !a.remark.trim().is_empty() {
        a.remark.trim().to_string()
    } else if !a.username.trim().is_empty() {
        a.username.trim().to_string()
    } else if !a.url.trim().is_empty() {
        a.url.trim().to_string()
    } else {
        "账号".to_string()
    };
    if a.name.is_empty() {
        who
    } else {
        format!("{} · {}", a.name, who)
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn op_dir(dir: &str) -> String {
    let t = dir.trim();
    if t.is_empty() || t == "/" {
        default_work_dir()
    } else {
        t.to_string()
    }
}

fn space_of(state: &State, sid: i64) -> Result<fsc_space::Space, String> {
    let backend = state
        .backends
        .get(&sid)
        .cloned()
        .ok_or_else(|| "网盘空间已断开".to_string())?;
    Ok(fsc_space::Space::new(
        backend,
        fsc_core::builtin_root_key(),
        &default_work_dir(),
    ))
}

fn with_state<T>(f: impl FnOnce(&mut State) -> Result<T, String>) -> Result<T, String> {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_mut() {
        Some(state) => f(state),
        None => Err("安卓内核尚未初始化".to_string()),
    }
}

fn with_session<T>(sid: i64, f: impl FnOnce(&mut Session) -> Result<T, String>) -> Result<T, String> {
    with_state(|state| {
        let session = state
            .sessions
            .get_mut(&sid)
            .ok_or_else(|| "网盘空间已断开".to_string())?;
        f(session)
    })
}

fn with_file<T>(handle: i64, f: impl FnOnce(&Session) -> Result<T, String>) -> Result<T, String> {
    with_state(|state| {
        for session in state.sessions.values() {
            if session.files.contains_key(&handle) {
                return f(session);
            }
        }
        Err("文件已关闭".to_string())
    })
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
            let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                let path = PathBuf::from(&dir);
                let accounts = State::load_accounts(&path);
                *guard = Some(State {
                    data_dir: path,
                    sessions: HashMap::new(),
                    session_urls: HashMap::new(),
                    session_labels: HashMap::new(),
                    session_channels: HashMap::new(),
                    next_session: 1,
                    pending: HashMap::new(),
                    backends: HashMap::new(),
                    accounts,
                });
            }
            Ok(json!({ "dataDir": dir }))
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
            with_state(|state| {
                let backend = match state.pending.get_mut(channel) {
                    Some(b) => b,
                    None => {
                        state.pending.insert(channel.to_string(), new_backend(channel)?);
                        state.pending.get_mut(channel).expect("刚插入")
                    }
                };
                backend.auth(op, op_params)
            })
        }
        "connect" => {
            let channel = params.get("channel").and_then(Value::as_str).ok_or("缺少 channel")?.to_string();
            let url = params.get("url").and_then(Value::as_str).unwrap_or("").to_string();
            let username = params.get("username").and_then(Value::as_str).unwrap_or("").to_string();
            let password = params.get("password").and_then(Value::as_str).unwrap_or("").to_string();
            let extra = params.get("extra").and_then(Value::as_str).unwrap_or("").to_string();
            let remark = params.get("remark").and_then(Value::as_str).unwrap_or("").to_string();
            with_state(|state| {
                state.connect_account(&channel, &url, &username, &password, &extra, &remark)
            })
        }
        "connect_saved" => {
            let url = params.get("url").and_then(Value::as_str).ok_or("缺少 url")?.to_string();
            with_state(|state| {
                let account = state
                    .accounts
                    .iter()
                    .find(|a| a.url == url)
                    .cloned()
                    .ok_or_else(|| "找不到已保存账号".to_string())?;
                state.connect_account(
                    &account.channel,
                    &account.url,
                    &account.username,
                    &account.password,
                    &account.extra,
                    &account.remark,
                )
            })
        }
        "accounts" => with_state(|state| {
            let accounts: Vec<Value> = state.accounts.iter().map(|a| state.account_public(a)).collect();
            let mut sessions = Vec::new();
            for (sid, url) in &state.session_urls {
                sessions.push(json!({
                    "session": sid,
                    "url": url,
                    "label": state.session_labels.get(sid).cloned().unwrap_or_default(),
                    "channel": state.session_channels.get(sid).cloned().unwrap_or_default(),
                }));
            }
            Ok(json!({ "accounts": accounts, "sessions": sessions }))
        }),
        "remove_account" | "logout" => {
            let url = params.get("url").and_then(Value::as_str).unwrap_or("");
            let sid = params.get("session").and_then(Value::as_i64);
            with_state(|state| {
                if !url.is_empty() {
                    state.accounts.retain(|a| a.url != url);
                    let _ = state.save_accounts();
                    let ids: Vec<i64> = state
                        .session_urls
                        .iter()
                        .filter(|(_, u)| u.as_str() == url)
                        .map(|(id, _)| *id)
                        .collect();
                    for id in ids {
                        state.sessions.remove(&id);
                        state.session_urls.remove(&id);
                        state.session_labels.remove(&id);
                        state.session_channels.remove(&id);
                        state.backends.remove(&id);
                    }
                }
                if let Some(id) = sid {
                    state.sessions.remove(&id);
                    state.session_urls.remove(&id);
                    state.session_labels.remove(&id);
                    state.session_channels.remove(&id);
                    state.backends.remove(&id);
                }
                Ok(json!({ "ok": true }))
            })
        }
        "mkdir" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let parent = op_dir(params.get("parent").and_then(Value::as_str).unwrap_or("/"));
            let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            with_state(|state| {
                let sp = space_of(state, sid)?;
                let e = sp.create_dir(&parent, &name)?;
                Ok(json!({ "name": e.name }))
            })
        }
        "rename" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let key = params.get("key").and_then(Value::as_str).ok_or("缺少 key")?.to_string();
            let new_name = params.get("new_name").and_then(Value::as_str).unwrap_or("").to_string();
            with_state(|state| {
                let sp = space_of(state, sid)?;
                let msg = sp.rename(&key, &new_name)?;
                Ok(json!({ "message": msg }))
            })
        }
        "delete" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let keys: Vec<String> = params
                .get("keys")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            with_state(|state| {
                let sp = space_of(state, sid)?;
                let msg = sp.delete(&keys)?;
                Ok(json!({ "message": msg }))
            })
        }
        "upload" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let dir = op_dir(params.get("dir").and_then(Value::as_str).unwrap_or("/"));
            let local_path = params.get("localPath").and_then(Value::as_str).ok_or("缺少本地路径")?.to_string();
            let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let mime = params.get("mime").and_then(Value::as_str).unwrap_or("").to_string();
            with_state(|state| {
                let sp = space_of(state, sid)?;
                let e = sp.upload_encrypt(&dir, &local_path, &name, &mime)?;
                Ok(json!({ "name": e.name, "size": e.size }))
            })
        }
        "export" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let key = params.get("key").and_then(Value::as_str).ok_or("缺少 key")?.to_string();
            let dest = params.get("dest").and_then(Value::as_str).ok_or("缺少导出路径")?.to_string();
            with_session(sid, |s| s.export_file(&key, &dest))?;
            Ok(json!({ "ok": true }))
        }
        "list" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let path = params.get("path").and_then(Value::as_str).unwrap_or("/").to_string();
            let items = with_session(sid, |s| s.list(&path))?;
            Ok(serde_json::to_value(items).map_err(|e| e.to_string())?)
        }
        "open" => {
            let sid = params.get("session").and_then(Value::as_i64).ok_or("缺少 session")?;
            let key = params.get("key").and_then(Value::as_str).ok_or("缺少 key")?.to_string();
            let handle = with_session(sid, |s| s.open(&key))?;
            Ok(json!({ "handle": handle }))
        }
        "info" => {
            let handle = params.get("handle").and_then(Value::as_i64).ok_or("缺少 handle")?;
            let meta = with_file(handle, |s| s.info(handle).ok_or_else(|| "文件已关闭".to_string()))?;
            Ok(json!({ "name": meta.name, "mime": meta.mime, "size": meta.size }))
        }
        "close" => {
            let handle = params.get("handle").and_then(Value::as_i64).ok_or("缺少 handle")?;
            with_state(|state| {
                for session in state.sessions.values_mut() {
                    if session.files.contains_key(&handle) {
                        session.close(handle);
                        break;
                    }
                }
                Ok(json!({ "ok": true }))
            })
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
        let mut plain = vec![0u8; len as usize];
        let n = with_file(handle, |s| s.read(handle, offset as u64, &mut plain))?;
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
        let mut session = Session::connect(&server.url, "", "").unwrap();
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
        let mut session = Session::connect(&server.url, "", "").unwrap();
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
        let mut session = Session::connect(&server.url, "", "").unwrap();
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
        let mut session = Session::connect(&server.url, "", "").unwrap();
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
