//! 百度网盘插件（开放平台 xpan API；OAuth 设备码 / 手动令牌登录）。
//!
//! 应用在百度网盘开放平台（pan.baidu.com/union）创建后，新应用只能访问自己的沙盒目录
//! `/apps/<应用名称>`。插件把宿主传入的网盘路径 `/...` 映射为 `/apps/<应用名称>/...`：
//! 宿主看到的工作目录 `/云上时光` 实际是 `/apps/<应用名称>/云上时光`，宿主无需任何改动。
//!
//! 平台凭据放在插件数据目录 `data\baidu\config.json`：
//! `{"app_key":"AppKey","secret_key":"SecretKey","app_name":"应用名称"}`。
//! 令牌（access_token / refresh_token / expires_at）由插件自持在 `data\baidu\<uid>.tok`（seal_token 加密）。

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fsc_plugin::{capability, Backend, Entry, EntryKind, QuotaResult, ReadError, Upload, UploadControl};
use md5::{Digest, Md5};
use serde_json::{json, Value};

mod oauth;

pub(crate) type Agent = ureq::Agent;

/// 每片上传分块 4 MiB（百度 superfile2 的标准分片大小）。
const BLOCK_SIZE: usize = 4 * 1024 * 1024;
/// 目录列表缓存有效期：批量操作（stat/list/递归读索引）期间避免重复请求。
const LIST_TTL: Duration = Duration::from_secs(4);
/// 下载直链缓存有效期（百度 dlink 本身 8 小时有效，保守取 30 分钟）。
const LINK_TTL: Duration = Duration::from_secs(1800);
/// 路径 → 条目解析缓存的有效期：同一文件的多次区间读取不必反复列父目录（写操作与 refresh 会清空）。
const ENTRY_TTL: Duration = Duration::from_secs(120);
const UA_API: &str = "pan.baidu.com";
const PAN_BASE: &str = "https://pan.baidu.com";

