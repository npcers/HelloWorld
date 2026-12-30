//! 阿里云盘插件：直连官方网页版接口（auth.alipan.com / api.aliyundrive.com / user.aliyundrive.com），
//! 不经过任何第三方服务器。登录令牌由宿主从官方网页 localStorage 取出后作为 refresh_token 传入，
//! 插件负责刷新、轮换落盘（extra 传入的令牌文件路径）、以及文件读写。

pub mod login;

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fsc_plugin::{
    capability, Backend, Entry, EntryKind, QuotaResult, ReadError, Upload, UploadControl,
};
use serde_json::{json, Value};

const AUTH_TOKEN: &str = "https://auth.alipan.com/v2/account/token";
const API_BASE: &str = "https://api.aliyundrive.com";
const USER_BASE: &str = "https://user.aliyundrive.com";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const DOWNLOAD_REFERER: &str = "https://www.aliyundrive.com/";
const UPLOAD_CHUNK: usize = 10 * 1024 * 1024;
const LIST_TTL: Duration = Duration::from_secs(4);
/// 路径 → 条目解析缓存（stat/open_read/read_range 共用）：目录列表回填后，同一文件多次读取不再重新列父目录。
const ITEM_TTL: Duration = Duration::from_secs(120);
const LINK_TTL_SECS: i64 = 600;

type Agent = ureq::Agent;

fn make_agent(redirects: u32) -> Agent {
    let mut b = ureq::AgentBuilder::new()
        .redirects(redirects)
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(300))
        .timeout_write(Duration::from_secs(300));
    #[cfg(feature = "tls-native")]
    {
        if let Ok(tls) = native_tls::TlsConnector::new() {
            b = b.tls_connector(Arc::new(tls));
        }
    }
    b.build()
}

struct HttpResp {
    status: u16,
    body: Vec<u8>,
    retry_after_ms: Option<u64>,
}

fn raw_request(
    agent: &Agent,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
) -> Result<HttpResp, String> {
    let mut req = agent.request(method, url);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let result = match body {
        Some(bytes) => req.send_bytes(bytes),
        None if method == "GET" => req.call(),
        None => req.send_bytes(&[]),
    };
    let resp = match result {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(e)) => return Err(format!("网络错误：{e}")),
    };
    let status = resp.status();
    let retry_after_ms = resp
        .header("x-retry-after")
        .and_then(|text| text.trim().parse::<u64>().ok());
    let mut body = Vec::new();
    resp.into_reader()
        .read_to_end(&mut body)
        .map_err(|e| format!("读取应答失败：{e}"))?;
    Ok(HttpResp {
        status,
        body,
        retry_after_ms,
    })
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn rand_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut b = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn normalize(path: &str) -> String {
    let mut out = String::new();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        out.push('/');
        out.push_str(seg);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

fn parent_of(path: &str) -> (String, String) {
    let norm = normalize(path);
    let pos = norm.rfind('/').unwrap_or(0);
    let parent = if pos == 0 {
        "/".to_string()
    } else {
        norm[..pos].to_string()
    };
    (parent, norm[pos + 1..].to_string())
}

fn err_text(resp: &HttpResp) -> String {
    let v: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
    let code = v.get("code").and_then(Value::as_str).unwrap_or("");
    let msg = v
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| v.get("msg").and_then(Value::as_str))
        .unwrap_or("");
    match code {
        "TooManyRequests" | "Throttling" => "阿里云盘请求过于频繁，请稍后再试".to_string(),
        "AccessTokenExpired" | "AccessTokenInvalid" | "RefreshTokenExpired" | "RefreshTokenInvalid" => {
            "阿里云盘登录已过期，请重新网页登录".to_string()
        }
        "PermissionDenied" => "阿里云盘授权已失效，请在阿里云盘 App 的授权管理中检查或重新登录".to_string(),
        _ => {
            if !code.is_empty() && !msg.is_empty() {
                format!("阿里云盘接口错误：{msg}（{code}）")
            } else if !code.is_empty() {
                format!("阿里云盘接口错误：{code}")
            } else if !msg.is_empty() {
                format!("阿里云盘接口错误：{msg}")
            } else if resp.status == 401 || resp.status == 403 {
                "阿里云盘登录已过期，请重新网页登录".to_string()
            } else {
                format!("阿里云盘接口错误：HTTP {}", resp.status)
            }
        }
    }
}

#[derive(Clone)]
struct TokenData {
    refresh_token: String,
    access_token: String,
    expires_at: i64,
    device_id: String,
    user_id: String,
    drive_id: String,
    backup_drive_id: String,
    display_name: String,
    user_name: String,
}

impl Default for TokenData {
    fn default() -> Self {
        Self {
            refresh_token: String::new(),
            access_token: String::new(),
            expires_at: 0,
            device_id: rand_hex(16),
            user_id: String::new(),
            drive_id: String::new(),
            backup_drive_id: String::new(),
            display_name: String::new(),
            user_name: String::new(),
        }
    }
}

