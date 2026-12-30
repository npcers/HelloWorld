//! 夸克网盘插件：直连 drive.quark.cn 官方 Web API（Cookie 鉴权，不经过任何第三方）。
//! 支持目录/文件管理、分片上传（pre/hash/auth/part/commit/finish）、Range 下载、配额。

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use fsc_plugin::{
    capability, Backend, Entry, EntryKind, QuotaResult, ReadError, Upload, UploadControl,
};
use md5::{Digest, Md5};
use serde_json::{json, Value};
use sha1::Sha1;

mod login;

const API_BASE: &str = "https://drive.quark.cn/1/clouddrive";
const REFERER: &str = "https://pan.quark.cn";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) quark-cloud-drive/2.5.20 Chrome/100.0.4896.160 Electron/18.3.5.4-b478491100 Safari/537.36 Channel/pckk_other_ch";
const OSS_UA: &str = "aliyun-sdk-js/6.6.1 Chrome 98.0.4758.80 on Windows 10 64-bit";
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

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_secs() -> i64 {
    now_ms() / 1000
}

/// RFC 1123 UTC 时间（HTTP Date / x-oss-date），不依赖额外时间库。
fn http_date_now() -> String {
    let secs = now_secs();
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let weekdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    // 1970-01-01 是星期四
    let wd = weekdays[((days + 4).rem_euclid(7)) as usize];
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{wd}, {d:02} {} {y:04} {h:02}:{mi:02}:{s:02} GMT",
        months[(m - 1) as usize]
    )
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

fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            b' ' => out.push('%'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

struct HttpReply {
    status: u16,
    body: Vec<u8>,
    set_cookies: Vec<String>,
    etag: Option<String>,
}

fn raw_request(
    agent: &Agent,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
) -> Result<HttpReply, String> {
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
    let set_cookies = resp
        .all("set-cookie")
        .into_iter()
        .map(str::to_string)
        .collect();
    let etag = resp.header("etag").map(str::to_string);
    let mut body = Vec::new();
    resp.into_reader()
        .read_to_end(&mut body)
        .map_err(|e| format!("读取应答失败：{e}"))?;
    Ok(HttpReply {
        status,
        body,
        set_cookies,
        etag,
    })
}

fn parse_cookie_header(cookie: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for part in cookie.split(';') {
        if let Some((k, v)) = part.trim().split_once('=') {
            let k = k.trim();
            if !k.is_empty() {
                map.insert(k.to_string(), v.trim().to_string());
            }
        }
    }
    map
}

fn merge_set_cookies(cookie: &mut String, set_cookies: &[String]) -> bool {
    let mut map = parse_cookie_header(cookie);
    let mut changed = false;
    for raw in set_cookies {
        if let Some((pair, _)) = raw.split_once(';') {
            if let Some((k, v)) = pair.split_once('=') {
                let name = k.trim();
                if name == "__puus" || name == "__pus" {
                    if !v.trim().is_empty() && map.get(name).map(String::as_str) != Some(v.trim()) {
                        map.insert(name.to_string(), v.trim().to_string());
                        changed = true;
                    }
                }
            }
        }
    }
    if changed {
        let mut parts: Vec<String> = map.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
        parts.sort();
        *cookie = parts.join("; ");
    }
    changed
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

struct QuarkClient {
    agent: Agent,
    cookie: Mutex<String>,
    token_file: Mutex<Option<PathBuf>>,
    uid: String,
    caches: Mutex<Caches>,
}

impl QuarkClient {
    fn new(cookie: String, uid: String, token_file: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            agent: make_agent(5),
            cookie: Mutex::new(cookie),
            token_file: Mutex::new(token_file),
            uid,
            caches: Mutex::new(Caches::new()),
        })
    }

    fn persist_cookie(&self, cookie: &str) {
        if let Some(path) = self.token_file.lock().unwrap().clone() {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let plain = serde_json::to_vec(&json!({
                "uid": self.uid,
                "cookie": cookie,
            }))
            .unwrap_or_default();
            // 令牌不落明文：用内置根密钥加密（AAD 绑定渠道 + 文件名），唯一临时名写完原子替换。
            let blob = fsc_core::seal_token("quark", &fsc_core::token_id(&path), &plain);
            let tmp = path.with_extension(format!("tok.{}.tmp", fsc_core::random_name()));
            if std::fs::write(&tmp, &blob).is_ok() {
                if std::fs::rename(&tmp, &path).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        }
    }

    fn cookie_str(&self) -> String {
        self.cookie.lock().unwrap().clone()
    }

    fn base_headers(&self) -> Vec<(String, String)> {
        vec![
            ("Cookie".to_string(), self.cookie_str()),
            ("Accept".to_string(), "application/json, text/plain, */*".to_string()),
            ("Referer".to_string(), REFERER.to_string()),
            ("User-Agent".to_string(), UA.to_string()),
        ]
    }

    fn handle_cookie_update(&self, set_cookies: &[String]) {
        let mut cookie = self.cookie.lock().unwrap();
        let changed = merge_set_cookies(&mut cookie, set_cookies);
        if changed {
            let value = cookie.clone();
            drop(cookie);
            self.persist_cookie(&value);
        }
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let mut url = format!("{API_BASE}{path}?pr=ucpro&fr=pc");
        for (k, v) in query {
            url.push('&');
            url.push_str(&enc(k));
            url.push('=');
            url.push_str(&enc(v));
        }
        let mut headers = self.base_headers();
        let bytes = match body {
            Some(v) => {
                headers.push(("Content-Type".to_string(), "application/json".to_string()));
                Some(serde_json::to_vec(v).map_err(|e| e.to_string())?)
            }
            None => None,
        };
        let reply = raw_request(&self.agent, method, &url, &headers, bytes.as_deref())?;
        self.handle_cookie_update(&reply.set_cookies);
        let value: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
        let status = value
            .get("status")
            .and_then(Value::as_u64)
            .unwrap_or(reply.status as u64);
        let code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
        if reply.status >= 400 || status >= 400 || code != 0 {
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let lower = message.to_lowercase();
            if reply.status == 401
                || status == 401
                || lower.contains("login")
                || message.contains("登录")
                || message.contains("失效")
                || code == 31001
            {
                return Err("夸克网盘登录已失效，请重新网页登录".to_string());
            }
            let http_status = reply.status;
            return Err(if message.is_empty() {
                format!("夸克网盘接口错误（status={http_status}, code={code}）")
            } else {
                format!("夸克网盘接口错误：{message}（code={code}）")
            });
        }
        Ok(value)
    }

    fn list_children_uncached(&self, pdir_fid: &str) -> Result<Vec<Value>, String> {
        let mut out = Vec::new();
        let size = 100usize;
        let mut page = 1usize;
        loop {
            let page_s = page.to_string();
            let size_s = size.to_string();
            let value = self.request(
                "GET",
                "/file/sort",
                &[
                    ("pdir_fid", pdir_fid.to_string()),
                    ("_size", size_s.clone()),
                    ("_fetch_total", "1".to_string()),
                    ("fetch_all_file", "1".to_string()),
                    ("fetch_risk_file_name", "1".to_string()),
                    ("_sort", "file_type:asc,file_name:asc".to_string()),
                    ("_page", page_s),
                ],
                None,
            )?;
            let items = value
                .pointer("/data/list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let total = value
                .pointer("/metadata/_total")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let got = items.len();
            out.extend(items);
            if got == 0 || out.len() >= total || page > 500 {
                break;
            }
            page += 1;
        }
        Ok(out)
    }

    fn list_children(&self, pdir_fid: &str) -> Result<Vec<Value>, String> {
        {
            let cache = self.caches.lock().unwrap();
            if let Some((at, items)) = cache.lists.get(pdir_fid) {
                if at.elapsed() < LIST_TTL {
                    return Ok(items.clone());
                }
            }
        }
        let items = self.list_children_uncached(pdir_fid)?;
        self.caches
            .lock()
            .unwrap()
            .lists
            .insert(pdir_fid.to_string(), (Instant::now(), items.clone()));
        Ok(items)
    }

    fn resolve_dir(&self, path: &str) -> Result<String, String> {
        let norm = normalize(path);
        if norm == "/" {
            return Ok("0".to_string());
        }
        {
            let cache = self.caches.lock().unwrap();
            if let Some(fid) = cache.dirs.get(&norm) {
                return Ok(fid.clone());
            }
        }
        let mut cur = "0".to_string();
        let mut prefix = String::new();
        for seg in norm.split('/').filter(|s| !s.is_empty()) {
            let child_path = format!("{prefix}/{seg}");
            if let Some(fid) = self.caches.lock().unwrap().dirs.get(&child_path).cloned() {
                cur = fid;
                prefix = child_path;
                continue;
            }
            // 新建目录/文件在夸克列表里可能延迟可见：未找到时短暂重试
            let mut found_item: Option<Value> = None;
            for attempt in 0..4 {
                let children = if attempt == 0 {
                    self.list_children(&cur)?
                } else {
                    std::thread::sleep(Duration::from_millis(500));
                    self.list_children_uncached(&cur)?
                };
                if let Some(it) = children.iter().find(|it| {
                    it.get("file").and_then(Value::as_bool) == Some(false)
                        && it.get("file_name").and_then(Value::as_str) == Some(seg)
                }) {
                    found_item = Some(it.clone());
                    break;
                }
            }
            let found = found_item.ok_or_else(|| format!("夸克网盘找不到目录：{seg}"))?;
            let fid = found
                .get("fid")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("夸克网盘目录缺少 fid：{seg}"))?
                .to_string();
            self.caches
                .lock()
                .unwrap()
                .dirs
                .insert(child_path.clone(), fid.clone());
            cur = fid;
            prefix = child_path;
        }
        Ok(cur)
    }

    fn resolve_item(&self, path: &str) -> Result<Value, String> {
        let norm = normalize(path);
        if norm == "/" {
            return Ok(json!({"fid":"0","file_name":"/","file":false,"size":0}));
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
        let parent_fid = self.resolve_dir(&parent)?;
        for attempt in 0..4 {
            let children = if attempt == 0 {
                self.list_children(&parent_fid)?
            } else {
                std::thread::sleep(Duration::from_millis(500));
                self.list_children_uncached(&parent_fid)?
            };
            if let Some(found) = children
                .into_iter()
                .find(|it| it.get("file_name").and_then(Value::as_str) == Some(name.as_str()))
            {
                let mut cache = self.caches.lock().unwrap();
                cache.items.retain(|_, (_, at)| at.elapsed() < ITEM_TTL);
                cache.items.insert(norm, (found.clone(), Instant::now()));
                return Ok(found);
            }
        }
        Err(format!("夸克网盘找不到条目：{name}"))
    }

    fn clear_caches(&self) {
        self.caches.lock().unwrap().clear_all();
    }

    /// 只让某个目录的实际列表缓存失效（路径→目录 fid 已缓存时），保留直链缓存。
    fn invalidate_dir(&self, path: &str) {
        let norm = normalize(path);
        let mut cache = self.caches.lock().unwrap();
        if let Some(fid) = cache.dirs.get(&norm).cloned() {
            cache.lists.remove(&fid);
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
        if let Some((item, _)) = cache.items.remove(&norm) {
            if let Some(fid) = item.get("fid").and_then(Value::as_str) {
                cache.links.remove(fid);
            }
        }
        cache.items.retain(|k, _| !k.starts_with(&prefix));
        if let Some(fid) = cache.dirs.get(&norm).cloned() {
            cache.lists.remove(&fid);
        }
        if let Some(fid) = cache.dirs.get(&parent).cloned() {
            cache.lists.remove(&fid);
        }
        cache.dirs.retain(|k, _| !subtree(k));
        let parent_prefix = if parent == "/" { "/".to_string() } else { format!("{parent}/") };
        let direct = |k: &String| k.starts_with(&parent_prefix) && !k[parent_prefix.len()..].contains('/');
        cache.items.retain(|k, _| !direct(k));
    }

    /// 批量预热直链：夸克 /file/download 支持一次提交多个 fids（已缓存有效直链的跳过）。
    fn prefetch_links(&self, fids: &[String]) {
        let mut need: Vec<String> = Vec::new();
        for fid in fids {
            if fid.is_empty() || need.iter().any(|x| x == fid) {
                continue;
            }
            let cached = {
                let cache = self.caches.lock().unwrap();
                cache
                    .links
                    .get(fid)
                    .map(|(_, exp)| *exp > now_secs() + 5)
                    .unwrap_or(false)
            };
            if !cached {
                need.push(fid.clone());
            }
        }
        if need.is_empty() {
            return;
        }
        let Ok(value) = self.request("POST", "/file/download", &[], Some(&json!({ "fids": need }))) else {
            return;
        };
        let Some(arr) = value.pointer("/data").and_then(Value::as_array) else {
            return;
        };
        let now = now_secs();
        let mut cache = self.caches.lock().unwrap();
        for (i, item) in arr.iter().enumerate() {
            let Some(url) = item
                .get("download_url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
            else {
                continue;
            };
            let fid = item
                .get("fid")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| need.get(i).cloned());
            if let Some(fid) = fid {
                cache.links.insert(fid, (url.to_string(), now + LINK_TTL_SECS));
            }
        }
    }

    fn download_link(&self, fid: &str, force: bool) -> Result<String, String> {
        if !force {
            let cache = self.caches.lock().unwrap();
            if let Some((url, exp)) = cache.links.get(fid) {
                if *exp > now_secs() + 5 {
                    return Ok(url.clone());
                }
            }
        }
        let value = self.request(
            "POST",
            "/file/download",
            &[],
            Some(&json!({ "fids": [fid] })),
        )?;
        let url = value
            .pointer("/data/0/download_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "夸克网盘没有返回下载地址".to_string())?
            .to_string();
        self.caches
            .lock()
            .unwrap()
            .links
            .insert(fid.to_string(), (url.clone(), now_secs() + LINK_TTL_SECS));
        Ok(url)
    }

    fn cdn_get(&self, url: &str, range: Option<(u64, u32)>) -> Result<HttpReply, String> {
        let mut headers = vec![
            ("Cookie".to_string(), self.cookie_str()),
            ("Referer".to_string(), REFERER.to_string()),
            ("User-Agent".to_string(), UA.to_string()),
            ("Accept-Encoding".to_string(), "identity".to_string()),
        ];
        if let Some((offset, length)) = range {
            if length == 0 {
                return Ok(HttpReply {
                    status: 206,
                    body: Vec::new(),
                    set_cookies: Vec::new(),
                    etag: None,
                });
            }
            let end = offset.saturating_add(length as u64).saturating_sub(1);
            headers.push(("Range".to_string(), format!("bytes={offset}-{end}")));
        }
        raw_request(&self.agent, "GET", url, &headers, None)
    }
}

// ───────── 上传 ─────────

struct QuarkUpload {
    client: Arc<QuarkClient>,
    parent_fid: String,
    parent_path: String,
    name: String,
    temp: PathBuf,
    file: Option<File>,
    written: u64,
    size: u64,
}

impl Write for QuarkUpload {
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

fn upload_host(upload_url: &str) -> String {
    let rest = upload_url
        .strip_prefix("https://")
        .or_else(|| upload_url.strip_prefix("http://"))
        .unwrap_or(upload_url);
    rest.trim_end_matches('/').to_string()
}

impl QuarkUpload {
    fn do_finish(mut self, mut control: Option<UploadControl>) -> Result<(), String> {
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
        let result = self.upload_now(&mut control);
        let _ = std::fs::remove_file(&self.temp);
        result
    }

    fn upload_now(&mut self, control: &mut Option<UploadControl>) -> Result<(), String> {
        let client = &self.client;
        let mime = "application/octet-stream";
        // 计算 md5 / sha1
        let (md5_hex, sha1_hex) = {
            let mut f = File::open(&self.temp).map_err(|e| format!("打开上传临时文件失败：{e}"))?;
            let mut md5 = Md5::new();
            let mut sha1 = Sha1::new();
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                if let Some(ctl) = control.as_ref() {
                    if ctl.cancel.load(Ordering::Relaxed) {
                        return Err("已取消".to_string());
                    }
                }
                let n = f.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                md5.update(&buf[..n]);
                sha1.update(&buf[..n]);
            }
            (
                hex::encode(md5.finalize()),
                hex::encode(sha1.finalize()),
            )
        };
        // 记录上传前目录里的 fid，上传完成后据此识别新文件（夸克遇到同名会自动重命名）
        let before_fids: std::collections::HashSet<String> = client
            .list_children_uncached(&self.parent_fid)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|it| it.get("fid").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let now = now_ms();
        let pre_body = json!({
            "ccp_hash_update": true,
            "dir_name": "",
            "file_name": self.name,
            "format_type": mime,
            "l_created_at": now,
            "l_updated_at": now,
            "pdir_fid": self.parent_fid,
            "size": self.size,
        });
        let pre = client.request("POST", "/file/upload/pre", &[], Some(&pre_body))?;
        let data = pre.get("data").cloned().unwrap_or(Value::Null);
        let task_id = data
            .get("task_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let auth_info = data
            .get("auth_info")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let upload_id = data
            .get("upload_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let obj_key = data
            .get("obj_key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let bucket = data
            .get("bucket")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let upload_url = data
            .get("upload_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let callback = data.get("callback").cloned().unwrap_or(Value::Null);
        if task_id.is_empty() || auth_info.is_empty() || upload_id.is_empty() || obj_key.is_empty()
        {
            return Err("夸克网盘创建上传任务失败".to_string());
        }
        // 秒传/哈希检查
        let hash_resp = client.request(
            "POST",
            "/file/update/hash",
            &[],
            Some(&json!({ "md5": md5_hex, "sha1": sha1_hex, "task_id": task_id })),
        )?;
        if hash_resp
            .pointer("/data/finish")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            if let Some(ctl) = control.as_mut() {
                (ctl.progress)(self.size, self.size);
            }
            let full = if self.parent_path == "/" {
                format!("/{}", self.name)
            } else {
                format!("{}/{}", self.parent_path, self.name)
            };
            client.invalidate_written(&full);
            return Ok(());
        }
        let part_size = pre
            .pointer("/metadata/part_size")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .unwrap_or(4 * 1024 * 1024) as usize;
        let total = self.size as usize;
        let part_count = if total == 0 {
            1
        } else {
            (total + part_size - 1) / part_size
        };
        let host = upload_host(&upload_url);
        let mut src = File::open(&self.temp).map_err(|e| format!("打开上传临时文件失败：{e}"))?;
        let mut etags: Vec<String> = Vec::with_capacity(part_count);
        let mut uploaded = 0u64;
        for part_no in 1..=part_count {
            if let Some(ctl) = control.as_ref() {
                if ctl.cancel.load(Ordering::Relaxed) {
                    return Err("已取消".to_string());
                }
            }
            let start = (part_no - 1) as u64 * part_size as u64;
            let want = ((self.size - start).min(part_size as u64)) as usize;
            let mut buf = vec![0u8; want];
            if want > 0 {
                src.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
                src.read_exact(&mut buf)
                    .map_err(|e| format!("读取上传临时文件失败：{e}"))?;
            }
            let time_str = http_date_now();
            let auth_meta = format!(
                "PUT\n\n{mime}\n{time_str}\n{time_str}\nx-oss-date:{time_str}\nx-oss-user-agent:{OSS_UA}\n/{bucket}/{obj_key}?partNumber={part_no}&uploadId={upload_id}"
            );
            let auth = client.request(
                "POST",
                "/file/upload/auth",
                &[],
                Some(&json!({
                    "auth_info": auth_info,
                    "auth_meta": auth_meta,
                    "task_id": task_id,
                })),
            )?;
            let auth_key = auth
                .pointer("/data/auth_key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if auth_key.is_empty() {
                return Err("夸克网盘上传授权失败".to_string());
            }
            let put_url = format!(
                "https://{bucket}.{host}/{obj_key}?partNumber={part_no}&uploadId={upload_id}"
            );
            let put_headers = vec![
                ("Authorization".to_string(), auth_key),
                ("Content-Type".to_string(), mime.to_string()),
                ("Referer".to_string(), "https://pan.quark.cn/".to_string()),
                ("x-oss-date".to_string(), time_str.clone()),
                ("x-oss-user-agent".to_string(), OSS_UA.to_string()),
            ];
            let reply = raw_request(&client.agent, "PUT", &put_url, &put_headers, Some(&buf))?;
            if reply.status != 200 {
                return Err(format!(
                    "夸克网盘上传分片失败：HTTP {} {}",
                    reply.status,
                    String::from_utf8_lossy(&reply.body[..reply.body.len().min(120)])
                ));
            }
            etags.push(reply.etag.unwrap_or_default());
            uploaded += want as u64;
            if let Some(ctl) = control.as_mut() {
                (ctl.progress)(uploaded.min(self.size), self.size);
            }
        }
        // commit
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<CompleteMultipartUpload>\n");
        for (i, etag) in etags.iter().enumerate() {
            xml.push_str(&format!(
                "<Part>\n<PartNumber>{}</PartNumber>\n<ETag>{}</ETag>\n</Part>\n",
                i + 1,
                etag
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");
        let content_md5 = base64::engine::general_purpose::STANDARD.encode(Md5::digest(xml.as_bytes()));
        let callback_json = serde_json::to_vec(&callback).map_err(|e| e.to_string())?;
        let callback_b64 =
            base64::engine::general_purpose::STANDARD.encode(callback_json);
        let time_str = http_date_now();
        let commit_meta = format!(
            "POST\n{content_md5}\napplication/xml\n{time_str}\nx-oss-callback:{callback_b64}\nx-oss-date:{time_str}\nx-oss-user-agent:{OSS_UA}\n/{bucket}/{obj_key}?uploadId={upload_id}"
        );
        let auth = client.request(
            "POST",
            "/file/upload/auth",
            &[],
            Some(&json!({
                "auth_info": auth_info,
                "auth_meta": commit_meta,
                "task_id": task_id,
            })),
        )?;
        let auth_key = auth
            .pointer("/data/auth_key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if auth_key.is_empty() {
            return Err("夸克网盘上传合并授权失败".to_string());
        }
        let complete_url = format!("https://{bucket}.{host}/{obj_key}?uploadId={upload_id}");
        let complete_headers = vec![
            ("Authorization".to_string(), auth_key),
            ("Content-MD5".to_string(), content_md5),
            ("Content-Type".to_string(), "application/xml".to_string()),
            ("Referer".to_string(), "https://pan.quark.cn/".to_string()),
            ("x-oss-callback".to_string(), callback_b64),
            ("x-oss-date".to_string(), time_str.clone()),
            ("x-oss-user-agent".to_string(), OSS_UA.to_string()),
        ];
        let reply = raw_request(
            &client.agent,
            "POST",
            &complete_url,
            &complete_headers,
            Some(xml.as_bytes()),
        )?;
        if reply.status != 200 {
            return Err(format!(
                "夸克网盘合并分片失败：HTTP {} {}",
                reply.status,
                String::from_utf8_lossy(&reply.body[..reply.body.len().min(160)])
            ));
        }
        // finish
        let finish_resp = client.request(
            "POST",
            "/file/upload/finish",
            &[],
            Some(&json!({ "obj_key": obj_key, "task_id": task_id })),
        )?;
        std::thread::sleep(Duration::from_millis(800));
        // 覆盖语义：夸克同名上传会自动改名（如 `.fscindex(1)`）。
        // 用上传前后新增的 fid 找到新文件，删掉同名旧条目，再把新文件改回目标名。
        let mut new_fid = finish_resp
            .pointer("/data/fid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut after_children: Vec<Value> = Vec::new();
        for _ in 0..6 {
            if let Ok(children) = client.list_children_uncached(&self.parent_fid) {
                let new_entries: Vec<&Value> = children
                    .iter()
                    .filter(|it| {
                        it.get("file").and_then(Value::as_bool) == Some(true)
                            && it
                                .get("fid")
                                .and_then(Value::as_str)
                                .map(|fid| !before_fids.contains(fid))
                                .unwrap_or(false)
                    })
                    .collect();
                if let Some(it) = new_entries.first() {
                    if new_fid.is_empty() {
                        new_fid = it.get("fid").and_then(Value::as_str).unwrap_or("").to_string();
                    }
                }
                after_children = children;
                if !new_fid.is_empty() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        if !new_fid.is_empty() {
            let old_ids: Vec<String> = after_children
                .iter()
                .filter(|it| {
                    it.get("file").and_then(Value::as_bool) == Some(true)
                        && it.get("file_name").and_then(Value::as_str) == Some(self.name.as_str())
                        && it.get("fid").and_then(Value::as_str) != Some(new_fid.as_str())
                })
                .filter_map(|it| it.get("fid").and_then(Value::as_str).map(str::to_string))
                .collect();
            let new_name_now = after_children
                .iter()
                .find(|it| it.get("fid").and_then(Value::as_str) == Some(new_fid.as_str()))
                .and_then(|it| it.get("file_name").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            if !old_ids.is_empty() {
                let _ = client.request(
                    "POST",
                    "/file/delete",
                    &[],
                    Some(&json!({ "action_type": 1, "exclude_fids": [], "filelist": old_ids })),
                );
            }
            if new_name_now != self.name {
                let _ = client.request(
                    "POST",
                    "/file/rename",
                    &[],
                    Some(&json!({ "fid": new_fid, "file_name": self.name })),
                );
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

impl Upload for QuarkUpload {
    fn finish(self: Box<Self>) -> Result<(), String> {
        (*self).do_finish(None)
    }
    fn finish_resumable(self: Box<Self>, control: UploadControl) -> Result<(), String> {
        (*self).do_finish(Some(control))
    }
}

// ───────── Backend ─────────

#[derive(Default)]
pub struct QuarkBackend {
    client: Option<Arc<QuarkClient>>,
    /// 原生登录会话（短信 / 夸克 App 扫码 / 微信扫码），由宿主通过 `auth` 操作驱动。
    login: Mutex<Option<(&'static str, login::LoginSession)>>,
    /// 触发滑块验证时暂存的原始操作（op + params），滑块通过后自动重放一次。
    retry: Mutex<Option<(String, Value)>>,
    /// 当前网页登录窗口的用途："captcha"（滑块验证）或 "login"（官方网页登录）。
    webview_mode: Mutex<String>,
}

const QUARK_HOME_PAGE: &str = "https://pan.quark.cn/";
const QUARK_CAPTCHA_PAGE: &str = "https://uop.quark.cn/cas/custom/login?custom_login_type=mobile&client_id=532&display=pc&spm_b=weblogin&stats_extra=";
const QUARK_CAPTCHA_OK: &str = "https://uop.quark.cn/fsc-quark-captcha";
const QUARK_CAPTCHA_CANCEL: &str = "https://uop.quark.cn/fsc-quark-captcha-cancel";
const QUARK_CAPTCHA_SCRIPT: &str = r#"
(function () {
  try {
    if (location.hostname !== 'uop.quark.cn') return;
    var started = false;
    var styled = false;
    var sent = false;
    function stylePage() {
      if (styled) return;
      styled = true;
      var style = document.createElement('style');
      style.textContent = 'html,body{height:100%!important;margin:0!important;padding:0!important;overflow:hidden!important;background:#fff!important}' +
        'body > *:not(#aliyunCaptcha-window-popup){display:none!important}' +
        '#aliyunCaptcha-btn-close{display:none!important}' +
        '#aliyunCaptcha-window-popup{top:0!important;left:0!important;right:auto!important;bottom:auto!important;width:100%!important;height:100%!important;margin:0!important;padding:0!important;max-width:none!important;border:none!important;border-radius:0!important;box-shadow:none!important;transform:none!important;display:flex!important;align-items:center!important;justify-content:center!important;background:#fff!important}';
      (document.head || document.documentElement).appendChild(style);
    }
    setInterval(function () {
      try {
        if (!started && window.captchaV2SendSmsCode && window.AliyunCaptchaV2 && window.AliyunCaptchaV2.captchaInstance) {
          started = true;
          stylePage();
          window.captchaV2SendSmsCode('https://uop.quark.cn/cas/', 'nvc');
        }
        if (started && !sent && window.AliyunCaptchaV2 && window.AliyunCaptchaV2.captchaVerifyParam) {
          sent = true;
          var p = window.AliyunCaptchaV2.captchaVerifyParam;
          location.href = 'https://uop.quark.cn/fsc-quark-captcha?param=' + encodeURIComponent(p);
        }
      } catch (e) {}
    }, 150);
    document.addEventListener('keydown', function (e) {
      if (e.key === 'Escape') location.href = 'https://uop.quark.cn/fsc-quark-captcha-cancel';
    });
  } catch (e) {}
})();
"#;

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

fn default_token_path(uid: &str) -> Option<PathBuf> {
    let safe: String = uid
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

impl QuarkBackend {
    fn client(&self) -> Result<Arc<QuarkClient>, String> {
        self.client
            .clone()
            .ok_or_else(|| "尚未连接夸克网盘".to_string())
    }
}

impl Backend for QuarkBackend {
    fn name(&self) -> &str {
        "夸克"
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

    fn prefetch_links(&self, paths: &[String]) {
        let Some(client) = &self.client else { return };
        let mut fids: Vec<String> = Vec::new();
        for path in paths {
            let norm = normalize(path);
            let item = {
                let cache = client.caches.lock().unwrap();
                cache.items.get(&norm).map(|(item, _)| item.clone())
            };
            let item = match item {
                Some(item) => item,
                None => match client.resolve_item(&norm) {
                    Ok(item) => item,
                    Err(_) => continue,
                },
            };
            if item.get("file").and_then(Value::as_bool) != Some(true) {
                continue; // 只预热文件
            }
            if let Some(fid) = item.get("fid").and_then(Value::as_str) {
                fids.push(fid.to_string());
            }
        }
        client.prefetch_links(&fids);
    }

    fn channel_id(&self) -> String {
        "quark".to_string()
    }

    fn auth_methods(&self) -> Vec<fsc_plugin::AuthMethod> {
        use fsc_plugin::{AuthMethod, QrKind};
        vec![
            AuthMethod::Sms {
                title: Some("短信登录".to_string()),
            },
            AuthMethod::Qr {
                title: Some("扫码登录".to_string()),
                kinds: vec![
                    QrKind {
                        id: "app".to_string(),
                        label: "夸克 App 扫码".to_string(),
                    },
                    QrKind {
                        id: "wechat".to_string(),
                        label: "微信扫码".to_string(),
                    },
                ],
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
        let uid = url
            .strip_prefix("quark://")
            .unwrap_or(username)
            .trim()
            .to_string();
        let uid = if uid.is_empty() {
            username.trim().to_string()
        } else {
            uid
        };
        if uid.is_empty() {
            return Err("缺少夸克网盘用户标识".to_string());
        }
        let token_file = if extra.trim().is_empty() {
            default_token_path(&uid)
        } else {
            Some(PathBuf::from(extra.trim()))
        };
        // 令牌文件里是轮换后的最新 Cookie，优先使用（新格式加密；旧版明文 JSON 兼容读取并原地迁移）
        let from_file = token_file.as_deref().and_then(|p| {
            let blob = std::fs::read(p).ok()?;
            let encrypted = fsc_core::open_token("quark", &fsc_core::token_id(p), &blob).is_some();
            let plain = fsc_core::read_token_plain("quark", p, &blob);
            let v: Value = serde_json::from_slice(&plain).ok()?;
            let cookie = v
                .get("cookie")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|s| !s.trim().is_empty())?;
            if !encrypted {
                // 旧版明文令牌：读到即原地改写为加密格式（失败不影响本次读取）。
                let upgraded = serde_json::to_vec(&json!({
                    "uid": v.get("uid").and_then(Value::as_str).unwrap_or(""),
                    "cookie": cookie,
                }))
                .unwrap_or_default();
                let sealed = fsc_core::seal_token("quark", &fsc_core::token_id(p), &upgraded);
                let tmp = p.with_extension(format!("tok.{}.tmp", fsc_core::random_name()));
                if std::fs::write(&tmp, &sealed).is_ok() && std::fs::rename(&tmp, p).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
            Some(cookie)
        });
        let cookie = from_file.unwrap_or_else(|| password.trim().to_string());
        if cookie.is_empty() {
            return Err("缺少夸克网盘登录 Cookie，请重新网页登录".to_string());
        }
        let client = QuarkClient::new(cookie, uid, token_file);
        // 验证登录态：列根目录
        client.list_children_uncached("0")?;
        client.persist_cookie(&client.cookie_str());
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
        let is_dir = item.get("file").and_then(Value::as_bool) == Some(false);
        Ok(Entry {
            name: parent_of(&norm).1,
            kind: if is_dir { EntryKind::Dir } else { EntryKind::File },
            size: if is_dir {
                0
            } else {
                item.get("size").and_then(Value::as_u64).unwrap_or(0)
            },
            mtime: item
                .get("updated_at")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                / 1000,
        })
    }

    fn list(&self, path: &str) -> Result<Vec<Entry>, String> {
        let client = self.client()?;
        let fid = client.resolve_dir(path)?;
        let children = client.list_children(&fid)?;
        let base = normalize(path);
        {
            // 回填 完整路径→条目：列表后 stat/open_read/read_range 解析子项不再重新列父目录
            let mut cache = client.caches.lock().unwrap();
            let now = Instant::now();
            cache.items.retain(|_, (_, at)| at.elapsed() < ITEM_TTL);
            for item in &children {
                if let Some(name) = item.get("file_name").and_then(Value::as_str) {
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
                .get("file_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                continue;
            }
            let is_dir = item.get("file").and_then(Value::as_bool) == Some(false);
            out.push(Entry {
                name,
                kind: if is_dir { EntryKind::Dir } else { EntryKind::File },
                size: if is_dir {
                    0
                } else {
                    item.get("size").and_then(Value::as_u64).unwrap_or(0)
                },
                mtime: item
                    .get("updated_at")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    / 1000,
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
        let fid = item
            .get("fid")
            .and_then(Value::as_str)
            .ok_or_else(|| ReadError::Other("夸克网盘条目缺少 fid".to_string()))?
            .to_string();
        let mut last_err = None;
        for attempt in 0..2 {
            let url = client
                .download_link(&fid, attempt > 0)
                .map_err(ReadError::Other)?;
            match client.cdn_get(&url, Some((offset, length))) {
                Ok(reply) => match reply.status {
                    206 | 200 => {
                        if offset > 0 && reply.status == 200 {
                            return Err(ReadError::NoRange);
                        }
                        let mut body = reply.body;
                        body.truncate(length as usize);
                        return Ok(body);
                    }
                    416 => return Ok(Vec::new()),
                    403 | 404 | 410 => {
                        last_err = Some(format!("夸克网盘下载失败：HTTP {}", reply.status));
                        continue;
                    }
                    code => {
                        return Err(ReadError::Other(format!(
                            "夸克网盘下载失败：HTTP {code} {}",
                            String::from_utf8_lossy(&reply.body[..reply.body.len().min(120)])
                        )));
                    }
                },
                Err(e) => return Err(ReadError::Network(e)),
            }
        }
        Err(ReadError::Other(
            last_err.unwrap_or_else(|| "夸克网盘下载失败".to_string()),
        ))
    }

    fn read_all(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), ReadError> {
        let client = self.client().map_err(ReadError::Other)?;
        let item = client.resolve_item(path).map_err(ReadError::Other)?;
        let fid = item
            .get("fid")
            .and_then(Value::as_str)
            .ok_or_else(|| ReadError::Other("夸克网盘条目缺少 fid".to_string()))?
            .to_string();
        for attempt in 0..2 {
            let url = client
                .download_link(&fid, attempt > 0)
                .map_err(ReadError::Other)?;
            match client.cdn_get(&url, None) {
                Ok(reply) => {
                    if matches!(reply.status, 403 | 404 | 410) {
                        continue;
                    }
                    if !(200..300).contains(&reply.status) {
                        return Err(ReadError::Other(format!(
                            "夸克网盘下载失败：HTTP {}",
                            reply.status
                        )));
                    }
                    return sink(&reply.body).map_err(ReadError::Other);
                }
                Err(e) => return Err(ReadError::Network(e)),
            }
        }
        Err(ReadError::Other(
            "夸克网盘下载失败：链接刷新后仍不可用".to_string(),
        ))
    }

    fn create(&self, path: &str, size: u64) -> Result<Box<dyn Upload>, String> {
        let client = self.client()?;
        let (parent, name) = parent_of(path);
        if name.is_empty() {
            return Err("文件名不能为空".to_string());
        }
        let parent_fid = client.resolve_dir(&parent)?;
        let temp = std::env::temp_dir().join(format!(
            "fsc-quark-up-{}-{}.part",
            std::process::id(),
            rand_hex(8)
        ));
        let file = File::create(&temp).map_err(|e| format!("创建上传临时文件失败：{e}"))?;
        Ok(Box::new(QuarkUpload {
            client,
            parent_fid,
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
        let parent_fid = client.resolve_dir(&parent)?;
        let body = json!({
            "dir_init_lock": false,
            "dir_path": "",
            "file_name": name,
            "pdir_fid": parent_fid,
        });
        let result = client.request("POST", "/file", &[], Some(&body));
        if let Err(e) = result {
            if e.contains("同名") || e.contains("冲突") || e.contains("exist") {
                return Err(format!("目录已存在：{name}"));
            }
            return Err(e);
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
        let fid = item
            .get("fid")
            .and_then(Value::as_str)
            .ok_or_else(|| "夸克网盘条目缺少 fid".to_string())?
            .to_string();
        client.request(
            "POST",
            "/file/delete",
            &[],
            Some(&json!({ "action_type": 1, "exclude_fids": [], "filelist": [fid] })),
        )?;
        client.invalidate_written(&norm);
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let client = self.client()?;
        let from_norm = normalize(from);
        let to_norm = normalize(to);
        // 只失效 from/to 所在目录的列表缓存（保证解析到最新条目），保留其它文件的直链缓存。
        client.invalidate_dir(&parent_of(&from_norm).0);
        client.invalidate_dir(&parent_of(&to_norm).0);
        let item = client.resolve_item(&from_norm)?;
        let fid = item
            .get("fid")
            .and_then(Value::as_str)
            .ok_or_else(|| "夸克网盘条目缺少 fid".to_string())?
            .to_string();
        let (_parent, new_name) = parent_of(&to_norm);
        if new_name.is_empty() {
            return Err("目标名称不能为空".to_string());
        }
        if from_norm == to_norm {
            return Ok(());
        }
        // 夸克对同名重命名会自动改名（如 `.fscindex(1)`）而不是覆盖；覆盖式保存索引时
        // 先把旧目标改名到临时名 → 源改成目标名 → 删旧；源改名失败则恢复旧目标名。
        let existing_fid = client
            .resolve_item(&to_norm)
            .ok()
            .and_then(|v| v.get("fid").and_then(Value::as_str).map(str::to_string))
            .filter(|f| f != &fid);
        let mut staged: Option<String> = None;
        if let Some(old_fid) = existing_fid {
            let tmp_name = format!(".fsc-old-{}.tmp", rand::random::<u64>());
            client.request(
                "POST",
                "/file/rename",
                &[],
                Some(&json!({ "fid": old_fid, "file_name": tmp_name })),
            )?;
            staged = Some(old_fid);
        }
        let result = client.request(
            "POST",
            "/file/rename",
            &[],
            Some(&json!({ "fid": fid, "file_name": new_name })),
        );
        match result {
            Ok(_) => {
                if let Some(old_fid) = staged {
                    let _ = client.request(
                        "POST",
                        "/file/delete",
                        &[],
                        Some(&json!({ "action_type": 1, "exclude_fids": [], "filelist": [old_fid] })),
                    );
                }
                client.invalidate_written(&from_norm);
                client.invalidate_written(&to_norm);
                Ok(())
            }
            Err(e) => {
                if let Some(old_fid) = staged {
                    let _ = client.request(
                        "POST",
                        "/file/rename",
                        &[],
                        Some(&json!({ "fid": old_fid, "file_name": new_name })),
                    );
                }
                client.invalidate_written(&from_norm);
                client.invalidate_written(&to_norm);
                Err(e)
            }
        }
    }

    fn quota(&self) -> Result<QuotaResult, String> {
        let client = self.client()?;
        let value = client.request(
            "GET",
            "/member",
            &[
                ("fetch_subscribe", "false".to_string()),
                ("_ch", "home".to_string()),
                ("fetch_identity", "false".to_string()),
            ],
            None,
        )?;
        Ok(QuotaResult {
            used: value
                .pointer("/data/use_capacity")
                .and_then(Value::as_u64),
            total: value
                .pointer("/data/total_capacity")
                .and_then(Value::as_u64),
        })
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
        let connected_reply = |uid: String, cookie: String| -> Result<Value, String> {
            let reply = fsc_plugin::AuthReply {
                status: "connected".to_string(),
                message: None,
                image: None,
                account: Some(fsc_plugin::AccountSpec {
                    url: format!("quark://{uid}"),
                    username: uid,
                    password: cookie,
                    extra: String::new(),
                }),
                login_name: None,
                webview: None,
            };
            serde_json::to_value(reply).map_err(|e| e.to_string())
        };
        let pending_reply = |image: Option<String>, message: &str| -> Result<Value, String> {
            let reply = fsc_plugin::AuthReply {
                status: if image.is_some() { "pending".to_string() } else { "pending".to_string() },
                message: Some(message.to_string()),
                image,
                ..Default::default()
            };
            serde_json::to_value(reply).map_err(|e| e.to_string())
        };
        let captcha_reply = |this: &Self, op_name: &str| -> Result<Value, String> {
            *this.retry.lock().unwrap() = Some((op_name.to_string(), params.clone()));
            *this.webview_mode.lock().unwrap() = "captcha".to_string();
            let reply = fsc_plugin::AuthReply {
                status: "need_webview".to_string(),
                message: Some("需要完成夸克安全验证…".to_string()),
                webview: Some(fsc_plugin::WebviewRequest {
                    title: "夸克网盘安全验证".to_string(),
                    url: QUARK_CAPTCHA_PAGE.to_string(),
                    width: Some(420.0),
                    height: Some(140.0),
                    init_script: Some(QUARK_CAPTCHA_SCRIPT.to_string()),
                    cookies_in: Vec::new(),
                    extract_cookies: None,
                    success_url_prefix: Some(QUARK_CAPTCHA_OK.to_string()),
                    cancel_url_prefix: Some(QUARK_CAPTCHA_CANCEL.to_string()),
                    success_cookie_names: Vec::new(),
                    success_on_cookie_change: false,
                }),
                ..Default::default()
            };
            serde_json::to_value(reply).map_err(|e| e.to_string())
        };
        match op {
            "sms_send" => {
                let phone = str_param("phone");
                if op == "sms_send" && phone.is_empty() {
                    return Err("请先输入手机号".to_string());
                }
                let result = {
                    let mut guard = self.login.lock().unwrap();
                    let reuse = matches!(
                        guard.as_ref(),
                        Some((kind, session)) if *kind == "sms" && session.age().as_secs() <= 600
                    );
                    if !reuse {
                        *guard = Some(("sms", login::LoginSession::start()?));
                    }
                    let (_, session) = guard.as_mut().unwrap();
                    session.sms_send(&phone)?
                };
                match result.get("status").and_then(Value::as_str).unwrap_or("") {
                    "ok" => {
                        let reply = fsc_plugin::AuthReply {
                            status: "sent".to_string(),
                            message: result
                                .get("message")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .or_else(|| Some("验证码已发送，请查收短信".to_string())),
                            ..Default::default()
                        };
                        serde_json::to_value(reply).map_err(|e| e.to_string())
                    }
                    "captcha" => captcha_reply(self, "sms_send"),
                    _ => Err(result
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("发送验证码失败")
                        .to_string()),
                }
            }
            "sms_login" => {
                let phone = str_param("phone");
                let code = str_param("code");
                let result = {
                    let mut guard = self.login.lock().unwrap();
                    let Some((kind, session)) = guard.as_mut() else {
                        return Err("请先点击「获取验证码」".to_string());
                    };
                    if *kind != "sms" {
                        return Err("请先点击「获取验证码」".to_string());
                    }
                    let r = session.sms_login(&phone, &code)?;
                    if r.get("status").and_then(Value::as_str) == Some("cookies") {
                        *guard = None;
                    }
                    r
                };
                if result.get("status").and_then(Value::as_str) == Some("cookies") {
                    let uid = result.get("uid").and_then(Value::as_str).unwrap_or("").to_string();
                    let cookie = result.get("cookie").and_then(Value::as_str).unwrap_or("").to_string();
                    connected_reply(uid, cookie)
                } else {
                    Err(result
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("登录失败")
                        .to_string())
                }
            }
            "qr_start" | "wechat_start" => {
                let wechat = op == "wechat_start" || str_param("kind") == "wechat";
                let mut session = if wechat {
                    login::LoginSession::bare()
                } else {
                    login::LoginSession::bare()
                };
                let image = if wechat {
                    session.wechat_start()?
                } else {
                    session.qr_start()?
                };
                *self.login.lock().unwrap() = Some((if wechat { "wechat" } else { "qr" }, session));
                let msg = if wechat {
                    "请使用微信扫码并在手机上确认…"
                } else {
                    "请用夸克 App 扫码并在手机上确认…"
                };
                pending_reply(Some(image), msg)
            }
            "qr_poll" | "wechat_poll" => {
                let wechat = op == "wechat_poll" || str_param("kind") == "wechat";
                let result = {
                    let mut guard = self.login.lock().unwrap();
                    let Some((kind, session)) = guard.as_mut() else {
                        let reply = fsc_plugin::AuthReply {
                            status: "expired".to_string(),
                            message: Some("二维码会话已失效，请重新获取".to_string()),
                            ..Default::default()
                        };
                        return serde_json::to_value(reply).map_err(|e| e.to_string());
                    };
                    if *kind != (if wechat { "wechat" } else { "qr" }) {
                        let reply = fsc_plugin::AuthReply {
                            status: "expired".to_string(),
                            message: Some("二维码会话已失效，请重新获取".to_string()),
                            ..Default::default()
                        };
                        return serde_json::to_value(reply).map_err(|e| e.to_string());
                    }
                    let r = if wechat { session.wechat_poll()? } else { session.qr_poll()? };
                    let st = r.get("status").and_then(Value::as_str).unwrap_or("").to_string();
                    if st == "confirmed" || st == "expired" {
                        *guard = None;
                    }
                    r
                };
                match result.get("status").and_then(Value::as_str).unwrap_or("") {
                    "confirmed" => {
                        let uid = result.get("uid").and_then(Value::as_str).unwrap_or("").to_string();
                        let cookie = result.get("cookie").and_then(Value::as_str).unwrap_or("").to_string();
                        connected_reply(uid, cookie)
                    }
                    "expired" => {
                        let reply = fsc_plugin::AuthReply {
                            status: "expired".to_string(),
                            message: result
                                .get("message")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .or_else(|| Some("二维码已过期，请重新获取".to_string())),
                            ..Default::default()
                        };
                        serde_json::to_value(reply).map_err(|e| e.to_string())
                    }
                    _ => {
                        let reply = fsc_plugin::AuthReply {
                            status: "pending".to_string(),
                            message: result
                                .get("message")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .or_else(|| Some("请扫码并在手机上确认…".to_string())),
                            ..Default::default()
                        };
                        serde_json::to_value(reply).map_err(|e| e.to_string())
                    }
                }
            }
            fsc_plugin::auth_op::WEBVIEW_LOGIN => {
                *self.webview_mode.lock().unwrap() = "login".to_string();
                let reply = fsc_plugin::AuthReply {
                    status: "need_webview".to_string(),
                    webview: Some(fsc_plugin::WebviewRequest {
                        title: "夸克网盘登录".to_string(),
                        url: QUARK_HOME_PAGE.to_string(),
                        width: Some(1080.0),
                        height: Some(760.0),
                        init_script: None,
                        cookies_in: Vec::new(),
                        extract_cookies: Some(fsc_plugin::ExtractCookies {
                            domains: vec!["quark.cn".to_string()],
                            names: Vec::new(),
                        }),
                        success_url_prefix: None,
                        cancel_url_prefix: None,
                        success_cookie_names: vec!["__pus".to_string(), "__puus".to_string()],
                        success_on_cookie_change: false,
                    }),
                    ..Default::default()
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
                        let param = outcome
                            .url
                            .split_once("param=")
                            .map(|(_, rest)| rest.split('&').next().unwrap_or(rest))
                            .map(|s| String::from_utf8_lossy(&percent_decode(s)).into_owned())
                            .unwrap_or_default();
                        if param.trim().is_empty() {
                            return Err("未取得安全验证结果，请重试".to_string());
                        }
                        let (rop, _rparams) = self
                            .retry
                            .lock()
                            .unwrap()
                            .take()
                            .ok_or("没有待重试的登录操作")?;
                        if rop != "sms_send" {
                            return Err("不支持的验证重试操作".to_string());
                        }
                        let result = {
                            let mut guard = self.login.lock().unwrap();
                            let Some((kind, session)) = guard.as_mut() else {
                                return Err("短信登录会话已失效，请重新获取验证码".to_string());
                            };
                            if *kind != "sms" {
                                return Err("短信登录会话已失效，请重新获取验证码".to_string());
                            }
                            session.sms_send_with_captcha(&param)?
                        };
                        match result.get("status").and_then(Value::as_str).unwrap_or("") {
                            "ok" => {
                                let reply = fsc_plugin::AuthReply {
                                    status: "sent".to_string(),
                                    message: result
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                        .or_else(|| Some("验证码已发送，请查收短信".to_string())),
                                    ..Default::default()
                                };
                                serde_json::to_value(reply).map_err(|e| e.to_string())
                            }
                            "captcha" => {
                                Err("仍触发夸克官方安全验证，请改用网页登录".to_string())
                            }
                            _ => Err(result
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("发送验证码失败")
                                .to_string()),
                        }
                    }
                    _ => {
                        let mut map: std::collections::BTreeMap<String, String> =
                            std::collections::BTreeMap::new();
                        for c in &outcome.cookies {
                            if !c.name.is_empty() && !c.value.is_empty() {
                                map.insert(c.name.clone(), c.value.clone());
                            }
                        }
                        let pus = map.get("__pus").cloned().unwrap_or_default();
                        let puus = map.get("__puus").cloned().unwrap_or_default();
                        if pus.is_empty() || puus.is_empty() {
                            return Err("未取得夸克网盘登录 Cookie，请重试".to_string());
                        }
                        let uid = map
                            .get("__uid")
                            .cloned()
                            .or_else(|| map.get("__kps").cloned())
                            .unwrap_or_default();
                        if uid.is_empty() {
                            return Err("未取得夸克账号标识，请重试".to_string());
                        }
                        // 把包含 __uid 在内的全部返回 Cookie 拼成会话 Cookie
                        let cookie = map
                            .iter()
                            .map(|(k, v)| format!("{k}={v}"))
                            .collect::<Vec<_>>()
                            .join("; ");
                        connected_reply(uid, cookie)
                    }
                }
            }
            other => Err(format!("不支持的夸克网盘认证操作：{other}")),
        }
    }
}