pub(crate) fn make_agent(redirects: u32) -> Agent {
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 百分号编码（UTF-8；空格编码为 %20，query 与 form-urlencoded 都适用）。
pub(crate) fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// 宿主网盘路径规范化：去空段与 `.`，`..` 回退上一级，保证不会逃出根目录。
fn normalize_host(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// 宿主路径（规范化后）→ 百度网盘真实路径：`/` → `/apps/<app_name>`，其余加同一前缀。
pub(crate) fn map_path(cfg: &oauth::AppConfig, host_path: &str) -> String {
    let host = normalize_host(host_path);
    let root = format!("/apps/{}", cfg.app_name);
    if host == "/" {
        root
    } else {
        format!("{root}{host}")
    }
}

fn parent_of(path: &str) -> (String, String) {
    let pos = path.rfind('/').unwrap_or(0);
    let parent = if pos == 0 {
        "/".to_string()
    } else {
        path[..pos].to_string()
    };
    (parent, path[pos + 1..].to_string())
}

fn basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

pub(crate) struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

/// 发 HTTP 请求并读完应答；4xx/5xx 不当传输错误，交给调用方按 JSON/errno 处理。
pub(crate) fn raw_http(
    agent: &Agent,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
) -> Result<Reply, String> {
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
    let mut body = Vec::new();
    resp.into_reader()
        .read_to_end(&mut body)
        .map_err(|e| format!("读取应答失败：{e}"))?;
    Ok(Reply { status, body })
}

fn form_encode(fields: &[(String, String)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_json(reply: &Reply) -> Result<Value, String> {
    serde_json::from_slice(&reply.body).map_err(|_| {
        let text = String::from_utf8_lossy(&reply.body);
        let snippet: String = text.chars().take(160).collect();
        format!("百度网盘接口返回异常（HTTP {}）：{snippet}", reply.status)
    })
}

/// 百度接口错误码：xpan 多为 `errno`，部分接口用 `error_code`；都没有视为成功（0）。
fn errno_of(v: &Value) -> i64 {
    if let Some(n) = v.get("errno").and_then(Value::as_i64) {
        return n;
    }
    if let Some(n) = v.get("error_code").and_then(Value::as_i64) {
        return n;
    }
    0
}

/// access_token 失效的错误码：-6（xpan）/ 110 / 111（旧 error_code）。
fn is_token_invalid(code: i64) -> bool {
    matches!(code, -6 | 110 | 111)
}

fn err_text(v: &Value, code: i64) -> String {
    let raw = ["errmsg", "show_msg", "error_msg", "msg"]
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_string();
    match code {
        -9 => "百度网盘找不到该路径或文件".to_string(),
        -8 => "百度网盘已存在同名条目".to_string(),
        -7 => "百度网盘文件或目录名错误或已存在同名条目".to_string(),
        31034 | 42214 | 42213 => "百度网盘接口调用过于频繁或超出限额，请稍后再试".to_string(),
        _ if raw.is_empty() => format!("百度网盘接口错误（errno={code}）"),
        _ => format!("百度网盘接口错误：{raw}（errno={code}）"),
    }
}

fn check(v: Value) -> Result<Value, String> {
    let code = errno_of(&v);
    if code == 0 {
        Ok(v)
    } else {
        Err(err_text(&v, code))
    }
}

/// filemanager（删除/移动/改名）批量结果：外层 errno 之外还要看 `info` 里每项的 errno。
fn check_manager(v: Value) -> Result<Value, String> {
    let v = check(v)?;
    if let Some(info) = v.get("info").and_then(Value::as_array) {
        for item in info {
            let code = errno_of(item);
            if code != 0 {
                return Err(err_text(item, code));
            }
        }
    }
    Ok(v)
}

fn is_dir_item(item: &Value) -> bool {
    item.get("isdir")
        .map(|v| v.as_u64() == Some(1) || v.as_bool() == Some(true))
        .unwrap_or(false)
}

fn item_name(item: &Value) -> String {
    if let Some(name) = item
        .get("server_filename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    item.get("path")
        .and_then(Value::as_str)
        .map(basename)
        .unwrap_or_default()
}

fn item_mtime(item: &Value) -> i64 {
    item.get("server_mtime")
        .and_then(Value::as_i64)
        .or_else(|| item.get("local_mtime").and_then(Value::as_i64))
        .unwrap_or(0)
}

fn item_size(item: &Value) -> u64 {
    item.get("size").and_then(Value::as_u64).unwrap_or(0)
}

fn item_fs_id(item: &Value) -> Option<u64> {
    item.get("fs_id").and_then(Value::as_u64)
}

fn default_token_path(uid: &str) -> Option<PathBuf> {
    let safe: String = uid
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let name = if safe.is_empty() { "default".to_string() } else { safe };
    oauth::channel_data_dir().ok().map(|dir| dir.join(format!("{name}.tok")))
}

/// 读令牌文件（加密格式；旧明文兼容读取并原地改写为加密格式，失败不影响本次读取）。
fn read_token_file(path: &Path) -> Option<oauth::Tokens> {
    let blob = std::fs::read(path).ok()?;
    let encrypted = fsc_core::open_token("baidu", &fsc_core::token_id(path), &blob).is_some();
    let plain = fsc_core::read_token_plain("baidu", path, &blob);
    let v: Value = serde_json::from_slice(&plain).ok()?;
    let tokens = oauth::Tokens::from_json(&v)?;
    if !encrypted {
        let sealed = fsc_core::seal_token("baidu", &fsc_core::token_id(path), &plain);
        let tmp = path.with_extension(format!("tok.{}.tmp", fsc_core::random_name()));
        if std::fs::write(&tmp, &sealed).is_ok() && std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    Some(tokens)
}

/// 从账号密码（已保存账号里的 password 字段）还原令牌：完整 JSON 或单个 access_token 均可。
fn tokens_from_password(password: &str) -> Result<oauth::Tokens, String> {
    let trimmed = password.trim();
    if trimmed.is_empty() {
        return Err("缺少百度网盘登录令牌，请重新授权".to_string());
    }
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if let Some(t) = oauth::Tokens::from_json(&v) {
            return Ok(t);
        }
    }
    Ok(oauth::Tokens {
        access_token: trimmed.to_string(),
        refresh_token: String::new(),
        expires_at: 0,
    })
}

/// 手动令牌表单/账号密码里的 access_token 可能是直接值，也可能是整段令牌 JSON。
fn parse_manual_tokens(raw_access: &str, refresh_field: &str) -> (String, String) {
    let raw = raw_access.trim();
    let refresh_in = refresh_field.trim();
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        if let Some(t) = oauth::Tokens::from_json(&v) {
            let refresh = if t.refresh_token.is_empty() {
                refresh_in.to_string()
            } else {
                t.refresh_token
            };
            return (t.access_token, refresh);
        }
    }
    (raw.to_string(), refresh_in.to_string())
}

#[derive(Default)]
struct Cache {
    /// 真实目录路径 → (抓取时间, 子项列表)
    lists: HashMap<String, (Instant, Vec<Value>)>,
    /// fs_id → (dlink, 抓取时间)
    links: HashMap<u64, (String, Instant)>,
    /// 真实文件路径 → (条目, 抓取时间)：`stat` 解析后 `read_range`/`read_all` 直接复用，不再重复列父目录。
    entries: HashMap<String, (Value, Instant)>,
}

struct BaiduClient {
    cfg: oauth::AppConfig,
    agent: Agent,
    tokens: Mutex<oauth::Tokens>,
    token_file: Mutex<Option<PathBuf>>,
    uid: Mutex<String>,
    login_name: Mutex<String>,
    cache: Mutex<Cache>,
}

impl BaiduClient {
    fn new(
        cfg: oauth::AppConfig,
        tokens: oauth::Tokens,
        token_file: Option<PathBuf>,
        uid: String,
    ) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            agent: make_agent(6),
            tokens: Mutex::new(tokens),
            token_file: Mutex::new(token_file),
            uid: Mutex::new(uid),
            login_name: Mutex::new(String::new()),
            cache: Mutex::new(Cache::default()),
        })
    }

    fn set_identity(&self, uid: &str, name: &str, token_file: Option<PathBuf>) {
        *self.uid.lock().unwrap() = uid.to_string();
        *self.login_name.lock().unwrap() = name.to_string();
        *self.token_file.lock().unwrap() = token_file;
    }

    fn invalidate_lists(&self) {
        // 列表与直链缓存一起清：覆盖写后若服务端复用 fs_id，旧 dlink 可能仍指向旧内容。
        let mut cache = self.cache.lock().unwrap();
        cache.lists.clear();
        cache.links.clear();
        cache.entries.clear();
    }

    /// 文件新增/覆盖/改名/删除后的窄失效：只清该路径所在目录的列表缓存与该路径的条目/直链缓存，
    /// 其它目录的列表与其它文件的直链缓存保留（缩略图/视频播放不再因为无关写入而重新取直链）。
    fn invalidate_path(&self, real: &str) {
        let real = normalize_host(real);
        let (parent, _) = parent_of(&real);
        let mut cache = self.cache.lock().unwrap();
        if let Some((item, _)) = cache.entries.remove(&real) {
            if let Some(id) = item_fs_id(&item) {
                cache.links.remove(&id);
            }
        }
        let prefix = format!("{real}/");
        cache.entries.retain(|k, _| !k.starts_with(&prefix));
        cache.lists.remove(&parent);
        cache.lists.remove(&real);
    }

    /// 只让某个真实目录的列表缓存失效（连同该目录直属条目的解析缓存），保留直链与其他目录缓存。
    fn invalidate_dir_real(&self, real: &str) {
        let dir = normalize_host(real);
        let prefix = if dir == "/" {
            "/".to_string()
        } else {
            format!("{dir}/")
        };
        let mut cache = self.cache.lock().unwrap();
        cache.lists.remove(&dir);
        cache.entries.retain(|key, _| {
            !(key.starts_with(&prefix) && !key[prefix.len()..].contains('/'))
        });
    }

    /// 令牌文件：`data\baidu\<uid>.tok`，用内置根密钥加密（AAD 绑定渠道 + 文件名）。
    fn persist_tokens(&self) {
        let Some(path) = self.token_file.lock().unwrap().clone() else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let uid = self.uid.lock().unwrap().clone();
        let tokens = self.tokens.lock().unwrap().clone();
        let mut payload = tokens.to_json();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("uid".to_string(), Value::String(uid));
        }
        let plain = serde_json::to_vec(&payload).unwrap_or_default();
        let blob = fsc_core::seal_token("baidu", &fsc_core::token_id(&path), &plain);
        let tmp = path.with_extension(format!("tok.{}.tmp", fsc_core::random_name()));
        if std::fs::write(&tmp, &blob).is_ok() {
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    /// 取可用 access_token：临过期自动用 refresh_token 续期。
    fn token(&self) -> Result<String, String> {
        let needs_refresh = {
            let t = self.tokens.lock().unwrap();
            !t.refresh_token.is_empty() && t.expires_at > 0 && now_secs() + 600 >= t.expires_at
        };
        if needs_refresh {
            let rt = self.tokens.lock().unwrap().refresh_token.clone();
            let fresh = oauth::refresh_tokens(&self.agent, &self.cfg, &rt)?;
            *self.tokens.lock().unwrap() = fresh;
            self.persist_tokens();
        }
        let token = self.tokens.lock().unwrap().access_token.clone();
        if token.is_empty() {
            return Err("缺少百度网盘访问令牌，请重新授权".to_string());
        }
        Ok(token)
    }

    /// 强制用 refresh_token 换新令牌（服务端报 access_token 失效时调用）。
    fn force_refresh(&self) -> Result<(), String> {
        let rt = self.tokens.lock().unwrap().refresh_token.clone();
        if rt.is_empty() {
            return Err("百度网盘登录已失效且没有刷新令牌，请重新授权".to_string());
        }
        let fresh = oauth::refresh_tokens(&self.agent, &self.cfg, &rt)?;
        *self.tokens.lock().unwrap() = fresh;
        self.persist_tokens();
        Ok(())
    }

    /// 调百度 pan 接口：query 里自动附带 access_token；遇到令牌失效（-6/110/111）自动刷新重试一次。
    fn api_at(
        &self,
        base: &str,
        method: &str,
        path: &str,
        query: &[(&str, String)],
        form: Option<&[(String, String)]>,
    ) -> Result<Value, String> {
        let body = form.map(form_encode);
        let mut headers = vec![
            ("User-Agent".to_string(), UA_API.to_string()),
            ("Accept".to_string(), "application/json, text/plain, */*".to_string()),
        ];
        if body.is_some() {
            headers.push((
                "Content-Type".to_string(),
                "application/x-www-form-urlencoded".to_string(),
            ));
        }
        for attempt in 0..2 {
            let token = self.token()?;
            let mut query_string = format!("access_token={}", enc(&token));
            for (k, v) in query {
                query_string.push('&');
                query_string.push_str(&enc(k));
                query_string.push('=');
                query_string.push_str(&enc(v));
            }
            let url = format!("{base}{path}?{query_string}");
            let reply = raw_http(
                &self.agent,
                method,
                &url,
                &headers,
                body.as_deref().map(str::as_bytes),
            )?;
            let v = parse_json(&reply)?;
            let code = errno_of(&v);
            if is_token_invalid(code) {
                if attempt == 0 {
                    self.force_refresh()?;
                    continue;
                }
                return Err("百度网盘登录已失效，请重新授权".to_string());
            }
            return Ok(v);
        }
        unreachable!("重试循环最多两轮")
    }

    fn api(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, String)],
        form: Option<&[(String, String)]>,
    ) -> Result<Value, String> {
        self.api_at(PAN_BASE, method, path, query, form)
    }

    fn real_path(&self, host_path: &str) -> String {
        map_path(&self.cfg, host_path)
    }

    /// 当前账号信息：返回 (uk, 显示名)。
    fn uinfo(&self) -> Result<(String, String), String> {
        let v = self.api("GET", "/rest/2.0/xpan/nas", &[("method", "uinfo".to_string())], None)?;
        let v = check(v)?;
        let uk = match v.get("uk") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        let name = ["netdisk_name", "baidu_name"]
            .iter()
            .find_map(|k| v.get(*k).and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_string();
        Ok((uk, name))
    }

    /// 列真实目录（一次最多 1000 条，自动翻页）；`use_cache` 为真时命中 4 秒内的缓存。
    fn list_dir(&self, dir: &str, use_cache: bool) -> Result<Vec<Value>, String> {
        if use_cache {
            let cache = self.cache.lock().unwrap();
            if let Some((at, items)) = cache.lists.get(dir) {
                if at.elapsed() < LIST_TTL {
                    return Ok(items.clone());
                }
            }
        }
        let mut out: Vec<Value> = Vec::new();
        let mut start = 0u64;
        loop {
            let v = self.api(
                "GET",
                "/rest/2.0/xpan/file",
                &[
                    ("method", "list".to_string()),
                    ("dir", dir.to_string()),
                    ("order", "name".to_string()),
                    ("desc", "0".to_string()),
                    ("start", start.to_string()),
                    ("limit", "1000".to_string()),
                    ("web", "0".to_string()),
                ],
                None,
            )?;
            let v = check(v)?;
            let items = v.get("list").and_then(Value::as_array).cloned().unwrap_or_default();
            let got = items.len() as u64;
            out.extend(items);
            if got < 1000 || start > 200_000 {
                break;
            }
            start += got;
        }
        {
            let now = Instant::now();
            let mut cache = self.cache.lock().unwrap();
            cache.lists.insert(dir.to_string(), (now, out.clone()));
            // 顺带回填「路径 → 条目」解析缓存：随后 stat/open_read/read_range 解析该目录下的文件无需再列父目录。
            cache.entries.retain(|_, (_, at)| at.elapsed() < ENTRY_TTL);
            let dir = dir.trim_end_matches('/');
            for item in &out {
                let name = item_name(item);
                if name.is_empty() {
                    continue;
                }
                let path = if dir.is_empty() {
                    format!("/{name}")
                } else {
                    format!("{dir}/{name}")
                };
                cache.entries.insert(path, (item.clone(), now));
            }
        }
        Ok(out)
    }

    /// 按真实路径找条目（父目录列表里按名字匹配）。新写入的条目可能延迟可见，未命中时短暂重试。
    fn resolve_entry(&self, real: &str) -> Result<Value, String> {
        if let Some((item, at)) = self.cache.lock().unwrap().entries.get(real).cloned() {
            if at.elapsed() < ENTRY_TTL {
                return Ok(item);
            }
        }
        let (parent, name) = parent_of(real);
        if name.is_empty() {
            return Err(format!("百度网盘找不到该路径：{real}"));
        }
        for attempt in 0..4u32 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(350));
            }
            let items = self.list_dir(&parent, attempt == 0)?;
            if let Some(item) = items.iter().find(|it| item_name(it) == name) {
                self.cache
                    .lock()
                    .unwrap()
                    .entries
                    .insert(real.to_string(), (item.clone(), Instant::now()));
                return Ok(item.clone());
            }
        }
        Err(format!("百度网盘找不到该路径：{real}"))
    }

    /// 取文件下载直链（`filemetas`，拿不到时退回 `file?method=meta`）。
    fn download_link(&self, fs_id: u64, refresh: bool) -> Result<String, String> {
        if !refresh {
            let cache = self.cache.lock().unwrap();
            if let Some((link, at)) = cache.links.get(&fs_id) {
                if at.elapsed() < LINK_TTL {
                    return Ok(link.clone());
                }
            }
        }
        let fsids = format!("[{fs_id}]");
        let mut dlink = String::new();
        let first = self.api(
            "GET",
            "/rest/2.0/xpan/multimedia",
            &[
                ("method", "filemetas".to_string()),
                ("fsids", fsids.clone()),
                ("dlink", "1".to_string()),
            ],
            None,
        )?;
        if let Ok(v) = check(first) {
            dlink = pick_dlink(&v, "list");
        }
        if dlink.is_empty() {
            let second = self.api(
                "GET",
                "/rest/2.0/xpan/file",
                &[
                    ("method", "meta".to_string()),
                    ("fsids", fsids),
                    ("dlink", "1".to_string()),
                ],
                None,
            )?;
            let v = check(second)?;
            dlink = pick_dlink(&v, "info");
        }
        if dlink.is_empty() {
            return Err("百度网盘未返回下载地址".to_string());
        }
        self.cache
            .lock()
            .unwrap()
            .links
            .insert(fs_id, (dlink.clone(), Instant::now()));
        Ok(dlink)
    }

    /// 批量预热直链：把多个文件路径解析成 fs_id 后一次 filemetas 取回 dlink（已有有效缓存的跳过）。
    fn prefetch_links(&self, real_paths: &[String]) {
        let mut need: Vec<u64> = Vec::new();
        for raw in real_paths {
            let real = normalize_host(raw);
            let item = {
                let cache = self.cache.lock().unwrap();
                cache.entries.get(&real).map(|(item, _)| item.clone())
            };
            let item = match item {
                Some(item) => item,
                None => match self.resolve_entry(&real) {
                    Ok(item) => item,
                    Err(_) => continue,
                },
            };
            let Some(fs_id) = item_fs_id(&item) else { continue };
            let cached = {
                let cache = self.cache.lock().unwrap();
                cache
                    .links
                    .get(&fs_id)
                    .map(|(_, at)| at.elapsed() < LINK_TTL)
                    .unwrap_or(false)
            };
            if !cached && !need.contains(&fs_id) {
                need.push(fs_id);
            }
        }
        for chunk in need.chunks(100) {
            let fsids = serde_json::to_string(chunk).unwrap_or_default();
            let Ok(v) = self.api(
                "GET",
                "/rest/2.0/xpan/multimedia",
                &[
                    ("method", "filemetas".to_string()),
                    ("fsids", fsids),
                    ("dlink", "1".to_string()),
                ],
                None,
            ) else {
                continue;
            };
            let Ok(v) = check(v) else { continue };
            let Some(list) = v.get("list").and_then(Value::as_array) else { continue };
            let now = Instant::now();
            let mut cache = self.cache.lock().unwrap();
            for item in list {
                let Some(id) = item.get("fs_id").and_then(Value::as_u64) else { continue };
                let Some(link) = item.get("dlink").and_then(Value::as_str) else { continue };
                if !link.is_empty() {
                    cache.links.insert(id, (link.to_string(), now));
                }
            }
        }
    }

    /// 上传一个分片到 superfile2；成功时服务端回显分片 md5，与本地不一致按失败处理。
    fn upload_part(
        &self,
        real_path: &str,
        uploadid: &str,
        seq: usize,
        data: &[u8],
        filename: &str,
    ) -> Result<(), String> {
        let token = self.token()?;
        let url = format!(
            "https://d.pcs.baidu.com/rest/2.0/pcs/superfile2?method=upload&access_token={}&type=tmpfile&path={}&uploadid={}&partseq={seq}",
            enc(&token),
            enc(real_path),
            enc(uploadid)
        );
        let boundary = format!("----fscbaidu{}", rand_hex(12));
        let safe_name: String = filename
            .chars()
            .map(|c| if c == '"' || c == '\r' || c == '\n' { '_' } else { c })
            .collect();
        let mut body = Vec::with_capacity(data.len() + 256);
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(data);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let headers = vec![
            (
                "Content-Type".to_string(),
                format!("multipart/form-data; boundary={boundary}"),
            ),
            ("User-Agent".to_string(), UA_API.to_string()),
        ];
        let reply = raw_http(&self.agent, "POST", &url, &headers, Some(&body))?;
        let v: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
        if let Some(md5) = v.get("md5").and_then(Value::as_str) {
            if !md5.is_empty() {
                let expected = hex(&Md5::digest(data));
                if md5 != expected {
                    return Err(format!("分片 {seq} 校验不一致（服务端 {md5}，本地 {expected}）"));
                }
                return Ok(());
            }
        }
        let text = String::from_utf8_lossy(&reply.body);
        let snippet: String = text.chars().take(160).collect();
        let code = v.get("error_code").and_then(Value::as_i64).unwrap_or(0);
        Err(format!(
            "上传分片 {seq} 失败（HTTP {}, error_code={code}）：{snippet}",
            reply.status
        ))
    }
}