fn load_state(path: &Path) -> Option<TokenData> {
    let blob = std::fs::read(path).ok()?;
    let id = fsc_core::token_id(path);
    let encrypted = fsc_core::open_token("aliyun", &id, &blob).is_some();
    let plain = fsc_core::read_token_plain("aliyun", path, &blob);
    let v: Value = serde_json::from_slice(&plain).ok()?;
    let data = TokenData {
        refresh_token: v
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        access_token: v
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        expires_at: v.get("expires_at").and_then(Value::as_i64).unwrap_or(0),
        device_id: v
            .get("device_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| rand_hex(16)),
        user_id: v
            .get("user_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        drive_id: v
            .get("drive_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        backup_drive_id: v
            .get("backup_drive_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        display_name: v
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        user_name: v
            .get("user_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    };
    // 旧版明文令牌：读到即原地改写为加密格式（失败不影响本次读取）。
    if !encrypted {
        let _ = save_state(path, &data);
    }
    Some(data)
}

fn save_state(path: &Path, state: &TokenData) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建阿里云盘令牌目录失败：{e}"))?;
    }
    let plain = serde_json::to_vec_pretty(&json!({
        "refresh_token": state.refresh_token,
        "access_token": state.access_token,
        "expires_at": state.expires_at,
        "device_id": state.device_id,
        "user_id": state.user_id,
        "drive_id": state.drive_id,
        "backup_drive_id": state.backup_drive_id,
        "display_name": state.display_name,
        "user_name": state.user_name,
    }))
    .map_err(|e| e.to_string())?;
    // 令牌不落明文：用内置根密钥加密（AAD 绑定渠道 + 文件名），唯一临时名写完原子替换。
    let blob = fsc_core::seal_token("aliyun", &fsc_core::token_id(path), &plain);
    let tmp = path.with_extension(format!("tok.{}.tmp", fsc_core::random_name()));
    std::fs::write(&tmp, &blob).map_err(|e| format!("写入阿里云盘令牌失败：{e}"))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入阿里云盘令牌失败：{e}"));
    }
    Ok(())
}

fn parse_iso_secs(text: &str) -> i64 {
    // 解析形如 2024-10-12T18:57:00.000Z 的时间为 Unix 秒；失败返回 0。
    let t = text.trim();
    if t.len() < 19 {
        return 0;
    }
    let num = |a: usize, b: usize| t.get(a..b).and_then(|s| s.parse::<i64>().ok());
    let (y, mo, d, h, mi, s) = match (
        num(0, 4),
        num(5, 7),
        num(8, 10),
        num(11, 13),
        num(14, 16),
        num(17, 19),
    ) {
        (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(s)) => (y, mo, d, h, mi, s),
        _ => return 0,
    };
    // days_from_civil (Howard Hinnant)
    let y = if mo <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    days * 86400 + h * 3600 + mi * 60 + s
}

struct Caches {
    dirs: HashMap<String, String>,
    lists: HashMap<String, (Instant, Vec<Value>)>,
    links: HashMap<String, (String, i64)>,
    /// 完整路径 → (条目 JSON, 抓取时间)
    items: HashMap<String, (Value, Instant)>,
}

impl Caches {
    fn new() -> Self {
        Self {
            dirs: HashMap::new(),
            lists: HashMap::new(),
            links: HashMap::new(),
            items: HashMap::new(),
        }
    }
    fn clear_all(&mut self) {
        self.dirs.clear();
        self.lists.clear();
        self.items.clear();
    }
}

struct AliyunClient {
    agent: Agent,
    state: Mutex<TokenData>,
    token_file: Option<PathBuf>,
    caches: Mutex<Caches>,
}

impl AliyunClient {
    fn new(state: TokenData, token_file: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            agent: make_agent(5),
            state: Mutex::new(state),
            token_file,
            caches: Mutex::new(Caches::new()),
        })
    }

    fn persist(&self, state: &TokenData) {
        if let Some(path) = &self.token_file {
            if let Err(e) = save_state(path, state) {
                eprintln!("[aliyun] 保存令牌失败：{e}");
            }
        }
    }

    fn token_request(&self, refresh_token: &str) -> Result<Value, String> {
        let body = json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
        });
        let bytes = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
        let headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("User-Agent".to_string(), UA.to_string()),
        ];
        let mut last = String::new();
        for attempt in 0..3 {
            let resp = raw_request(&self.agent, "POST", AUTH_TOKEN, &headers, Some(&bytes))?;
            if resp.status == 200 {
                let v: Value =
                    serde_json::from_slice(&resp.body).map_err(|e| format!("解析令牌应答失败：{e}"))?;
                return Ok(v);
            }
            if resp.status == 429 && attempt < 2 {
                let wait = resp.retry_after_ms.unwrap_or(800 * (attempt as u64 + 1));
                std::thread::sleep(Duration::from_millis(wait.min(10_000)));
                last = err_text(&resp);
                continue;
            }
            last = err_text(&resp);
            break;
        }
        if last.is_empty() {
            last = "阿里云盘登录已过期，请重新网页登录".to_string();
        }
        Err(format!("刷新阿里云盘令牌失败：{last}"))
    }

    fn apply_token_response(&self, state: &mut TokenData, v: &Value) -> Result<(), String> {
        let access = v
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        if access.is_empty() {
            return Err("刷新阿里云盘令牌失败：应答缺少 access_token".to_string());
        }
        state.access_token = access.to_string();
        if let Some(rt) = v.get("refresh_token").and_then(Value::as_str) {
            if !rt.is_empty() {
                state.refresh_token = rt.to_string();
            }
        }
        let expires_in = v
            .get("expires_in")
            .and_then(|x| x.as_i64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(7200);
        let margin = if expires_in > 300 { 120 } else { 0 };
        state.expires_at = now_secs() + expires_in - margin;
        if let Some(dev) = v.get("device_id").and_then(Value::as_str) {
            if !dev.is_empty() {
                state.device_id = dev.to_string();
            }
        }
        if let Some(uid) = v.get("user_id").and_then(Value::as_str) {
            if !uid.is_empty() {
                state.user_id = uid.to_string();
            }
        }
        if let Some(name) = v.get("nick_name").and_then(Value::as_str) {
            if !name.is_empty() {
                state.display_name = name.to_string();
            }
        }
        if let Some(name) = v.get("user_name").and_then(Value::as_str) {
            if !name.is_empty() {
                state.user_name = name.to_string();
                if state.display_name.is_empty() {
                    state.display_name = name.to_string();
                }
            }
        }
        Ok(())
    }

    /// 确保有可用 access_token（过期则刷新并落盘）。
    fn ensure_token(&self) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if !state.access_token.is_empty() && state.expires_at > now_secs() + 20 {
            return Ok(());
        }
        if state.refresh_token.is_empty() {
            return Err("缺少阿里云盘 refresh_token，请重新网页登录".to_string());
        }
        let rt = state.refresh_token.clone();
        let v = self.token_request(&rt)?;
        self.apply_token_response(&mut state, &v)?;
        self.persist(&state);
        Ok(())
    }

    /// 401 后刷新；若别的线程已经换过 access_token 则直接复用。
    fn refresh_after_401(&self, old_access: &str) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if state.access_token != old_access && state.expires_at > now_secs() + 20 {
            return Ok(());
        }
        if state.refresh_token.is_empty() {
            return Err("阿里云盘登录已过期，请重新网页登录".to_string());
        }
        let rt = state.refresh_token.clone();
        let v = self.token_request(&rt)?;
        self.apply_token_response(&mut state, &v)?;
        self.persist(&state);
        Ok(())
    }

    fn api_raw(
        &self,
        base: &str,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<HttpResp, String> {
        let mut refreshed = false;
        let mut rate_retries = 0u32;
        loop {
            self.ensure_token()?;
            let (token, device) = {
                let state = self.state.lock().unwrap();
                (state.access_token.clone(), state.device_id.clone())
            };
            let mut headers = vec![
                ("Authorization".to_string(), format!("Bearer {token}")),
                ("x-device-id".to_string(), device),
                ("User-Agent".to_string(), UA.to_string()),
                ("Origin".to_string(), "https://www.alipan.com".to_string()),
                ("Referer".to_string(), "https://www.alipan.com/".to_string()),
            ];
            let bytes = match body {
                Some(v) => {
                    headers.push(("Content-Type".to_string(), "application/json".to_string()));
                    Some(serde_json::to_vec(v).map_err(|e| e.to_string())?)
                }
                None => None,
            };
            let url = format!("{base}{path}");
            let resp = raw_request(&self.agent, method, &url, &headers, bytes.as_deref())?;
            if resp.status == 401 && !refreshed {
                refreshed = true;
                self.refresh_after_401(&token)?;
                continue;
            }
            if resp.status == 429 && rate_retries < 3 {
                rate_retries += 1;
                let wait = resp
                    .retry_after_ms
                    .unwrap_or(800 * rate_retries as u64);
                std::thread::sleep(Duration::from_millis(wait.min(10_000)));
                continue;
            }
            return Ok(resp);
        }
    }

    fn api_json(&self, base: &str, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let resp = self.api_raw(base, method, path, body)?;
        if !(200..300).contains(&resp.status) {
            return Err(err_text(&resp));
        }
        if resp.body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&resp.body)
            .map_err(|e| format!("解析阿里云盘应答失败：{e}"))
    }

    fn drive_id(&self) -> String {
        self.state.lock().unwrap().drive_id.clone()
    }

    fn list_children_uncached(&self, parent_id: &str) -> Result<Vec<Value>, String> {
        let drive = self.drive_id();
        let mut out = Vec::new();
        let mut marker = String::new();
        for _ in 0..500 {
            let mut body = json!({
                "drive_id": drive,
                "parent_file_id": parent_id,
                "limit": 100,
                "order_by": "name",
                "order_direction": "ASC",
            });
            if !marker.is_empty() {
                body["marker"] = json!(marker);
            }
            let v = self.api_json(API_BASE, "POST", "/adrive/v3/file/list", Some(&body))?;
            if let Some(items) = v.get("items").and_then(Value::as_array) {
                out.extend(items.iter().cloned());
            }
            marker = v
                .get("next_marker")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if marker.is_empty() {
                break;
            }
        }
        Ok(out)
    }

    fn list_children(&self, parent_id: &str) -> Result<Vec<Value>, String> {
        {
            let cache = self.caches.lock().unwrap();
            if let Some((at, items)) = cache.lists.get(parent_id) {
                if at.elapsed() < LIST_TTL {
                    return Ok(items.clone());
                }
            }
        }
        let items = self.list_children_uncached(parent_id)?;
        self.caches
            .lock()
            .unwrap()
            .lists
            .insert(parent_id.to_string(), (Instant::now(), items.clone()));
        Ok(items)
    }

    fn resolve_dir(&self, path: &str) -> Result<String, String> {
        let norm = normalize(path);
        if norm == "/" {
            return Ok("root".to_string());
        }
        {
            let cache = self.caches.lock().unwrap();
            if let Some(id) = cache.dirs.get(&norm) {
                return Ok(id.clone());
            }
        }
        let mut cur = "root".to_string();
        let mut prefix = String::new();
        for seg in norm.split('/').filter(|s| !s.is_empty()) {
            let child_path = format!("{prefix}/{seg}");
            if let Some(id) = self.caches.lock().unwrap().dirs.get(&child_path).cloned() {
                cur = id;
                prefix = child_path;
                continue;
            }
            let children = self.list_children(&cur)?;
            let found = children
                .iter()
                .find(|it| {
                    it.get("type").and_then(Value::as_str) == Some("folder")
                        && it.get("name").and_then(Value::as_str) == Some(seg)
                })
                .ok_or_else(|| format!("阿里云盘找不到目录：{seg}"))?;
            let id = found
                .get("file_id")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("阿里云盘目录缺少 file_id：{seg}"))?
                .to_string();
            self.caches
                .lock()
                .unwrap()
                .dirs
                .insert(child_path.clone(), id.clone());
            cur = id;
            prefix = child_path;
        }
        Ok(cur)
    }

    fn resolve_item(&self, path: &str) -> Result<Value, String> {
        let norm = normalize(path);
        if norm == "/" {
            return Ok(json!({
                "file_id": "root",
                "name": "/",
                "type": "folder",
                "size": 0,
            }));
        }
        {
            let cache = self.caches.lock().unwrap();
            if let Some((item, at)) = cache.items.get(&norm) {
                if at.elapsed() < ITEM_TTL {
                    return Ok(item.clone());
                }
            }
        }
        let (parent, name) = parent_of(&norm);
        if name.is_empty() {
            return Err("路径为空".to_string());
        }
        let parent_id = self.resolve_dir(&parent)?;
        let children = self.list_children(&parent_id)?;
        let found = children
            .into_iter()
            .find(|it| it.get("name").and_then(Value::as_str) == Some(name.as_str()))
            .ok_or_else(|| format!("阿里云盘找不到条目：{name}"))?;
        let mut cache = self.caches.lock().unwrap();
        cache.items.retain(|_, (_, at)| at.elapsed() < ITEM_TTL);
        cache.items.insert(norm, (found.clone(), Instant::now()));
        Ok(found)
    }

    fn clear_caches(&self) {
        self.caches.lock().unwrap().clear_all();
    }

    /// 只让某个目录的实际列表缓存失效（路径→目录 id 已缓存时），保留直链缓存。
    fn invalidate_dir(&self, path: &str) {
        let norm = normalize(path);
        let mut cache = self.caches.lock().unwrap();
        if let Some(id) = cache.dirs.get(&norm).cloned() {
            cache.lists.remove(&id);
        }
        let prefix = if norm == "/" { "/".to_string() } else { format!("{norm}/") };
        let direct = |k: &String| k.starts_with(&prefix) && !k[prefix.len()..].contains('/');
        cache.items.retain(|k, _| !direct(k));
    }

    /// 写操作后的窄失效：清该路径所在目录的列表缓存与该路径（及子树）的解析/直链缓存，
    /// 保留其它目录的列表与其它文件的直链缓存（缩略图/视频播放不受无关写入影响）。
    fn invalidate_written(&self, path: &str) {
        let norm = normalize(path);
        let (parent, _) = parent_of(&norm);
        let prefix = format!("{norm}/");
        let subtree = |k: &String| k == &norm || k.starts_with(&prefix);
        let mut cache = self.caches.lock().unwrap();
        // 该路径旧条目的直链缓存作废（覆盖写后服务端可能复用/替换 file_id）
        if let Some((item, _)) = cache.items.remove(&norm) {
            if let Some(fid) = item.get("file_id").and_then(Value::as_str) {
                cache.links.remove(fid);
            }
        }
        cache.items.retain(|k, _| !k.starts_with(&prefix));
        if let Some(id) = cache.dirs.get(&norm).cloned() {
            cache.lists.remove(&id);
        }
        if let Some(id) = cache.dirs.get(&parent).cloned() {
            cache.lists.remove(&id);
        }
        cache.dirs.retain(|k, _| !subtree(k));
        let parent_prefix = if parent == "/" { "/".to_string() } else { format!("{parent}/") };
        let direct = |k: &String| k.starts_with(&parent_prefix) && !k[parent_prefix.len()..].contains('/');
        cache.items.retain(|k, _| !direct(k));
    }

    fn download_link(&self, file_id: &str, force: bool) -> Result<String, String> {
        if !force {
            let cache = self.caches.lock().unwrap();
            if let Some((url, expires)) = cache.links.get(file_id) {
                if *expires > now_secs() + 5 {
                    return Ok(url.clone());
                }
            }
        }
        let drive = self.drive_id();
        let body = json!({
            "drive_id": drive,
            "file_id": file_id,
            "expire_sec": LINK_TTL_SECS,
        });
        let v = self.api_json(API_BASE, "POST", "/adrive/v2/file/get_download_url", Some(&body))?;
        let url = v
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "阿里云盘没有返回下载地址".to_string())?
            .to_string();
        self.caches
            .lock()
            .unwrap()
            .links
            .insert(file_id.to_string(), (url.clone(), now_secs() + LINK_TTL_SECS));
        Ok(url)
    }

    fn cdn_get(&self, url: &str, range: Option<(u64, u32)>) -> Result<HttpResp, String> {
        let mut headers = vec![
            ("Referer".to_string(), DOWNLOAD_REFERER.to_string()),
            ("User-Agent".to_string(), UA.to_string()),
            // 避免 CDN 压缩影响按区间读取的字节偏移
            ("Accept-Encoding".to_string(), "identity".to_string()),
        ];
        if let Some((offset, length)) = range {
            if length == 0 {
                return Ok(HttpResp {
                    status: 206,
                    body: Vec::new(),
                    retry_after_ms: None,
                });
            }
            let end = offset.saturating_add(length as u64).saturating_sub(1);
            headers.push(("Range".to_string(), format!("bytes={offset}-{end}")));
        }
        raw_request(&self.agent, "GET", url, &headers, None)
    }
}