fn pick_dlink(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|it| it.get("dlink"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn with_access_token(dlink: &str, token: &str) -> String {
    if dlink.contains("access_token=") {
        dlink.to_string()
    } else if dlink.contains('?') {
        format!("{dlink}&access_token={}", enc(token))
    } else {
        format!("{dlink}?access_token={}", enc(token))
    }
}

/// 计算上传文件的分片 MD5 列表（每片 4 MiB，末片为余量）。
fn block_md5s(path: &Path) -> Result<Vec<String>, String> {
    let mut file = File::open(path).map_err(|e| format!("打开上传临时文件失败：{e}"))?;
    let mut out = Vec::new();
    let mut buf = vec![0u8; BLOCK_SIZE];
    loop {
        let mut n = 0usize;
        while n < buf.len() {
            let read = file
                .read(&mut buf[n..])
                .map_err(|e| format!("读取上传临时文件失败：{e}"))?;
            if read == 0 {
                break;
            }
            n += read;
        }
        if n == 0 {
            break;
        }
        out.push(hex(&Md5::digest(&buf[..n])));
        if n < buf.len() {
            break;
        }
    }
    Ok(out)
}

struct BaiduUpload {
    client: Arc<BaiduClient>,
    real_path: String,
    temp: PathBuf,
    file: Option<File>,
    written: u64,
}

impl Drop for BaiduUpload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.temp);
    }
}

impl Write for BaiduUpload {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let Some(file) = self.file.as_mut() else {
            return Err(std::io::Error::other("上传目标已提交"));
        };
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

impl BaiduUpload {
    fn report(control: &mut Option<&mut UploadControl>, done: u64, total: u64) {
        if let Some(c) = control.as_deref_mut() {
            (c.progress)(done, total);
        }
    }

    fn is_cancelled(control: &Option<&mut UploadControl>) -> bool {
        control
            .as_ref()
            .map(|c| c.cancel.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    /// 先写临时文件，提交时算分片 MD5 → precreate（可能秒传）→ superfile2 逐片上传 → create 合并。
    fn submit(mut self: Box<Self>, mut control: Option<&mut UploadControl>) -> Result<(), String> {
        if let Some(file) = self.file.as_mut() {
            file.flush().map_err(|e| format!("写入上传临时文件失败：{e}"))?;
        }
        self.file = None;
        let size = self.written;
        let display_name = basename(&self.real_path);
        if size == 0 {
            return Err("百度网盘不支持上传空文件".to_string());
        }
        Self::report(&mut control, 0, size);
        let block_md5s = block_md5s(&self.temp)?;
        let block_list_json = serde_json::to_string(&block_md5s).map_err(|e| e.to_string())?;
        let mut last_error = String::new();
        // 最多两轮：uploadid 过期/分片不可恢复失败时重新 precreate 全量重传。
        for round in 0..2 {
            if Self::is_cancelled(&control) {
                return Err("已取消".to_string());
            }
            let pre_form = vec![
                ("path".to_string(), self.real_path.clone()),
                ("size".to_string(), size.to_string()),
                ("isdir".to_string(), "0".to_string()),
                ("autoinit".to_string(), "1".to_string()),
                ("rtype".to_string(), "3".to_string()),
                ("block_list".to_string(), block_list_json.clone()),
            ];
            let pre = self.client.api(
                "POST",
                "/rest/2.0/xpan/file",
                &[("method", "precreate".to_string())],
                Some(&pre_form),
            )?;
            let pre = check(pre)?;
            let return_type = pre.get("return_type").and_then(Value::as_i64).unwrap_or(1);
            if return_type == 2 {
                // 秒传：服务端已有相同内容
                self.client.invalidate_path(&self.real_path);
                Self::report(&mut control, size, size);
                return Ok(());
            }
            let uploadid = pre
                .get("uploadid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if uploadid.is_empty() {
                return Err("百度网盘预上传未返回 uploadid".to_string());
            }
            let mut need: Vec<usize> = pre
                .get("block_list")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_u64().map(|n| n as usize))
                        .collect()
                })
                .unwrap_or_default();
            if need.is_empty() && !block_md5s.is_empty() {
                need = (0..block_md5s.len()).collect();
            }
            let mut reader = File::open(&self.temp).map_err(|e| format!("打开上传临时文件失败：{e}"))?;
            let mut done: u64 = 0;
            let mut round_err: Option<String> = None;
            for &seq in &need {
                if Self::is_cancelled(&control) {
                    return Err("已取消".to_string());
                }
                let offset = seq as u64 * BLOCK_SIZE as u64;
                if offset >= size {
                    continue;
                }
                let len = (size - offset).min(BLOCK_SIZE as u64) as usize;
                let mut part = vec![0u8; len];
                reader
                    .seek(SeekFrom::Start(offset))
                    .map_err(|e| format!("读取上传临时文件失败：{e}"))?;
                reader
                    .read_exact(&mut part)
                    .map_err(|e| format!("读取上传临时文件失败：{e}"))?;
                let mut attempt_err = String::new();
                let mut ok = false;
                for attempt in 0..3u64 {
                    if Self::is_cancelled(&control) {
                        return Err("已取消".to_string());
                    }
                    match self.client.upload_part(&self.real_path, &uploadid, seq, &part, &display_name) {
                        Ok(()) => {
                            ok = true;
                            break;
                        }
                        Err(e) => {
                            attempt_err = e;
                            if attempt < 2 {
                                std::thread::sleep(Duration::from_millis(600 * (attempt + 1)));
                            }
                        }
                    }
                }
                if !ok {
                    round_err = Some(attempt_err);
                    break;
                }
                done += len as u64;
                Self::report(&mut control, done, size);
            }
            if let Some(e) = round_err {
                last_error = e;
                if round == 0 {
                    continue;
                }
                return Err(last_error);
            }
            if Self::is_cancelled(&control) {
                return Err("已取消".to_string());
            }
            let create_form = vec![
                ("path".to_string(), self.real_path.clone()),
                ("size".to_string(), size.to_string()),
                ("isdir".to_string(), "0".to_string()),
                ("uploadid".to_string(), uploadid),
                ("block_list".to_string(), block_list_json.clone()),
                ("rtype".to_string(), "3".to_string()),
            ];
            let created = match self.client.api(
                "POST",
                "/rest/2.0/xpan/file",
                &[("method", "create".to_string())],
                Some(&create_form),
            ) {
                Ok(v) => check(v),
                Err(e) => Err(e),
            };
            match created {
                Ok(_) => {
                    // 覆盖/新建后必须清该路径与所在目录的缓存，否则 4 秒内 stat/read 仍会命中旧 fs_id（读到旧内容）；
                    // 只做窄失效，保留其它文件的直链缓存。
                    self.client.invalidate_path(&self.real_path);
                    Self::report(&mut control, size, size);
                    return Ok(());
                }
                Err(e) => {
                    last_error = e;
                    if round == 0 {
                        continue;
                    }
                    return Err(last_error);
                }
            }
        }
        Err(if last_error.is_empty() {
            "百度网盘上传失败".to_string()
        } else {
            last_error
        })
    }
}

impl Upload for BaiduUpload {
    fn finish(self: Box<Self>) -> Result<(), String> {
        self.submit(None)
    }

    fn finish_resumable(self: Box<Self>, mut control: UploadControl) -> Result<(), String> {
        self.submit(Some(&mut control))
    }
}

struct DeviceFlow {
    device_code: String,
    interval_secs: u64,
    next_poll: Instant,
    expires_at_secs: i64,
    message: String,
}

/// 百度网盘插件后端。未连接时 `client` 为空；设备码登录态保存在 `device`。
pub struct BaiduBackend {
    client: Option<Arc<BaiduClient>>,
    device: Mutex<Option<DeviceFlow>>,
    auth_agent: Agent,
}

impl Default for BaiduBackend {
    fn default() -> Self {
        Self {
            client: None,
            device: Mutex::new(None),
            auth_agent: make_agent(5),
        }
    }
}

fn pending_reply(message: &str, image: Option<String>) -> Result<Value, String> {
    let reply = fsc_plugin::AuthReply {
        status: "pending".to_string(),
        message: Some(message.to_string()),
        image,
        ..Default::default()
    };
    serde_json::to_value(reply).map_err(|e| e.to_string())
}

fn status_reply(status: &str, message: &str) -> Result<Value, String> {
    let reply = fsc_plugin::AuthReply {
        status: status.to_string(),
        message: Some(message.to_string()),
        ..Default::default()
    };
    serde_json::to_value(reply).map_err(|e| e.to_string())
}

fn connected_reply(uid: String, password: String, name: Option<String>) -> Result<Value, String> {
    let reply = fsc_plugin::AuthReply {
        status: "connected".to_string(),
        message: None,
        image: None,
        account: Some(fsc_plugin::AccountSpec {
            url: format!("baidu://{uid}"),
            username: uid,
            password,
            extra: String::new(),
        }),
        login_name: name,
        webview: None,
    };
    serde_json::to_value(reply).map_err(|e| e.to_string())
}