// ───────── 上传 ─────────

struct AliyunUpload {
    client: Arc<AliyunClient>,
    parent_id: String,
    parent_path: String,
    name: String,
    temp: PathBuf,
    file: Option<File>,
    written: u64,
    size: u64,
}

impl Write for AliyunUpload {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("上传已结束"))?;
        let n = file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self.file.as_mut() {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

impl AliyunUpload {
    fn do_finish(mut self, control: Option<UploadControl>) -> Result<(), String> {
        let mut file = self.file.take().ok_or("上传已结束")?;
        file.flush().map_err(|e| e.to_string())?;
        drop(file);
        if self.written != self.size {
            let _ = std::fs::remove_file(&self.temp);
            return Err(format!(
                "上传字节数 {} 与声明大小 {} 不一致",
                self.written, self.size
            ));
        }
        let mut control = control;
        let result = self.upload_now(&mut control);
        let _ = std::fs::remove_file(&self.temp);
        result
    }

    fn upload_now(&mut self, control: &mut Option<UploadControl>) -> Result<(), String> {
        let client = &self.client;
        let drive = client.drive_id();
        let size = self.size;
        let part_count = if size == 0 {
            1usize
        } else {
            ((size as usize) + UPLOAD_CHUNK - 1) / UPLOAD_CHUNK
        };
        let parts: Vec<Value> = (1..=part_count).map(|n| json!({"part_number": n})).collect();
        let create_body = json!({
            "drive_id": drive,
            "parent_file_id": self.parent_id,
            "name": self.name,
            "type": "file",
            "size": size,
            "check_name_mode": "auto_rename",
            "part_info_list": parts,
        });
        let created = client.api_json(API_BASE, "POST", "/adrive/v2/file/create", Some(&create_body))?;
        let file_id = created
            .get("file_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let upload_id = created
            .get("upload_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let assigned_name = created
            .get("file_name")
            .and_then(Value::as_str)
            .unwrap_or(&self.name)
            .to_string();
        let mut urls: HashMap<usize, String> = HashMap::new();
        if let Some(arr) = created.get("part_info_list").and_then(Value::as_array) {
            for item in arr {
                let n = item
                    .get("part_number")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                if let Some(u) = item.get("upload_url").and_then(Value::as_str) {
                    if n >= 1 && !u.is_empty() {
                        urls.insert(n, u.to_string());
                    }
                }
            }
        }
        if file_id.is_empty() || upload_id.is_empty() || urls.len() < part_count {
            return Err(format!(
                "阿里云盘创建上传失败：{}",
                if let Some(msg) = created.get("message").and_then(Value::as_str) {
                    msg.to_string()
                } else {
                    "上传地址不完整".to_string()
                }
            ));
        }
        if let Some(ctl) = control.as_mut() {
            (ctl.progress)(0, size);
        }
        let mut src = File::open(&self.temp).map_err(|e| format!("打开上传临时文件失败：{e}"))?;
        let mut uploaded = 0u64;
        let fail_cleanup = |fid: &str| {
            let body = json!({"drive_id": drive, "file_id": fid});
            let _ = client.api_raw(API_BASE, "POST", "/adrive/v2/file/delete", Some(&body));
        };
        for part_no in 1..=part_count {
            if let Some(ctl) = control.as_ref() {
                if ctl.cancel.load(Ordering::Relaxed) {
                    fail_cleanup(&file_id);
                    return Err("已取消".to_string());
                }
            }
            let start = (part_no - 1) as u64 * UPLOAD_CHUNK as u64;
            let want = ((size - start).min(UPLOAD_CHUNK as u64)) as usize;
            let mut buf = vec![0u8; want];
            if want > 0 {
                src.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
                src.read_exact(&mut buf)
                    .map_err(|e| format!("读取上传临时文件失败：{e}"))?;
            }
            let url = urls.get(&part_no).cloned().ok_or("缺少分片上传地址")?;
            // 关键：PUT 上传地址不能带 Content-Type（OSS 预签名未签该头，带了会 403 SignatureDoesNotMatch）
            let put_headers = vec![("User-Agent".to_string(), UA.to_string())];
            let resp = raw_request(&client.agent, "PUT", &url, &put_headers, Some(&buf))?;
            if !(200..300).contains(&resp.status) {
                fail_cleanup(&file_id);
                return Err(format!("阿里云盘上传分片失败：{}", err_text(&resp)));
            }
            uploaded += want as u64;
            if let Some(ctl) = control.as_mut() {
                (ctl.progress)(uploaded, size);
            }
        }
        let complete_body = json!({
            "drive_id": drive,
            "file_id": file_id,
            "upload_id": upload_id,
        });
        let resp = client.api_raw(API_BASE, "POST", "/adrive/v2/file/complete", Some(&complete_body))?;
        if !(200..300).contains(&resp.status) {
            fail_cleanup(&file_id);
            return Err(format!("阿里云盘完成上传失败：{}", err_text(&resp)));
        }
        // 覆盖语义：若存在同名旧条目（索引覆盖写入等），删除旧条目；必要时把自动改名的条目改回原名。
        let children = client.list_children_uncached(&self.parent_id)?;
        let old_ids: Vec<String> = children
            .iter()
            .filter(|it| {
                it.get("name").and_then(Value::as_str) == Some(self.name.as_str())
                    && it.get("file_id").and_then(Value::as_str) != Some(file_id.as_str())
            })
            .filter_map(|it| it.get("file_id").and_then(Value::as_str).map(str::to_string))
            .collect();
        for old in &old_ids {
            let body = json!({"drive_id": drive, "file_id": old});
            let _ = client.api_raw(API_BASE, "POST", "/adrive/v2/file/delete", Some(&body));
        }
        if assigned_name != self.name {
            let update_body = json!({
                "drive_id": drive,
                "file_id": file_id,
                "name": self.name,
            });
            let resp = client.api_raw(API_BASE, "POST", "/adrive/v2/file/update", Some(&update_body))?;
            if !(200..300).contains(&resp.status) {
                return Err(format!("阿里云盘重命名上传文件失败：{}", err_text(&resp)));
            }
        }
        let full = if self.parent_path == "/" {
            format!("/{}", self.name)
        } else {
            format!("{}/{}", self.parent_path, self.name)
        };
        client.invalidate_written(&full);
        Ok(())
    }
}

impl Upload for AliyunUpload {
    fn finish(self: Box<Self>) -> Result<(), String> {
        (*self).do_finish(None)
    }
    fn finish_resumable(self: Box<Self>, control: UploadControl) -> Result<(), String> {
        (*self).do_finish(Some(control))
    }
}

// ───────── Backend ─────────

#[derive(Default)]
pub struct AliyunBackend {
    client: Option<Arc<AliyunClient>>,
    /// 原生登录会话：记录正在进行的操作（qr/sms/password）与官方会话状态。
    login: Mutex<Option<(String, crate::login::LoginSession)>>,
    /// 触发滑块验证时暂存的原始操作（op + params），滑块通过后自动重放一次。
    retry: Mutex<Option<(String, Value)>>,
    /// 当前网页登录窗口的用途："captcha"（滑块验证）或 "login"（完成登录/官方网页登录）。
    webview_mode: Mutex<String>,
}

const ALIYUN_OAUTH_URL: &str = "https://auth.alipan.com/v2/oauth/authorize?client_id=25dzX3vbYqktVxyX&redirect_uri=https%3A%2F%2Fwww.alipan.com%2Fsign%2Fcallback&response_type=code&login_type=custom&state=%7B%22origin%22%3A%22https%3A%2F%2Fwww.alipan.com%22%7D";
const ALIYUN_CALLBACK_URL: &str = "https://www.alipan.com/fsc-login-callback?token=";

/// 官方页面登录成功后从 localStorage 读 token 并跳回调地址（宿主拦截回调 URL 回传给插件）。
const ALIYUN_TOKEN_SCRIPT: &str = r#"
(function () {
  try {
    if (location.hostname !== 'www.alipan.com' && location.hostname !== 'www.aliyundrive.com') return;
    var busy = false;
    setInterval(function () {
      if (busy) return;
      try {
        var raw = localStorage.getItem('token');
        if (!raw || raw.indexOf('refresh_token') < 0) return;
        var j = JSON.parse(raw);
        if (!j || !j.refresh_token) return;
        busy = true;
        location.href = 'https://www.alipan.com/fsc-login-callback?token=' + encodeURIComponent(raw);
      } catch (e) {}
    }, 800);
  } catch (e) {}
})();
"#;

/// 安全验证小窗：只保留滑块组件；Esc 跳到取消哨兵地址。
const ALIYUN_CAPTCHA_SCRIPT: &str = r#"
(function () {
  function setup() {
    try {
      if (location.hostname !== 'passport.alipan.com') return;
      var style = document.createElement('style');
      style.textContent = 'html,body{margin:0!important;padding:0!important;height:100%!important;min-height:0!important;max-height:100%!important;overflow:hidden!important;background:#fff!important}';
      document.head && document.head.appendChild(style);
      try { window.focus(); } catch (e) {}
    } catch (e) {}
  }
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', setup);
  else setup();
  document.addEventListener('keydown', function (e) {
    if (e.key === 'Escape') location.href = 'https://passport.alipan.com/fsc-captcha-cancel';
  });
})();
"#;

/// 插件自持数据目录（宿主通过 `FSC_DATA_DIR` 注入，例如 `<程序目录>\data\aliyun`）。
fn channel_data_dir() -> Option<PathBuf> {
    let dir = std::env::var("FSC_DATA_DIR").ok()?;
    let dir = dir.trim();
    if dir.is_empty() {
        return None;
    }
    let path = PathBuf::from(dir);
    let _ = std::fs::create_dir_all(&path);
    Some(path)
}

fn default_token_path(user_id: &str) -> Option<PathBuf> {
    let safe: String = user_id
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    if safe.is_empty() {
        return None;
    }
    channel_data_dir().map(|dir| dir.join(format!("{safe}.tok")))
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&input[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}
impl AliyunBackend {
    fn client(&self) -> Result<Arc<AliyunClient>, String> {
        self.client
            .clone()
            .ok_or_else(|| "尚未连接阿里云盘".to_string())
    }
}

impl AliyunBackend {
    fn reply_connected(
        &self,
        user_id: String,
        refresh_token: String,
        access_token: String,
        expires_at: i64,
        display_name: String,
        user_name: String,
        drive_id: String,
    ) -> Result<Value, String> {
        let path = default_token_path(&user_id).ok_or("无法确定阿里云盘令牌保存位置")?;
        let data = TokenData {
            refresh_token: refresh_token.clone(),
            access_token,
            expires_at,
            device_id: rand_hex(16),
            user_id: user_id.clone(),
            drive_id,
            backup_drive_id: String::new(),
            display_name: display_name.clone(),
            user_name: user_name.clone(),
        };
        save_state(&path, &data)?;
        let login_name = if !display_name.trim().is_empty() {
            Some(display_name)
        } else if !user_name.trim().is_empty() {
            Some(user_name)
        } else {
            None
        };
        let reply = fsc_plugin::AuthReply {
            status: "connected".to_string(),
            message: None,
            image: None,
            account: Some(fsc_plugin::AccountSpec {
                url: format!("aliyun://{user_id}"),
                username: user_id,
                password: refresh_token,
                extra: String::new(),
            }),
            login_name,
            webview: None,
        };
        serde_json::to_value(reply).map_err(|e| e.to_string())
    }

    fn outcome_reply(&self, outcome: crate::login::LoginOutcome) -> Result<Value, String> {
        match outcome {
            crate::login::LoginOutcome::Tokens(t) => {
                let mut expires_at = 0i64;
                if t.expires_in > 0 {
                    expires_at = now_secs() + t.expires_in;
                }
                if expires_at <= 0 && !t.expire_time.is_empty() {
                    expires_at = parse_iso_secs(&t.expire_time);
                }
                let display_name = if !t.nick_name.is_empty() {
                    t.nick_name.clone()
                } else {
                    t.user_name.clone()
                };
                self.reply_connected(
                    t.user_id,
                    t.refresh_token,
                    t.access_token,
                    expires_at,
                    display_name,
                    t.user_name,
                    t.default_drive_id,
                )
            }
            crate::login::LoginOutcome::Redirect(url) => {
                if url.trim().is_empty() {
                    return Err("登录未返回官方跳转地址，请改用网页登录".to_string());
                }
                *self.webview_mode.lock().unwrap() = "login".to_string();
                let reply = fsc_plugin::AuthReply {
                    status: "need_webview".to_string(),
                    message: Some("正在完成登录…".to_string()),
                    image: None,
                    account: None,
                    login_name: None,
                    webview: Some(fsc_plugin::WebviewRequest {
                        title: "正在完成阿里云盘登录".to_string(),
                        url,
                        width: Some(520.0),
                        height: Some(700.0),
                        init_script: Some(ALIYUN_TOKEN_SCRIPT.to_string()),
                        cookies_in: Vec::new(),
                        extract_cookies: None,
                        success_url_prefix: Some(ALIYUN_CALLBACK_URL.to_string()),
                        cancel_url_prefix: None,
                        success_cookie_names: Vec::new(),
                        success_on_cookie_change: false,
                    }),
                };
                serde_json::to_value(reply).map_err(|e| e.to_string())
            }
        }
    }

    fn captcha_need_webview(
        &self,
        op: &str,
        params: &Value,
        session: &crate::login::LoginSession,
        url: &str,
    ) -> Result<Value, String> {
        *self.retry.lock().unwrap() = Some((op.to_string(), params.clone()));
        *self.webview_mode.lock().unwrap() = "captcha".to_string();
        let cookies = session
            .cookies()
            .into_iter()
            .map(|(name, value)| fsc_plugin::WebviewCookie {
                name,
                value,
                domain: ".alipan.com".to_string(),
            })
            .collect();
        let reply = fsc_plugin::AuthReply {
            status: "need_webview".to_string(),
            message: Some("需要完成阿里云盘安全验证…".to_string()),
            image: None,
            account: None,
            login_name: None,
            webview: Some(fsc_plugin::WebviewRequest {
                title: "阿里云盘安全验证".to_string(),
                url: url.to_string(),
                width: Some(440.0),
                height: Some(80.0),
                init_script: Some(ALIYUN_CAPTCHA_SCRIPT.to_string()),
                cookies_in: cookies,
                extract_cookies: Some(fsc_plugin::ExtractCookies {
                    domains: vec!["alipan.com".to_string()],
                    names: Vec::new(),
                }),
                success_url_prefix: None,
                cancel_url_prefix: Some("https://passport.alipan.com/fsc-captcha-cancel".to_string()),
                success_cookie_names: Vec::new(),
                success_on_cookie_change: true,
            }),
        };
        serde_json::to_value(reply).map_err(|e| e.to_string())
    }
}

impl Backend for AliyunBackend {
    fn name(&self) -> &str {
        "阿里"
    }

    fn refresh(&self) {
        if let Some(client) = &self.client {
            client.clear_caches();
        }
    }

    fn invalidate_dir(&self, path: &str) {
        if let Some(client) = &self.client {
            client.invalidate_dir(path);
        }
    }

    fn channel_id(&self) -> String {
        "aliyun".to_string()
    }

    fn auth_methods(&self) -> Vec<fsc_plugin::AuthMethod> {
        use fsc_plugin::{AuthField, AuthMethod};
        vec![
            AuthMethod::Form {
                title: Some("账号密码登录".to_string()),
                fields: vec![
                    AuthField {
                        key: "account".into(),
                        label: "阿里云盘账号（手机号/用户名）".into(),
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
            },
            AuthMethod::Sms {
                title: Some("短信登录".to_string()),
            },
            AuthMethod::Qr {
                title: Some("扫码登录".to_string()),
                kinds: Vec::new(),
            },
            AuthMethod::Webview {
                title: Some("网页登录".to_string()),
            },
        ]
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
            capability::QUOTA,
            capability::UPLOAD_RESUMABLE,
        ]
        .iter()
        .map(|c| c.to_string())
        .collect()
    }

    fn connect(&mut self, url: &str, username: &str, password: &str) -> Result<(), String> {
        self.connect_with_extra(url, username, password, "")
    }

    fn connect_with_extra(
        &mut self,
        url: &str,
        username: &str,
        password: &str,
        extra: &str,
    ) -> Result<(), String> {
        let user_id = url
            .strip_prefix("aliyun://")
            .unwrap_or(username)
            .trim()
            .to_string();
        let user_id = if user_id.is_empty() {
            username.trim().to_string()
        } else {
            user_id
        };
        if user_id.is_empty() {
            return Err("缺少阿里云盘用户标识".to_string());
        }
        let token_file = if extra.trim().is_empty() {
            default_token_path(&user_id)
        } else {
            Some(PathBuf::from(extra.trim()))
        };
        let from_file = token_file.as_deref().and_then(load_state);
        let password = password.trim();
        let mut data = match from_file {
            Some(mut s) if !s.refresh_token.is_empty() => {
                if s.user_id.is_empty() {
                    s.user_id = user_id.clone();
                }
                s
            }
            _ => {
                if password.is_empty() {
                    return Err("缺少阿里云盘 refresh_token，请重新网页登录".to_string());
                }
                let mut s = TokenData::default();
                s.refresh_token = password.to_string();
                s.user_id = user_id.clone();
                s
            }
        };
        if data.user_id.is_empty() {
            data.user_id = user_id.clone();
        }
        let client = AliyunClient::new(data, token_file);
        // 先确保能拿到有效 access_token；失败时若备用 refresh_token（宿主传入的旧值/新值）不同则回退再试。
        if let Err(first) = ensure_connected(&client) {
            let alt = password.to_string();
            let cur = client.state.lock().unwrap().refresh_token.clone();
            if !alt.is_empty() && alt != cur {
                client.state.lock().unwrap().refresh_token = alt;
                client.state.lock().unwrap().access_token.clear();
                client.state.lock().unwrap().expires_at = 0;
                if let Err(second) = ensure_connected(&client) {
                    return Err(second);
                }
            } else {
                return Err(first);
            }
        }
        // 取用户信息，确认 drive（网页默认用资源库 resource_drive_id）
        let uid = client.state.lock().unwrap().user_id.clone();
        let body = json!({ "user_id": uid });
        let info = client.api_json(USER_BASE, "POST", "/v2/user/get", Some(&body))?;
        {
            let mut state = client.state.lock().unwrap();
            let resource = info
                .get("resource_drive_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let backup = info
                .get("backup_drive_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let default = info
                .get("default_drive_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let drive = if !resource.is_empty() {
                resource.to_string()
            } else if !default.is_empty() {
                default.to_string()
            } else {
                backup.to_string()
            };
            if drive.is_empty() {
                return Err("无法获取阿里云盘空间标识（drive_id）".to_string());
            }
            state.drive_id = drive;
            state.backup_drive_id = backup.to_string();
            let nick = info.get("nick_name").and_then(Value::as_str).unwrap_or("");
            let uname = info.get("user_name").and_then(Value::as_str).unwrap_or("");
            if !nick.trim().is_empty() {
                state.display_name = nick.trim().to_string();
            } else if !uname.trim().is_empty() {
                state.display_name = uname.trim().to_string();
            } else if state.display_name.is_empty() {
                state.display_name = state.user_id.clone();
            }
            state.user_name = uname.to_string();
            client.persist(&state);
        }
        self.client = Some(client);
        Ok(())
    }

    fn stat(&self, path: &str) -> Result<Entry, String> {
        let client = self.client()?;
        let norm = normalize(path);
        if norm == "/" {
            return Ok(Entry {
                name: "/".to_string(),
                kind: EntryKind::Dir,
                size: 0,
                mtime: 0,
            });
        }
        let item = client.resolve_item(&norm)?;
        let is_dir = item.get("type").and_then(Value::as_str) == Some("folder");
        let name = parent_of(&norm).1;
        let mtime = item
            .get("updated_at")
            .or_else(|| item.get("created_at"))
            .and_then(Value::as_str)
            .map(parse_iso_secs)
            .unwrap_or(0);
        Ok(Entry {
            name,
            kind: if is_dir { EntryKind::Dir } else { EntryKind::File },
            size: if is_dir {
                0
            } else {
                item.get("size").and_then(Value::as_u64).unwrap_or(0)
            },
            mtime,
        })
    }

    fn list(&self, path: &str) -> Result<Vec<Entry>, String> {
        let client = self.client()?;
        let parent_id = client.resolve_dir(path)?;
        let children = client.list_children(&parent_id)?;
        let base = normalize(path);
        {
            // 回填 完整路径→条目：列表后 stat/open_read/read_range 解析子项不再重新列父目录
            let mut cache = client.caches.lock().unwrap();
            let now = Instant::now();
            cache.items.retain(|_, (_, at)| at.elapsed() < ITEM_TTL);
            for item in &children {
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    if !name.is_empty() {
                        let full = if base == "/" { format!("/{name}") } else { format!("{base}/{name}") };
                        cache.items.insert(full, (item.clone(), now));
                    }
                }
            }
        }
        let mut out = Vec::with_capacity(children.len());
        for item in children {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                continue;
            }
            let is_dir = item.get("type").and_then(Value::as_str) == Some("folder");
            let mtime = item
                .get("updated_at")
                .or_else(|| item.get("created_at"))
                .and_then(Value::as_str)
                .map(parse_iso_secs)
                .unwrap_or(0);
            out.push(Entry {
                name,
                kind: if is_dir { EntryKind::Dir } else { EntryKind::File },
                size: if is_dir {
                    0
                } else {
                    item.get("size").and_then(Value::as_u64).unwrap_or(0)
                },
                mtime,
            });
        }
        Ok(out)
    }

    fn read_range(&self, path: &str, offset: u64, length: u32) -> Result<Vec<u8>, ReadError> {
        let client = self.client().map_err(ReadError::Other)?;
        if length == 0 {
            return Ok(Vec::new());
        }
        let item = client.resolve_item(path).map_err(ReadError::Other)?;
        let file_id = item
            .get("file_id")
            .and_then(Value::as_str)
            .ok_or_else(|| ReadError::Other("阿里云盘条目缺少 file_id".to_string()))?
            .to_string();
        let mut last_err = None;
        for attempt in 0..2 {
            let url = client
                .download_link(&file_id, attempt > 0)
                .map_err(ReadError::Other)?;
            match client.cdn_get(&url, Some((offset, length))) {
                Ok(resp) => match resp.status {
                    206 | 200 => {
                        if offset > 0 && resp.status == 200 {
                            return Err(ReadError::NoRange);
                        }
                        let mut body = resp.body;
                        body.truncate(length as usize);
                        return Ok(body);
                    }
                    416 => return Ok(Vec::new()),
                    403 | 404 | 410 => {
                        last_err = Some(format!("阿里云盘下载失败：HTTP {}", resp.status));
                        continue;
                    }
                    code => {
                        return Err(ReadError::Other(format!(
                            "阿里云盘下载失败：HTTP {code} {}",
                            String::from_utf8_lossy(&resp.body[..resp.body.len().min(120)])
                        )));
                    }
                },
                Err(e) => return Err(ReadError::Network(e)),
            }
        }
        Err(ReadError::Other(
            last_err.unwrap_or_else(|| "阿里云盘下载失败".to_string()),
        ))
    }

    fn read_all(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), ReadError> {
        let client = self.client().map_err(ReadError::Other)?;
        let item = client.resolve_item(path).map_err(ReadError::Other)?;
        let file_id = item
            .get("file_id")
            .and_then(Value::as_str)
            .ok_or_else(|| ReadError::Other("阿里云盘条目缺少 file_id".to_string()))?
            .to_string();
        for attempt in 0..2 {
            let url = client
                .download_link(&file_id, attempt > 0)
                .map_err(ReadError::Other)?;
            let resp = match client.cdn_get(&url, None) {
                Ok(r) => r,
                Err(e) => return Err(ReadError::Network(e)),
            };
            if resp.status == 403 || resp.status == 404 || resp.status == 410 {
                continue;
            }
            if !(200..300).contains(&resp.status) {
                return Err(ReadError::Other(format!(
                    "阿里云盘下载失败：HTTP {}",
                    resp.status
                )));
            }
            return sink(&resp.body).map_err(ReadError::Other);
        }
        Err(ReadError::Other("阿里云盘下载失败：链接刷新后仍不可用".to_string()))
    }

    fn create(&self, path: &str, size: u64) -> Result<Box<dyn Upload>, String> {
        let client = self.client()?;
        let (parent, name) = parent_of(path);
        if name.is_empty() {
            return Err("文件名不能为空".to_string());
        }
        let parent_id = client.resolve_dir(&parent)?;
        let temp = std::env::temp_dir().join(format!(
            "fsc-aliyun-up-{}-{}.part",
            std::process::id(),
            rand_hex(8)
        ));
        let file = File::create(&temp).map_err(|e| format!("创建上传临时文件失败：{e}"))?;
        Ok(Box::new(AliyunUpload {
            client,
            parent_id,
            parent_path: parent,
            name,
            temp,
            file: Some(file),
            written: 0,
            size,
        }))
    }

    fn mkdir(&self, path: &str) -> Result<(), String> {
        let client = self.client()?;
        let (parent, name) = parent_of(path);
        if name.is_empty() {
            return Err("目录名不能为空".to_string());
        }
        let parent_id = client.resolve_dir(&parent)?;
        let body = json!({
            "drive_id": client.drive_id(),
            "parent_file_id": parent_id,
            "name": name,
            "type": "folder",
            "check_name_mode": "refuse",
        });
        let resp = client.api_raw(API_BASE, "POST", "/adrive/v2/file/createWithFolders", Some(&body))?;
        if !(200..300).contains(&resp.status) {
            let msg = err_text(&resp);
            if msg.contains("AlreadyExists") || msg.contains("同名") || msg.contains("exist") {
                return Err(format!("目录已存在：{name}"));
            }
            return Err(msg);
        }
        client.invalidate_written(path);
        Ok(())
    }

    fn remove(&self, path: &str) -> Result<(), String> {
        let client = self.client()?;
        let norm = normalize(path);
        if norm == "/" {
            return Err("不能删除根目录".to_string());
        }
        let item = client.resolve_item(&norm)?;
        let file_id = item
            .get("file_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "阿里云盘条目缺少 file_id".to_string())?;
        let body = json!({
            "drive_id": client.drive_id(),
            "file_id": file_id,
        });
        let resp = client.api_raw(API_BASE, "POST", "/adrive/v2/file/delete", Some(&body))?;
        if !(200..300).contains(&resp.status) {
            return Err(err_text(&resp));
        }
        client.invalidate_written(&norm);
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let client = self.client()?;
        let from_norm = normalize(from);
        let to_norm = normalize(to);
        let item = client.resolve_item(&from_norm)?;
        let file_id = item
            .get("file_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "阿里云盘条目缺少 file_id".to_string())?;
        let (to_parent, to_name) = parent_of(&to_norm);
        if to_name.is_empty() {
            return Err("目标名称不能为空".to_string());
        }
        let parent_id = client.resolve_dir(&to_parent)?;
        let body = json!({
            "drive_id": client.drive_id(),
            "file_id": file_id,
            "name": to_name,
            "parent_file_id": parent_id,
        });
        let resp = client.api_raw(API_BASE, "POST", "/adrive/v2/file/update", Some(&body))?;
        if !(200..300).contains(&resp.status) {
            return Err(err_text(&resp));
        }
        client.invalidate_written(&from_norm);
        client.invalidate_written(&to_norm);
        Ok(())
    }

    fn quota(&self) -> Result<QuotaResult, String> {
        let client = self.client()?;
        let body = json!({ "drive_id": client.drive_id() });
        let v = client.api_json(API_BASE, "POST", "/v2/drive/get", Some(&body))?;
        Ok(QuotaResult {
            used: v.get("used_size").and_then(Value::as_u64),
            total: v.get("total_size").and_then(Value::as_u64),
        })
    }

    fn account_name(&self) -> Result<String, String> {
        let client = self.client()?;
        let name = client.state.lock().unwrap().display_name.clone();
        Ok(name)
    }

    fn auth(&self, op: &str, params: Value) -> Result<Value, String> {
        let str_param = |key: &str| -> String {
            params
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        match op {
            fsc_plugin::auth_op::QR_START => {
                let mut session = crate::login::LoginSession::start()?;
                let content = session.qr_start()?;
                let image = crate::login::qr_svg_data_url(&content)?;
                *self.login.lock().unwrap() = Some(("qr".to_string(), session));
                let reply = fsc_plugin::AuthReply {
                    status: "pending".to_string(),
                    message: Some("请用阿里云盘 App 扫码并在手机上确认…".to_string()),
                    image: Some(image),
                    account: None,
                    login_name: None,
                    webview: None,
                };
                serde_json::to_value(reply).map_err(|e| e.to_string())
            }
            fsc_plugin::auth_op::QR_POLL => {
                let polled = {
                    let mut guard = self.login.lock().unwrap();
                    match guard.as_mut() {
                        Some((kind, session)) if kind == "qr" => {
                            let state = session.qr_poll()?;
                            if !matches!(state, crate::login::QrState::Waiting | crate::login::QrState::Scanned) {
                                *guard = None;
                            }
                            Some(state)
                        }
                        _ => None,
                    }
                };
                match polled {
                    None => {
                        let reply = fsc_plugin::AuthReply {
                            status: "expired".to_string(),
                            message: Some("二维码已过期，请重新获取".to_string()),
                            ..Default::default()
                        };
                        serde_json::to_value(reply).map_err(|e| e.to_string())
                    }
                    Some(crate::login::QrState::Waiting) => {
                        let reply = fsc_plugin::AuthReply {
                            status: "pending".to_string(),
                            message: Some("请用阿里云盘 App 扫码".to_string()),
                            ..Default::default()
                        };
                        serde_json::to_value(reply).map_err(|e| e.to_string())
                    }
                    Some(crate::login::QrState::Scanned) => {
                        let reply = fsc_plugin::AuthReply {
                            status: "pending".to_string(),
                            message: Some("已扫码，请在手机上确认登录".to_string()),
                            ..Default::default()
                        };
                        serde_json::to_value(reply).map_err(|e| e.to_string())
                    }
                    Some(crate::login::QrState::Expired) => {
                        let reply = fsc_plugin::AuthReply {
                            status: "expired".to_string(),
                            message: Some("二维码已过期，请重新获取".to_string()),
                            ..Default::default()
                        };
                        serde_json::to_value(reply).map_err(|e| e.to_string())
                    }
                    Some(crate::login::QrState::Confirmed(url)) => {
                        *self.webview_mode.lock().unwrap() = "login".to_string();
                        let reply = fsc_plugin::AuthReply {
                            status: "need_webview".to_string(),
                            message: Some("已确认，正在完成登录…".to_string()),
                            webview: Some(fsc_plugin::WebviewRequest {
                                title: "正在完成阿里云盘登录".to_string(),
                                url,
                                width: Some(520.0),
                                height: Some(700.0),
                                init_script: Some(ALIYUN_TOKEN_SCRIPT.to_string()),
                                cookies_in: Vec::new(),
                                extract_cookies: None,
                                success_url_prefix: Some(ALIYUN_CALLBACK_URL.to_string()),
                                cancel_url_prefix: None,
                                success_cookie_names: Vec::new(),
                                success_on_cookie_change: false,
                            }),
                            ..Default::default()
                        };
                        serde_json::to_value(reply).map_err(|e| e.to_string())
                    }
                }
            }
            fsc_plugin::auth_op::SMS_SEND => {
                let phone = str_param("phone");
                if phone.is_empty() {
                    return Err("请先输入手机号".to_string());
                }
                let outcome = {
                    let mut guard = self.login.lock().unwrap();
                    let need_new = match guard.as_ref() {
                        Some((kind, session)) => kind != "sms" || session.age().as_secs() > 300,
                        None => true,
                    };
                    if need_new {
                        *guard = Some(("sms".to_string(), crate::login::LoginSession::start()?));
                    }
                    let (_, session) = guard.as_mut().unwrap();
                    match session.send_sms(&phone) {
                        Ok(()) => Ok(None),
                        Err(e) => {
                            if let Some(url) = session.take_captcha() {
                                Ok(Some((url, session.cookies())))
                            } else {
                                Err(e)
                            }
                        }
                    }
                };
                match outcome? {
                    None => {
                        let reply = fsc_plugin::AuthReply {
                            status: "sent".to_string(),
                            message: Some("验证码已发送，请查收短信".to_string()),
                            ..Default::default()
                        };
                        serde_json::to_value(reply).map_err(|e| e.to_string())
                    }
                    Some((url, _cookies)) => {
                        let guard = self.login.lock().unwrap();
                        let (_, session) = guard.as_ref().ok_or("登录会话已失效")?;
                        self.captcha_need_webview(op, &params, session, &url)
                    }
                }
            }
            fsc_plugin::auth_op::SMS_LOGIN => {
                let phone = str_param("phone");
                let code = str_param("code");
                let result = {
                    let mut guard = self.login.lock().unwrap();
                    let Some((kind, session)) = guard.as_mut() else {
                        return Err("请先点击「获取验证码」".to_string());
                    };
                    if kind != "sms" {
                        return Err("请先点击「获取验证码」".to_string());
                    }
                    match session.login_sms(&phone, &code) {
                        Ok(outcome) => {
                            *guard = None;
                            Some(Ok(outcome))
                        }
                        Err(e) => {
                            if let Some(url) = session.take_captcha() {
                                Some(Err(url))
                            } else {
                                *guard = None;
                                return Err(e);
                            }
                        }
                    }
                };
                match result {
                    Some(Ok(outcome)) => self.outcome_reply(outcome),
                    Some(Err(url)) => {
                        let guard = self.login.lock().unwrap();
                        let (_, session) = guard.as_ref().ok_or("登录会话已失效")?;
                        self.captcha_need_webview(op, &params, session, &url)
                    }
                    None => Err("登录失败".to_string()),
                }
            }
            fsc_plugin::auth_op::FORM_LOGIN => {
                let account = str_param("account");
                let password = params
                    .get("password")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let result = {
                    let mut guard = self.login.lock().unwrap();
                    let reuse = matches!(
                        guard.as_ref(),
                        Some((kind, session)) if kind == "password" && session.age().as_secs() <= 300
                    );
                    if !reuse {
                        *guard = Some((
                            "password".to_string(),
                            crate::login::LoginSession::start()?,
                        ));
                    }
                    let (_, session) = guard.as_mut().unwrap();
                    match session.login_password(&account, &password) {
                        Ok(outcome) => {
                            *guard = None;
                            Some(Ok(outcome))
                        }
                        Err(e) => {
                            if let Some(url) = session.take_captcha() {
                                Some(Err(url))
                            } else {
                                *guard = None;
                                return Err(e);
                            }
                        }
                    }
                };
                match result {
                    Some(Ok(outcome)) => self.outcome_reply(outcome),
                    Some(Err(url)) => {
                        let guard = self.login.lock().unwrap();
                        let (_, session) = guard.as_ref().ok_or("登录会话已失效")?;
                        self.captcha_need_webview(op, &params, session, &url)
                    }
                    None => Err("登录失败".to_string()),
                }
            }
            fsc_plugin::auth_op::WEBVIEW_LOGIN => {
                *self.webview_mode.lock().unwrap() = "login".to_string();
                let reply = fsc_plugin::AuthReply {
                    status: "need_webview".to_string(),
                    message: None,
                    image: None,
                    account: None,
                    login_name: None,
                    webview: Some(fsc_plugin::WebviewRequest {
                        title: "阿里云盘登录".to_string(),
                        url: ALIYUN_OAUTH_URL.to_string(),
                        width: Some(520.0),
                        height: Some(700.0),
                        init_script: Some(ALIYUN_TOKEN_SCRIPT.to_string()),
                        cookies_in: Vec::new(),
                        extract_cookies: None,
                        success_url_prefix: Some(ALIYUN_CALLBACK_URL.to_string()),
                        cancel_url_prefix: None,
                        success_cookie_names: Vec::new(),
                        success_on_cookie_change: false,
                    }),
                };
                serde_json::to_value(reply).map_err(|e| e.to_string())
            }
            fsc_plugin::auth_op::WEBVIEW_RESULT => {
                let outcome: fsc_plugin::WebviewOutcome =
                    serde_json::from_value(params).map_err(|e| format!("登录窗口结果无效：{e}"))?;
                let mode = self.webview_mode.lock().unwrap().clone();
                if outcome.cancelled {
                    return Err(if mode == "captcha" {
                        "已取消安全验证".to_string()
                    } else {
                        "已取消登录".to_string()
                    });
                }
                match mode.as_str() {
                    "captcha" => {
                        let pairs: Vec<(String, String)> = outcome
                            .cookies
                            .into_iter()
                            .map(|c| (c.name, c.value))
                            .collect();
                        {
                            let mut guard = self.login.lock().unwrap();
                            let (_, session) = guard.as_mut().ok_or("登录会话已失效")?;
                            session.import_cookies(&pairs);
                        }
                        let (rop, rparams) = self
                            .retry
                            .lock()
                            .unwrap()
                            .take()
                            .ok_or("没有待重试的登录操作")?;
                        // 滑块通过后重放一次原操作；再次触发滑块则由宿主提示改用网页登录。
                        let retried = self.auth(&rop, rparams)?;
                        if retried.get("status").and_then(|v| v.as_str()) == Some("need_webview") {
                            return Err("仍触发阿里云盘官方安全验证，请改用「网页登录」完成".to_string());
                        }
                        Ok(retried)
                    }
                    _ => {
                        let token_raw = outcome
                            .url
                            .split_once("token=")
                            .map(|(_, rest)| rest.split('#').next().unwrap_or(rest))
                            .unwrap_or("");
                        if token_raw.is_empty() {
                            return Err("未取得阿里云盘登录令牌，请重试".to_string());
                        }
                        let decoded = percent_decode(token_raw);
                        let v: Value = serde_json::from_slice(&decoded)
                            .map_err(|e| format!("登录令牌解析失败：{e}"))?;
                        let user_id = v
                            .get("user_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let refresh = v
                            .get("refresh_token")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if user_id.is_empty() || refresh.is_empty() {
                            return Err("登录令牌缺少 user_id 或 refresh_token，请重试".to_string());
                        }
                        let access = v
                            .get("access_token")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let expires_at = v
                            .get("expires_at")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        let display = v
                            .get("nick_name")
                            .and_then(Value::as_str)
                            .or_else(|| v.get("user_name").and_then(Value::as_str))
                            .unwrap_or("")
                            .to_string();
                        let user_name = v
                            .get("user_name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let drive = v
                            .get("default_drive_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        self.reply_connected(user_id, refresh, access, expires_at, display, user_name, drive)
                    }
                }
            }
            _ => Err(format!("不支持的阿里云盘认证操作：{op}")),
        }
    }
}
fn ensure_connected(client: &Arc<AliyunClient>) -> Result<(), String> {
    client.ensure_token()?;
    Ok(())
}