impl BaiduBackend {
    fn client(&self) -> Result<Arc<BaiduClient>, String> {
        self.client
            .clone()
            .ok_or_else(|| "尚未连接百度网盘".to_string())
    }
}

impl Backend for BaiduBackend {
    fn name(&self) -> &str {
        "百度"
    }

    fn refresh(&self) {
        if let Some(client) = &self.client {
            client.invalidate_lists();
        }
    }

    fn invalidate_dir(&self, path: &str) {
        if let Some(client) = &self.client {
            let host = normalize_host(path);
            client.invalidate_dir_real(&client.real_path(&host));
        }
    }

    fn prefetch_links(&self, paths: &[String]) {
        if let Some(client) = &self.client {
            let reals: Vec<String> = paths.iter().map(|p| client.real_path(&normalize_host(p))).collect();
            client.prefetch_links(&reals);
        }
    }

    fn channel_id(&self) -> String {
        "baidu".to_string()
    }

    fn auth_methods(&self) -> Vec<fsc_plugin::AuthMethod> {
        use fsc_plugin::{AuthField, AuthLink, AuthMethod};
        // 组合面板：进入页签直接显示应用配置表单（已保存值由 form_values 预填），
        // 底部「取消 / 扫码授权 / 保存」；点扫码授权后切到二维码视图（底部「返回」）。
        vec![AuthMethod::FormQr {
            title: Some("百度网盘授权".to_string()),
            fields: vec![
                AuthField {
                    key: "app_name".to_string(),
                    label: "应用名称".to_string(),
                    placeholder: Some("应用详情里的应用名称".to_string()),
                    secret: false,
                    required: true,
                },
                AuthField {
                    key: "app_key".to_string(),
                    label: "AppKey".to_string(),
                    placeholder: Some("控制台「密钥信息」里的 AppKey".to_string()),
                    secret: false,
                    required: true,
                },
                AuthField {
                    key: "secret_key".to_string(),
                    label: "SecretKey".to_string(),
                    placeholder: Some("控制台「密钥信息」里的 SecretKey".to_string()),
                    secret: true,
                    required: true,
                },
            ],
            qr_action: Some("扫码授权".to_string()),
            save_action: Some("保存".to_string()),
            hint: Some("百度网盘开放平台：".to_string()),
            link: Some(AuthLink {
                text: "https://pan.baidu.com/union".to_string(),
                url: "https://pan.baidu.com/union".to_string(),
            }),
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
        self.connect_with_extra(url, username, password, "")
    }

    fn connect_with_extra(
        &mut self,
        url: &str,
        username: &str,
        password: &str,
        extra: &str,
    ) -> Result<(), String> {
        let cfg = oauth::load_config()?;
        // 沙盒目录校验标记：应用名校验通过后落一个标记文件，后续连接/启动静默重连不再重复 list 校验。
        let verify_marker = {
            let mut h: u64 = 5381;
            for b in cfg.app_name.bytes() {
                h = h.wrapping_mul(33) ^ b as u64;
            }
            oauth::channel_data_dir()
                .ok()
                .map(|dir| dir.join(format!("verified-{h:016x}.ok")))
        };
        let from_url = url.strip_prefix("baidu://").map(str::trim).unwrap_or("");
        let uid0 = if !from_url.is_empty() {
            from_url.to_string()
        } else {
            username.trim().to_string()
        };
        let extra_path = if extra.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(extra.trim()))
        };
        let lookup_file = extra_path.clone().or_else(|| default_token_path(&uid0));
        // 令牌文件里是轮换后的最新令牌，优先使用；没有时退回账号密码里保存的令牌。
        let tokens = match lookup_file.as_deref().and_then(read_token_file) {
            Some(t) => t,
            None => tokens_from_password(password)?,
        };
        let client = BaiduClient::new(cfg, tokens, lookup_file, uid0.clone());
        let (uk, name) = client.uinfo()?;
        // 校验应用沙盒目录 /apps/<app_name> 可用：应用名称填错时在这里给出明确提示。
        // 已校验过（标记文件存在）时跳过这次 list，省一次请求；工作目录检查本身仍会触及沙盒目录。
        let sandbox = client.real_path("/");
        let already_verified = verify_marker.as_ref().map(|p| p.is_file()).unwrap_or(false);
        if !already_verified {
        match client.list_dir(&sandbox, false) {
            Ok(_) => {}
            Err(e) if e.contains("找不到") => {
                // 新应用沙盒目录可能尚未创建：尝试创建一次
                let form = vec![
                    ("path".to_string(), sandbox.clone()),
                    ("isdir".to_string(), "1".to_string()),
                    ("rtype".to_string(), "1".to_string()),
                ];
                let created = client.api(
                    "POST",
                    "/rest/2.0/xpan/file",
                    &[("method", "create".to_string())],
                    Some(&form),
                );
                let ok = matches!(&created, Ok(v) if matches!(errno_of(v), 0 | -8));
                if !ok {
                    return Err(format!(
                        "百度网盘应用沙盒目录 {sandbox} 不存在：请确认「应用名称」与开放平台控制台里的应用名一致（{e}）"
                    ));
                }
            }
            Err(e) => return Err(e),
        }
        if let Some(path) = &verify_marker {
            let _ = std::fs::write(path, b"ok");
        }
        }
        let uid = if !uk.is_empty() {
            uk
        } else if !uid0.is_empty() {
            uid0
        } else {
            "default".to_string()
        };
        let final_file = extra_path.or_else(|| default_token_path(&uid));
        client.set_identity(&uid, &name, final_file);
        client.persist_tokens();
        self.client = Some(client);
        Ok(())
    }

    fn stat(&self, path: &str) -> Result<Entry, String> {
        let client = self.client()?;
        let host = normalize_host(path);
        if host == "/" {
            return Ok(Entry {
                name: "/".to_string(),
                kind: EntryKind::Dir,
                size: 0,
                mtime: 0,
            });
        }
        let real = client.real_path(&host);
        let item = client.resolve_entry(&real)?;
        let is_dir = is_dir_item(&item);
        Ok(Entry {
            name: basename(&host),
            kind: if is_dir { EntryKind::Dir } else { EntryKind::File },
            size: if is_dir { 0 } else { item_size(&item) },
            mtime: item_mtime(&item),
        })
    }

    fn list(&self, path: &str) -> Result<Vec<Entry>, String> {
        let client = self.client()?;
        let host = normalize_host(path);
        let real = client.real_path(&host);
        let items = client.list_dir(&real, true)?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let name = item_name(&item);
            if name.is_empty() {
                continue;
            }
            let is_dir = is_dir_item(&item);
            out.push(Entry {
                name,
                kind: if is_dir { EntryKind::Dir } else { EntryKind::File },
                size: if is_dir { 0 } else { item_size(&item) },
                mtime: item_mtime(&item),
            });
        }
        Ok(out)
    }

    fn read_range(&self, path: &str, offset: u64, length: u32) -> Result<Vec<u8>, ReadError> {
        let client = self.client().map_err(ReadError::Other)?;
        if length == 0 {
            return Ok(Vec::new());
        }
        let host = normalize_host(path);
        let real = client.real_path(&host);
        let item = client.resolve_entry(&real).map_err(ReadError::Other)?;
        let fs_id = item_fs_id(&item)
            .ok_or_else(|| ReadError::Other("百度网盘条目缺少 fs_id".to_string()))?;
        let mut last_err: Option<String> = None;
        for attempt in 0..2 {
            let dlink = match client.download_link(fs_id, attempt > 0) {
                Ok(link) => link,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
            let token = client.token().map_err(ReadError::Other)?;
            let url = with_access_token(&dlink, &token);
            let range = format!("bytes={}-{}", offset, offset + length as u64 - 1);
            let call = client
                .agent
                .request("GET", &url)
                .set("User-Agent", UA_API)
                .set("Accept-Encoding", "identity")
                .set("Range", &range)
                .call();
            let resp = match call {
                Ok(resp) => resp,
                Err(ureq::Error::Status(code, resp)) => {
                    if matches!(code, 403 | 404 | 410) {
                        let mut sink = Vec::new();
                        let _ = resp.into_reader().read_to_end(&mut sink);
                        last_err = Some(format!("百度网盘下载失败：HTTP {code}"));
                        continue;
                    }
                    if code == 416 {
                        let mut sink = Vec::new();
                        let _ = resp.into_reader().read_to_end(&mut sink);
                        return Ok(Vec::new());
                    }
                    let mut body = Vec::new();
                    let _ = resp.into_reader().take(160).read_to_end(&mut body);
                    return Err(ReadError::Other(format!(
                        "百度网盘下载失败：HTTP {code} {}",
                        String::from_utf8_lossy(&body)
                    )));
                }
                Err(ureq::Error::Transport(e)) => return Err(ReadError::Network(e.to_string())),
            };
            let status = resp.status();
            match status {
                206 | 200 => {
                    if offset > 0 && status == 200 {
                        // 服务端忽略 Range：偏移读取退化为整文件下载
                        let mut sink = Vec::new();
                        let _ = resp.into_reader().take(1024).read_to_end(&mut sink);
                        return Err(ReadError::NoRange);
                    }
                    let mut buf = Vec::with_capacity(length as usize);
                    resp.into_reader()
                        .take(length as u64)
                        .read_to_end(&mut buf)
                        .map_err(|e| ReadError::Network(e.to_string()))?;
                    buf.truncate(length as usize);
                    return Ok(buf);
                }
                416 => {
                    let mut sink = Vec::new();
                    let _ = resp.into_reader().read_to_end(&mut sink);
                    return Ok(Vec::new());
                }
                403 | 404 | 410 => {
                    let mut sink = Vec::new();
                    let _ = resp.into_reader().read_to_end(&mut sink);
                    last_err = Some(format!("百度网盘下载失败：HTTP {status}"));
                    continue;
                }
                code => {
                    let mut body = Vec::new();
                    let _ = resp.into_reader().take(160).read_to_end(&mut body);
                    return Err(ReadError::Other(format!(
                        "百度网盘下载失败：HTTP {code} {}",
                        String::from_utf8_lossy(&body)
                    )));
                }
            }
        }
        Err(ReadError::Other(
            last_err.unwrap_or_else(|| "百度网盘下载失败".to_string()),
        ))
    }

    fn read_all(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), ReadError> {
        let client = self.client().map_err(ReadError::Other)?;
        let host = normalize_host(path);
        let real = client.real_path(&host);
        let item = client.resolve_entry(&real).map_err(ReadError::Other)?;
        let fs_id = item_fs_id(&item)
            .ok_or_else(|| ReadError::Other("百度网盘条目缺少 fs_id".to_string()))?;
        let mut last_err = String::new();
        for attempt in 0..2 {
            let dlink = client
                .download_link(fs_id, attempt > 0)
                .map_err(ReadError::Other)?;
            let token = client.token().map_err(ReadError::Other)?;
            let url = with_access_token(&dlink, &token);
            let call = client
                .agent
                .request("GET", &url)
                .set("User-Agent", UA_API)
                .set("Accept-Encoding", "identity")
                .call();
            let resp = match call {
                Ok(resp) => resp,
                Err(ureq::Error::Status(code, _)) if matches!(code, 403 | 404 | 410) => {
                    last_err = format!("百度网盘下载失败：HTTP {code}");
                    continue;
                }
                Err(ureq::Error::Status(code, _)) => {
                    return Err(ReadError::Other(format!("百度网盘下载失败：HTTP {code}")));
                }
                Err(ureq::Error::Transport(e)) => return Err(ReadError::Network(e.to_string())),
            };
            if !(200..300).contains(&resp.status()) {
                return Err(ReadError::Other(format!(
                    "百度网盘下载失败：HTTP {}",
                    resp.status()
                )));
            }
            let mut reader = resp.into_reader();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|e| ReadError::Network(e.to_string()))?;
                if n == 0 {
                    break;
                }
                sink(&buf[..n]).map_err(ReadError::Other)?;
            }
            return Ok(());
        }
        Err(ReadError::Other(if last_err.is_empty() {
            "百度网盘下载失败".to_string()
        } else {
            last_err
        }))
    }

    fn create(&self, path: &str, _size: u64) -> Result<Box<dyn Upload>, String> {
        let client = self.client()?;
        let host = normalize_host(path);
        let real = client.real_path(&host);
        if basename(&host).is_empty() {
            return Err("文件名不能为空".to_string());
        }
        let temp = std::env::temp_dir().join(format!(
            "fsc-baidu-up-{}-{}.part",
            std::process::id(),
            rand_hex(8)
        ));
        let file = File::create(&temp).map_err(|e| format!("创建上传临时文件失败：{e}"))?;
        Ok(Box::new(BaiduUpload {
            client,
            real_path: real,
            temp,
            file: Some(file),
            written: 0,
        }))
    }

    fn mkdir(&self, path: &str) -> Result<(), String> {
        let client = self.client()?;
        let host = normalize_host(path);
        if host == "/" {
            return Ok(());
        }
        let real = client.real_path(&host);
        let form = vec![
            ("path".to_string(), real.clone()),
            ("isdir".to_string(), "1".to_string()),
            ("rtype".to_string(), "1".to_string()),
        ];
        let v = client.api(
            "POST",
            "/rest/2.0/xpan/file",
            &[("method", "create".to_string())],
            Some(&form),
        )?;
        let code = errno_of(&v);
        if code == -8 || code == 0 {
            let (parent, _) = parent_of(&real);
            client.invalidate_dir_real(&parent);
            return Ok(());
        }
        Err(err_text(&v, code))
    }

    fn remove(&self, path: &str) -> Result<(), String> {
        let client = self.client()?;
        let host = normalize_host(path);
        if host == "/" {
            return Err("不能删除根目录".to_string());
        }
        let real = client.real_path(&host);
        let form = vec![
            ("async".to_string(), "0".to_string()),
            ("filelist".to_string(), serde_json::to_string(&json!([real])).unwrap_or_default()),
        ];
        let v = client.api(
            "POST",
            "/rest/2.0/xpan/file",
            &[
                ("method", "filemanager".to_string()),
                ("opera", "delete".to_string()),
            ],
            Some(&form),
        )?;
        check_manager(v)?;
        client.invalidate_path(&real);
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let client = self.client()?;
        let host_from = normalize_host(from);
        let host_to = normalize_host(to);
        if host_from == host_to {
            return Ok(());
        }
        let real_from = client.real_path(&host_from);
        let real_to = client.real_path(&host_to);
        let (parent_from, _) = parent_of(&real_from);
        let (parent_to, name_to) = parent_of(&real_to);
        if name_to.is_empty() {
            return Err("目标名称不能为空".to_string());
        }
        if parent_from == parent_to {
            // 同目录改名：filelist 必须是对象数组 `[{"path": <原路径>, "newname": <新名>}]`
            // （传字符串数组 + 顶层 newname 会被服务端判参数错误 errno=2）。
            // 目标已存在（覆盖索引时）先删旧目标再改名。
            let form = vec![
                ("async".to_string(), "0".to_string()),
                (
                    "filelist".to_string(),
                    serde_json::to_string(&json!([{
                        "path": real_from.clone(),
                        "newname": name_to,
                    }]))
                    .unwrap_or_default(),
                ),
            ];
            let v = client.api(
                "POST",
                "/rest/2.0/xpan/file",
                &[
                    ("method", "filemanager".to_string()),
                    ("opera", "rename".to_string()),
                ],
                Some(&form),
            )?;
            let code = errno_of(&v);
            if matches!(code, -7 | -8 | 31061) || code == 12 {
                // 目标已存在：删掉旧目标后重试（目录索引的 .new 覆盖正式索引会走这里）
                let del_form = vec![
                    ("async".to_string(), "0".to_string()),
                    (
                        "filelist".to_string(),
                        serde_json::to_string(&json!([real_to.clone()])).unwrap_or_default(),
                    ),
                ];
                let del = client.api(
                    "POST",
                    "/rest/2.0/xpan/file",
                    &[
                        ("method", "filemanager".to_string()),
                        ("opera", "delete".to_string()),
                    ],
                    Some(&del_form),
                )?;
                let _ = check_manager(del);
                let retry = client.api(
                    "POST",
                    "/rest/2.0/xpan/file",
                    &[
                        ("method", "filemanager".to_string()),
                        ("opera", "rename".to_string()),
                    ],
                    Some(&form),
                )?;
                check_manager(retry)?;
            } else {
                check_manager(v)?;
            }
        } else {
            // 跨目录移动：filelist 用对象数组，ondup=overwrite 覆盖同名目标。
            let item = json!({
                "path": real_from.clone(),
                "dest": parent_to,
                "newname": name_to,
                "ondup": "overwrite",
            });
            let form = vec![
                ("async".to_string(), "0".to_string()),
                ("filelist".to_string(), serde_json::to_string(&json!([item])).unwrap_or_default()),
            ];
            let v = client.api(
                "POST",
                "/rest/2.0/xpan/file",
                &[
                    ("method", "filemanager".to_string()),
                    ("opera", "move".to_string()),
                ],
                Some(&form),
            )?;
            check_manager(v)?;
        }
        client.invalidate_path(&real_from);
        client.invalidate_path(&real_to);
        Ok(())
    }

    fn quota(&self) -> Result<QuotaResult, String> {
        let client = self.client()?;
        let v = client.api(
            "GET",
            "/api/quota",
            &[
                ("checkfree", "1".to_string()),
                ("checkexpire", "1".to_string()),
            ],
            None,
        )?;
        if errno_of(&v) == 0 && (v.get("total").is_some() || v.get("used").is_some()) {
            return Ok(QuotaResult {
                used: v.get("used").and_then(Value::as_u64),
                total: v.get("total").and_then(Value::as_u64),
            });
        }
        // 退回旧版 pcs quota（quota/used）
        let v = client.api_at(
            "https://pcs.baidu.com",
            "GET",
            "/rest/2.0/pcs/quota",
            &[("method", "info".to_string())],
            None,
        )?;
        let v = check(v)?;
        Ok(QuotaResult {
            used: v.get("used").and_then(Value::as_u64),
            total: v.get("quota").and_then(Value::as_u64),
        })
    }

    fn account_name(&self) -> Result<String, String> {
        Ok(self
            .client
            .as_ref()
            .map(|c| c.login_name.lock().unwrap().clone())
            .unwrap_or_default())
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
            // 表单面板预填：把已保存的应用配置回给宿主（未配置则返回空串）。
            fsc_plugin::auth_op::FORM_VALUES => {
                let values = match oauth::load_config() {
                    Ok(cfg) => json!({
                        "app_key": cfg.app_key,
                        "secret_key": cfg.secret_key,
                        "app_name": cfg.app_name,
                    }),
                    Err(_) => json!({"app_key": "", "secret_key": "", "app_name": ""}),
                };
                let reply = fsc_plugin::AuthReply {
                    status: "values".to_string(),
                    message: Some(values.to_string()),
                    ..Default::default()
                };
                serde_json::to_value(reply).map_err(|e| e.to_string())
            }
            fsc_plugin::auth_op::QR_START => {
                let cfg = oauth::load_config()?;
                let info = oauth::device_code_start(&self.auth_agent, &cfg)?;
                // 优先用百度返回的二维码图；拉取失败时用本地二维码（内容为授权页地址）兜底。
                let image = oauth::fetch_qr_image(&self.auth_agent, &info.qrcode_url)
                    .or_else(|| oauth::qr_svg_data_url(&info.verification_url).ok());
                // 二维码界面与后续轮询用同一句提示（链接由宿主渲染成可点击）。
                let message = format!(
                    "请扫码或打开 {} 确认授权（授权码:{}）",
                    info.verification_url, info.user_code
                );
                {
                    let mut guard = self.device.lock().unwrap();
                    *guard = Some(DeviceFlow {
                        device_code: info.device_code,
                        interval_secs: info.interval,
                        next_poll: Instant::now(),
                        expires_at_secs: now_secs() + info.expires_in,
                        message: message.clone(),
                    });
                }
                pending_reply(&message, image)
            }
            fsc_plugin::auth_op::QR_POLL => {
                let (device_code, message, interval) = {
                    let mut guard = self.device.lock().unwrap();
                    let Some(flow) = guard.as_mut() else {
                        return Err("请先获取授权二维码（设备码）".to_string());
                    };
                    if now_secs() >= flow.expires_at_secs {
                        *guard = None;
                        return status_reply("expired", "授权码已过期，请重新获取");
                    }
                    if Instant::now() < flow.next_poll {
                        return pending_reply(&flow.message, None);
                    }
                    flow.next_poll = Instant::now() + Duration::from_secs(flow.interval_secs);
                    (flow.device_code.clone(), flow.message.clone(), flow.interval_secs)
                };
                let cfg = oauth::load_config()?;
                match oauth::device_code_poll(&self.auth_agent, &cfg, &device_code)? {
                    oauth::DevicePoll::Pending => pending_reply(&message, None),
                    oauth::DevicePoll::SlowDown => {
                        {
                            let mut guard = self.device.lock().unwrap();
                            if let Some(flow) = guard.as_mut() {
                                flow.interval_secs = (interval + 2).min(15);
                                flow.next_poll =
                                    Instant::now() + Duration::from_secs(flow.interval_secs);
                            }
                        }
                        pending_reply(&message, None)
                    }
                    oauth::DevicePoll::Expired => {
                        self.device.lock().unwrap().take();
                        status_reply("expired", "授权码已过期，请重新获取")
                    }
                    oauth::DevicePoll::Declined => {
                        self.device.lock().unwrap().take();
                        status_reply("error", "用户拒绝了授权，请重新获取授权码")
                    }
                    oauth::DevicePoll::Granted(tokens) => {
                        self.device.lock().unwrap().take();
                        let password = serde_json::to_string(&tokens.to_json()).unwrap_or_default();
                        let probe = BaiduClient::new(cfg, tokens, None, String::new());
                        let (uk, name) = probe.uinfo()?;
                        let uid = if uk.is_empty() { name.clone() } else { uk };
                        let login_name = if name.is_empty() { None } else { Some(name) };
                        connected_reply(uid, password, login_name)
                    }
                }
            }
            fsc_plugin::auth_op::FORM_LOGIN => {
                // 「开放平台应用配置」表单：字段含 app_key / secret_key / app_name 任一即按配置保存处理。
                let is_config_form = ["app_key", "secret_key", "app_name"]
                    .iter()
                    .any(|k| params.get(*k).is_some());
                if is_config_form {
                    let existing = oauth::load_config().ok();
                    let pick = |input: String, old: Option<&String>| -> String {
                        if input.is_empty() {
                            old.cloned().unwrap_or_default()
                        } else {
                            input
                        }
                    };
                    let app_key = pick(str_param("app_key"), existing.as_ref().map(|c| &c.app_key));
                    let secret_key =
                        pick(str_param("secret_key"), existing.as_ref().map(|c| &c.secret_key));
                    let app_name = pick(str_param("app_name"), existing.as_ref().map(|c| &c.app_name));
                    if app_key.is_empty() || secret_key.is_empty() || app_name.is_empty() {
                        return Err("请填写 AppKey、SecretKey 与应用名称（应用名称即开放平台控制台里的应用名）".to_string());
                    }
                    let cfg = oauth::AppConfig {
                        app_key,
                        secret_key,
                        app_name,
                    };
                    let path = oauth::save_config(&cfg)?;
                    let message = format!(
                        "已保存开放平台应用配置（应用名称：{}，文件：{}）。点「扫码授权」获取二维码完成授权。",
                        cfg.app_name,
                        path.display()
                    );
                    return pending_reply(&message, None);
                }
                // 兼容高级用法：直接提交 access_token（整段令牌 JSON 或裸 token）。
                let cfg = oauth::load_config()?;
                let raw_access = str_param("access_token");
                if raw_access.is_empty() {
                    return Err("请填写 Access Token".to_string());
                }
                let (access, refresh) = parse_manual_tokens(&raw_access, &str_param("refresh_token"));
                let tokens = oauth::Tokens {
                    access_token: access.clone(),
                    refresh_token: refresh.clone(),
                    expires_at: 0,
                };
                let probe = BaiduClient::new(cfg, tokens, None, String::new());
                let (uk, name) = probe.uinfo().map_err(|e| format!("令牌校验失败：{e}"))?;
                let uid = if uk.is_empty() { name.clone() } else { uk };
                let password = serde_json::to_string(&json!({
                    "access_token": access,
                    "refresh_token": refresh,
                }))
                .unwrap_or_default();
                let login_name = if name.is_empty() { None } else { Some(name) };
                connected_reply(uid, password, login_name)
            }
            fsc_plugin::auth_op::WEBVIEW_LOGIN | fsc_plugin::auth_op::WEBVIEW_RESULT => {
                Err("百度网盘请使用「扫码授权（设备码）」或「手动令牌」登录".to_string())
            }
            other => Err(format!("不支持的百度网盘认证操作：{other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> oauth::AppConfig {
        oauth::AppConfig {
            app_key: "k".to_string(),
            secret_key: "s".to_string(),
            app_name: "fsc-test".to_string(),
        }
    }

    #[test]
    fn maps_host_paths_into_app_sandbox() {
        let cfg = cfg();
        assert_eq!(map_path(&cfg, "/"), "/apps/fsc-test");
        assert_eq!(map_path(&cfg, ""), "/apps/fsc-test");
        assert_eq!(map_path(&cfg, "/云上时光"), "/apps/fsc-test/云上时光");
        assert_eq!(
            map_path(&cfg, "//云上时光//abc/.fscindex"),
            "/apps/fsc-test/云上时光/abc/.fscindex"
        );
        // 规范化：`..` 不许逃出根目录
        assert_eq!(normalize_host("/a/../b"), "/b");
        assert_eq!(normalize_host("/../.."), "/");
        assert_eq!(map_path(&cfg, "/../../云上时光"), "/apps/fsc-test/云上时光");
    }

    #[test]
    fn splits_blocks_by_4mib_and_md5_matches_slices() {
        let dir = std::env::temp_dir().join(format!("fsc-baidu-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("blob.bin");
        let size = 2 * BLOCK_SIZE + 12345;
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let blocks = block_md5s(&path).unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0], hex(&Md5::digest(&data[..BLOCK_SIZE])));
        assert_eq!(blocks[1], hex(&Md5::digest(&data[BLOCK_SIZE..2 * BLOCK_SIZE])));
        assert_eq!(blocks[2], hex(&Md5::digest(&data[2 * BLOCK_SIZE..])));
        // 0 字节文件没有分片
        let empty = dir.join("empty.bin");
        std::fs::write(&empty, b"").unwrap();
        assert!(block_md5s(&empty).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_download_url_and_encodes_forms() {
        assert_eq!(
            with_access_token("https://d.pcs.baidu.com/file/x?fid=1", "a b"),
            "https://d.pcs.baidu.com/file/x?fid=1&access_token=a%20b"
        );
        assert_eq!(
            with_access_token("https://x/d?access_token=old", "new"),
            "https://x/d?access_token=old"
        );
        let form = form_encode(&[
            ("block_list".to_string(), "[\"ab\",\"cd\"]".to_string()),
            ("path".to_string(), "/apps/fsc/云上时光".to_string()),
        ]);
        assert_eq!(
            form,
            "block_list=%5B%22ab%22%2C%22cd%22%5D&path=%2Fapps%2Ffsc%2F%E4%BA%91%E4%B8%8A%E6%97%B6%E5%85%89"
        );
    }

    #[test]
    fn saves_app_config_from_login_form_and_merges_partial() {
        let dir = std::env::temp_dir().join(format!("fsc-baidu-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FSC_DATA_DIR", &dir);
        let backend = BaiduBackend::default();
        // 界面声明：单个组合面板（表单 + 二维码）：AppKey / SecretKey / 应用名称三输入框
        let methods = backend.auth_methods();
        assert_eq!(methods.len(), 1);
        match &methods[0] {
            fsc_plugin::AuthMethod::FormQr {
                fields,
                qr_action,
                save_action,
                hint,
                link,
                ..
            } => {
                let keys: Vec<&str> = fields.iter().map(|f| f.key.as_str()).collect();
                // 第一行是应用名称，其次 AppKey、SecretKey
                assert_eq!(keys, ["app_name", "app_key", "secret_key"]);
                // 应用名称占位提示不带括号说明
                assert_eq!(fields[0].placeholder.as_deref(), Some("应用详情里的应用名称"));
                assert_eq!(qr_action.as_deref(), Some("扫码授权"));
                assert_eq!(save_action.as_deref(), Some("保存"));
                assert_eq!(hint.as_deref(), Some("百度网盘开放平台："));
                assert_eq!(link.as_ref().map(|l| l.url.as_str()), Some("https://pan.baidu.com/union"));
            }
            _ => panic!("登录方式应为 FormQr 组合面板"),
        }
        // 未配置时 form_values 返回空串（输入框留空）
        let prefill = backend.auth("form_values", json!({})).unwrap();
        assert_eq!(prefill.get("status").and_then(Value::as_str), Some("values"));
        let empty: Value =
            serde_json::from_str(prefill.get("message").and_then(Value::as_str).unwrap()).unwrap();
        assert_eq!(empty, json!({"app_key": "", "secret_key": "", "app_name": ""}));
        // 首次填写三项：保存到 config.json 并提示点扫码授权
        let reply = backend
            .auth(
                "form_login",
                json!({"app_key": "K1", "secret_key": "S1", "app_name": "App1"}),
            )
            .unwrap();
        assert_eq!(reply.get("status").and_then(Value::as_str), Some("pending"));
        assert!(reply
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("已保存"));
        let cfg = oauth::load_config().unwrap();
        assert_eq!(
            (cfg.app_key.as_str(), cfg.secret_key.as_str(), cfg.app_name.as_str()),
            ("K1", "S1", "App1")
        );
        // 已配置时 form_values 回传当前配置（输入框预填）
        let prefill = backend.auth("form_values", json!({})).unwrap();
        let filled: Value =
            serde_json::from_str(prefill.get("message").and_then(Value::as_str).unwrap()).unwrap();
        assert_eq!(filled, json!({"app_key": "K1", "secret_key": "S1", "app_name": "App1"}));
        // 只改应用名称：其余留空沿用已有配置
        backend
            .auth(
                "form_login",
                json!({"app_key": "", "secret_key": "", "app_name": "App2"}),
            )
            .unwrap();
        let cfg = oauth::load_config().unwrap();
        assert_eq!(
            (cfg.app_key.as_str(), cfg.secret_key.as_str(), cfg.app_name.as_str()),
            ("K1", "S1", "App2")
        );
        // 配置缺失时只填一部分：报错且不落盘
        std::fs::remove_file(dir.join("config.json")).unwrap();
        let err = backend
            .auth(
                "form_login",
                json!({"app_key": "K1", "secret_key": "", "app_name": "App1"}),
            )
            .unwrap_err();
        assert!(err.contains("请填写"));
        let hint = oauth::load_config().unwrap_err();
        assert!(hint.contains("AppKey"));
        std::env::remove_var("FSC_DATA_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_baidu_errors_and_manual_tokens() {
        assert!(is_token_invalid(-6));
        assert!(is_token_invalid(110));
        assert!(is_token_invalid(111));
        assert!(!is_token_invalid(0));
        assert!(err_text(&json!({"errno": -9}), -9).contains("找不到"));
        assert!(err_text(&json!({"errno": -8}), -8).contains("已存在"));
        assert!(err_text(&json!({"errno": 31034}), 31034).contains("频繁"));
        assert!(err_text(&json!({"errno": 123, "errmsg": "boom"}), 123).contains("boom"));
        // 错误码解析同时兼容 errno 与 error_code，缺省视为成功
        assert_eq!(errno_of(&json!({"errno": -6})), -6);
        assert_eq!(errno_of(&json!({"error_code": 31023})), 31023);
        assert_eq!(errno_of(&json!({"errno": 0, "list": []})), 0);
        // 手动令牌：整段 JSON 或裸 access_token
        let (a, r) = parse_manual_tokens("{\"access_token\":\"A\",\"refresh_token\":\"R\"}", "");
        assert_eq!((a.as_str(), r.as_str()), ("A", "R"));
        let (a, r) = parse_manual_tokens("  RAW  ", " REF ");
        assert_eq!((a.as_str(), r.as_str()), ("RAW", "REF"));
        // 账号密码里的令牌还原
        let t = tokens_from_password("{\"access_token\":\"A\"}").unwrap();
        assert_eq!(t.access_token, "A");
        assert!(tokens_from_password("   ").is_err());
        assert_eq!(tokens_from_password("RAW").unwrap().access_token, "RAW");
    }
}
