//! 蓝奏云插件（非官方接口，Cookie 登录）：目录/文件管理 + multipart 上传 + 分享页直链下载。
//! 蓝奏要求上传文件带允许的后缀：插件内部把应用路径 `名字` 映射成蓝奏端 `名字.txt`（虚拟名映射）。

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fsc_plugin::{
    capability, Backend, Entry, EntryKind, QuotaResult, ReadError, Upload, UploadControl,
};
use regex::Regex;
use serde_json::Value;

const BASE: &str = "https://pc.woozooo.com";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const LINK_TTL: Duration = Duration::from_secs(600);
/// 目录文件列表缓存：缩略图/批量读取时同一目录会反复 resolve_file，避免每次都重新拉整页列表。
const LIST_TTL: Duration = Duration::from_secs(120);
/// 目录（子文件夹）列表缓存时间：比文件列表短，写操作与按目录失效都会清掉。
const FOLDER_LIST_TTL: Duration = Duration::from_secs(30);

type Agent = ureq::Agent;

fn make_agent(redirects: u32) -> Agent {
    let mut b = ureq::AgentBuilder::new()
        .redirects(redirects)
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(120))
        .timeout_write(Duration::from_secs(120));
    #[cfg(feature = "tls-native")]
    {
        if let Ok(tls) = native_tls::TlsConnector::new() {
            b = b.tls_connector(Arc::new(tls));
        }
    }
    b.build()
}

struct Resp {
    status: u16,
    location: Option<String>,
    body: Vec<u8>,
    total_size: Option<u64>,
}

fn send_once<K: AsRef<str>, V: AsRef<str>>(
    agent: &Agent,
    method: &str,
    url: &str,
    headers: &[(K, V)],
    body: Option<&[u8]>,
) -> Result<Resp, String> {
    let mut req = agent.request(method, url);
    for (k, v) in headers {
        req = req.set(k.as_ref(), v.as_ref());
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
    let location = resp.header("location").map(str::to_string);
    let mut total_size = None;
    if let Some(cr) = resp.header("content-range") {
        if let Some((_, total)) = cr.rsplit_once('/') {
            total_size = total.trim().parse::<u64>().ok();
        }
    }
    if total_size.is_none() && (status == 200 || method == "HEAD") {
        if let Some(cl) = resp.header("content-length") {
            total_size = cl.trim().parse::<u64>().ok();
        }
    }
    let mut buf = Vec::new();
    resp.into_reader()
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取应答失败：{e}"))?;
    Ok(Resp {
        status,
        location,
        body: buf,
        total_size,
    })
}

fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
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

/// 蓝奏云允许上传的后缀全表（用于把蓝奏端实际文件名还原成应用内的虚拟名）。
const ALLOWED_EXTS: &[&str] = &[
    "doc", "docx", "zip", "rar", "apk", "txt", "exe", "7z", "e", "z", "ct", "ke", "cetrainer",
    "db", "tar", "pdf", "w3x", "epub", "mobi", "azw", "azw3", "osk", "osz", "xpa", "cpk", "lua",
    "jar", "dmg", "ppt", "pptx", "xls", "xlsx", "mp3", "ipa", "iso", "img", "gho", "ttf", "ttc",
    "txf", "dwg", "bat", "imazingapp", "dll", "crx", "xapk", "conf", "deb", "rp", "rpm", "rplib",
    "mobileconfig", "appimage", "lolgezi", "flac", "cad", "hwt", "accdb", "ce", "xmind", "enc",
    "bds", "bdi", "ssf", "it", "pkg", "cfg", "mp4", "avi", "png", "jpeg", "jpg", "gif", "webp",
    "brushset",
];

/// 加密文件上传时随机挑一个常见且稳定的允许后缀（避免只依赖 txt 被整体踢出白名单）。
const COMMON_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "pdf", "docx", "xlsx", "pptx", "zip", "rar", "7z", "mp3",
    "mp4", "txt",
];

fn strip_allowed_ext(name: &str) -> &str {
    if let Some((base, ext)) = name.rsplit_once('.') {
        if !base.is_empty() && ALLOWED_EXTS.iter().any(|e| e.eq_ignore_ascii_case(ext)) {
            return base;
        }
    }
    name
}

/// 名称是否已带蓝奏云允许的上传后缀。
fn has_allowed_ext(name: &str) -> bool {
    match name.rsplit_once('.') {
        Some((base, ext)) => {
            !base.is_empty() && ALLOWED_EXTS.iter().any(|e| e.eq_ignore_ascii_case(ext))
        }
        None => false,
    }
}

/// 蓝奏云会把过长的文件名截断成「前 10 位..._lan.扩展名」（例如大文件上传后
/// `13361184c78c82ecf459e54ab3a0e604.gif` 变成 `13361184c7..._lan.gif`）。
/// 应用索引里记的是完整虚拟名，这里兼容匹配：先精确，再按截断前缀匹配。
fn lanzou_name_matches(actual: &str, wanted: &str) -> bool {
    let base = strip_allowed_ext(actual);
    if actual == wanted || base == wanted {
        return true;
    }
    if let Some((prefix, _)) = base.split_once("...") {
        if prefix.len() >= 8 && wanted.starts_with(prefix) {
            return true;
        }
    }
    false
}

/// 蓝奏分享域名经常轮换/风控：既会换子域前缀（wwa/wwb/zzz/zzzoo…），也会换主域
/// （lanzouq.com / lanzoui.com / lanzoux.com / lanzouw.com / lanzout.com / lanzouv.com / lanzouy.com）。
/// 这里生成「原域名 + 同主域其它前缀 + 其它主域同前缀 + 其它主域常见前缀」的候选列表，依次尝试。
fn lanzou_host_candidates(base: &str) -> Vec<String> {
    const LANZOU_MAINS: &[&str] = &[
        "lanzouq.com",
        "lanzoui.com",
        "lanzout.com",
        "lanzouv.com",
        "lanzouw.com",
        "lanzouy.com",
        "lanzoux.com",
    ];
    const PREFIXES: &[&str] = &["wwa", "wwb", "wwi", "wwj", "www", "zzz", "zzzoo"];
    let trimmed = base.trim().trim_end_matches('/');
    let (scheme, rest) = trimmed.split_once("://").unwrap_or(("https", trimmed));
    let host = rest.split('/').next().unwrap_or(rest);
    let labels: Vec<&str> = host.split('.').collect();
    let (cur_prefix, cur_main) = if labels.len() >= 3 {
        (labels[0], labels[1..].join("."))
    } else {
        ("", host.to_string())
    };
    let is_lanzou = LANZOU_MAINS.iter().any(|m| *m == cur_main);
    let mains: Vec<String> = if is_lanzou {
        let mut v = vec![cur_main.clone()];
        for m in LANZOU_MAINS {
            if *m != cur_main {
                v.push((*m).to_string());
            }
        }
        v
    } else {
        vec![cur_main.clone()]
    };
    let prefixes: Vec<String> = if cur_prefix.is_empty() {
        PREFIXES.iter().map(|p| (*p).to_string()).collect()
    } else {
        let mut v = vec![cur_prefix.to_string()];
        for p in PREFIXES {
            if *p != cur_prefix {
                v.push((*p).to_string());
            }
        }
        v
    };
    let mut out: Vec<String> = Vec::new();
    let mut push = |host: String| {
        let cand = format!("{scheme}://{host}");
        if !out.contains(&cand) {
            out.push(cand);
        }
    };
    // 1) 原域名
    push(host.to_string());
    // 2) 同主域换前缀
    if !cur_prefix.is_empty() {
        for p in &prefixes[1..] {
            push(format!("{p}.{cur_main}"));
        }
    }
    // 3) 同前缀换主域（以及其它主域的常见前缀兜底）
    if is_lanzou {
        for main in &mains[1..] {
            if !cur_prefix.is_empty() {
                push(format!("{cur_prefix}.{main}"));
            }
            for p in ["wwa", "www"] {
                push(format!("{p}.{main}"));
            }
        }
    }
    out
}

fn pick_upload_name(virtual_name: &str) -> String {
    use rand::Rng;
    let idx = rand::thread_rng().gen_range(0..COMMON_EXTS.len());
    format!("{virtual_name}.{}", COMMON_EXTS[idx])
}

/// acw_sc__v2 JS 挑战算法（不依赖浏览器）。
fn calc_acw(body: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(body);
    if !text.contains("acw_sc__v2") && !text.contains("arg1") {
        return None;
    }
    let re = Regex::new(r"var\s+arg1\s*=\s*'([0-9A-Fa-f]+)'").ok()?;
    let arg1 = re.captures(&text)?.get(1)?.as_str();
    if arg1.len() != 40 {
        return None;
    }
    let box_idx: [usize; 40] = [
        6, 28, 34, 31, 33, 18, 30, 23, 9, 8, 19, 38, 17, 24, 0, 5, 32, 21, 10, 22, 25, 14, 15,
        3, 16, 27, 13, 35, 2, 29, 11, 26, 4, 36, 1, 39, 37, 7, 20, 12,
    ];
    let chars: Vec<u8> = arg1.bytes().collect();
    let mut unboxed = vec![0u8; 40];
    for (i, j) in box_idx.iter().enumerate() {
        unboxed[*j] = chars[i];
    }
    let unboxed = String::from_utf8(unboxed).ok()?;
    let a = hex_decode(&unboxed)?;
    let mask = hex_decode("3000176000856006061501533003690027800375")?;
    let out: Vec<u8> = a.iter().zip(mask.iter()).map(|(x, y)| x ^ y).collect();
    Some(out.iter().map(|b| format!("{b:02x}")).collect())
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok())
        .collect()
}

#[derive(Clone, Debug)]
struct LzItem {
    id: String,
    name: String,
    size: u64,
}

#[derive(Clone)]
struct LinkInfo {
    url: String,
    size: u64,
    at: Instant,
    dom: String,
}

pub struct LanzouClient {
    agent: Agent,
    strict: Agent,
    ylogin: String,
    phpdisk_info: String,
    folders: Mutex<HashMap<String, String>>,
    files: Mutex<HashMap<String, LzItem>>,
    /// folder_id → (缓存时间, 文件列表)
    file_lists: Mutex<HashMap<String, (Instant, Vec<LzItem>)>>,
    /// folder_id → (缓存时间, 子文件夹列表)
    folder_lists: Mutex<HashMap<String, (Instant, Vec<LzItem>)>>,
    links: Mutex<HashMap<String, LinkInfo>>,
}

impl LanzouClient {
    fn new(ylogin: &str, phpdisk_info: &str) -> Self {
        Self {
            agent: make_agent(5),
            strict: make_agent(0),
            ylogin: ylogin.to_string(),
            phpdisk_info: phpdisk_info.to_string(),
            folders: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
            file_lists: Mutex::new(HashMap::new()),
            folder_lists: Mutex::new(HashMap::new()),
            links: Mutex::new(HashMap::new()),
        }
    }

    fn cookie(&self, extra: &str) -> String {
        let mut c = format!("ylogin={}; phpdisk_info={}", self.ylogin, self.phpdisk_info);
        if !extra.is_empty() {
            c.push_str("; ");
            c.push_str(extra);
        }
        c
    }

    /// 带 acw_sc__v2 挑战处理的请求。
    fn request(
        &self,
        strict: bool,
        method: &str,
        url: &str,
        form: Option<&[(&str, &str)]>,
        extra_cookie: &str,
        extra_headers: &[(&str, &str)],
    ) -> Result<Resp, String> {
        let mut acw = String::new();
        for _ in 0..4 {
            let mut headers = vec![
                ("User-Agent".to_string(), UA.to_string()),
                ("Accept-Language".to_string(), "zh-CN,zh;q=0.9".to_string()),
            ];
            let mut cookie = self.cookie(extra_cookie);
            if !acw.is_empty() {
                cookie.push_str("; acw_sc__v2=");
                cookie.push_str(&acw);
            }
            headers.push(("Cookie".to_string(), cookie));
            for (k, v) in extra_headers {
                headers.push((k.to_string(), v.to_string()));
            }
            let body = form.map(|p| form_encode(p).into_bytes());
            if body.is_some() {
                headers.push((
                    "Content-Type".to_string(),
                    "application/x-www-form-urlencoded; charset=UTF-8".to_string(),
                ));
            }
            let agent = if strict { &self.strict } else { &self.agent };
            let resp = send_once(agent, method, url, &headers, body.as_deref())?;
            if let Some(v) = calc_acw(&resp.body) {
                acw = v;
                continue;
            }
            return Ok(resp);
        }
        Err("蓝奏云 acw_sc__v2 验证失败".to_string())
    }

    fn api(&self, pairs: &[(&str, &str)]) -> Result<Value, String> {
        let url = format!("{BASE}/doupload.php?uid={}", enc(&self.ylogin));
        let resp = self.request(
            false,
            "POST",
            &url,
            Some(pairs),
            "",
            &[("Referer", "https://pc.woozooo.com/mydisk.php"), ("X-Requested-With", "XMLHttpRequest")],
        )?;
        let v: Value = serde_json::from_slice(&resp.body)
            .map_err(|e| format!("蓝奏云应答解析失败：{e}"))?;
        let zt = v.get("zt").and_then(|x| x.as_i64()).unwrap_or(-1);
        if zt == 9 {
            return Err("蓝奏云登录已失效，请重新网页登录".to_string());
        }
        if !matches!(zt, 1 | 2 | 4) {
            let info = v
                .get("inf")
                .or_else(|| v.get("info"))
                .and_then(|x| x.as_str())
                .unwrap_or("操作失败");
            return Err(format!("蓝奏云拒绝操作：{info}"));
        }
        Ok(v)
    }

    fn parse_item(v: &Value, is_dir: bool) -> Option<LzItem> {
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let id = if is_dir { s("fol_id") } else { s("id") };
        let name = if is_dir {
            s("name")
        } else {
            let a = s("name_all");
            if a.is_empty() { s("name") } else { a }
        };
        if id.is_empty() || name.is_empty() {
            return None;
        }
        let size = if is_dir { 0 } else { parse_size(&s("size")) };
        Some(LzItem {
            id,
            name,
            size,
        })
    }

    fn list_folders(&self, folder_id: &str) -> Result<Vec<LzItem>, String> {
        if let Some((at, items)) = self.folder_lists.lock().unwrap().get(folder_id) {
            if at.elapsed() < FOLDER_LIST_TTL {
                return Ok(items.clone());
            }
        }
        let v = self.api(&[("task", "47"), ("folder_id", folder_id)])?;
        let out: Vec<LzItem> = v
            .get("text")
            .and_then(|x| x.as_array())
            .map(|arr| arr.iter().filter_map(|i| Self::parse_item(i, true)).collect())
            .unwrap_or_default();
        self.folder_lists
            .lock()
            .unwrap()
            .insert(folder_id.to_string(), (Instant::now(), out.clone()));
        Ok(out)
    }

    fn list_files(&self, folder_id: &str) -> Result<Vec<LzItem>, String> {
        if let Some((at, items)) = self.file_lists.lock().unwrap().get(folder_id) {
            if at.elapsed() < LIST_TTL {
                return Ok(items.clone());
            }
        }
        let mut out = Vec::new();
        for pg in 1..=500u32 {
            let pgs = pg.to_string();
            let v = self.api(&[("task", "5"), ("folder_id", folder_id), ("pg", &pgs)])?;
            let arr = v.get("text").and_then(|x| x.as_array());
            let Some(arr) = arr else { break };
            if arr.is_empty() {
                break;
            }
            out.extend(arr.iter().filter_map(|i| Self::parse_item(i, false)));
        }
        self.file_lists
            .lock()
            .unwrap()
            .insert(folder_id.to_string(), (Instant::now(), out.clone()));
        Ok(out)
    }

    fn folder_id(&self, path: &str) -> Result<String, String> {
        let norm = normalize(path);
        if norm == "/" {
            return Ok("-1".to_string());
        }
        if let Some(id) = self.folders.lock().unwrap().get(&norm).cloned() {
            return Ok(id);
        }
        let mut parent = "-1".to_string();
        let mut acc = String::new();
        for part in norm.split('/').filter(|s| !s.is_empty()) {
            acc.push('/');
            acc.push_str(part);
            if let Some(id) = self.folders.lock().unwrap().get(&acc).cloned() {
                parent = id;
                continue;
            }
            let found = self
                .list_folders(&parent)?
                .into_iter()
                .find(|f| f.name == part);
            let Some(f) = found else {
                return Err(format!("找不到目录：{acc}"));
            };
            self.folders.lock().unwrap().insert(acc.clone(), f.id.clone());
            parent = f.id;
        }
        Ok(parent)
    }

    fn resolve_file(&self, path: &str) -> Result<(String, LzItem), String> {
        let norm = normalize(path);
        if let Some(hit) = self.files.lock().unwrap().get(&norm).cloned() {
            return Ok((norm, hit));
        }
        let (parent, name) = parent_of(&norm);
        let parent_id = self.folder_id(&parent)?;
        let files = self.list_files(&parent_id)?;
        // 优先精确匹配，其次兼容蓝奏云对超长文件名的截断（`xxxx..._lan.ext`）。
        let found = files
            .iter()
            .find(|f| f.name == name || strip_allowed_ext(&f.name) == name)
            .or_else(|| files.iter().find(|f| lanzou_name_matches(&f.name, &name)))
            .cloned()
            .ok_or_else(|| format!("找不到文件：{name}"))?;
        self.files
            .lock()
            .unwrap()
            .insert(norm.clone(), found.clone());
        Ok((norm, found))
    }

    fn find_folder_by_path(&self, path: &str) -> Result<Option<LzItem>, String> {
        let (parent, name) = parent_of(path);
        let parent_id = self.folder_id(&parent)?;
        Ok(self
            .list_folders(&parent_id)?
            .into_iter()
            .find(|f| f.name == name))
    }

    fn clear_caches(&self) {
        self.folders.lock().unwrap().clear();
        self.files.lock().unwrap().clear();
        self.file_lists.lock().unwrap().clear();
        self.folder_lists.lock().unwrap().clear();
        self.links.lock().unwrap().clear();
    }

    /// 只让某个目录的实际列表缓存失效（路径→目录 id 已知时），保留直链与其他目录缓存。
    fn invalidate_dir_cached(&self, path: &str) {
        let norm = normalize(path);
        let id = if norm == "/" {
            Some("-1".to_string())
        } else {
            self.folders.lock().unwrap().get(&norm).cloned()
        };
        if let Some(id) = id {
            self.file_lists.lock().unwrap().remove(&id);
            self.folder_lists.lock().unwrap().remove(&id);
        }
        let prefix = if norm == "/" { "/".to_string() } else { format!("{norm}/") };
        let direct = |k: &String| k.starts_with(&prefix) && !k[prefix.len()..].contains('/');
        self.files.lock().unwrap().retain(|k, _| !direct(k));
    }

    /// 上传/删除/改名后的窄失效：只清受影响目录的列表缓存与该路径（及其子树）的解析/直链缓存，
    /// 保留其它目录的列表与其他文件的直链缓存（缩略图/视频播放不受无关写入影响）。
    fn invalidate_written(&self, path: &str) {
        let norm = normalize(path);
        let (parent, _) = parent_of(&norm);
        let parent_id = if parent == "/" {
            Some("-1".to_string())
        } else {
            self.folders.lock().unwrap().get(&parent).cloned()
        };
        if let Some(id) = parent_id {
            self.file_lists.lock().unwrap().remove(&id);
            self.folder_lists.lock().unwrap().remove(&id);
        }
        let prefix = format!("{norm}/");
        let mut old_ids: Vec<String> = Vec::new();
        {
            let mut files = self.files.lock().unwrap();
            if let Some(old) = files.remove(&norm) {
                old_ids.push(old.id);
            }
            files.retain(|k, v| {
                if k.starts_with(&prefix) {
                    old_ids.push(v.id.clone());
                    false
                } else {
                    true
                }
            });
        }
        if let Some(id) = self.folders.lock().unwrap().get(&norm).cloned() {
            self.file_lists.lock().unwrap().remove(&id);
            self.folder_lists.lock().unwrap().remove(&id);
        }
        let subtree = |k: &String| k == &norm || k.starts_with(&prefix);
        self.folders.lock().unwrap().retain(|k, _| !subtree(k));
        if !old_ids.is_empty() {
            let mut links = self.links.lock().unwrap();
            for id in old_ids {
                links.remove(&id);
            }
        }
    }

    /// 分享页 → 下载内页 → downprocess → 最终直链 + 精确大小。
    /// 蓝奏偶发返回风控/不完整页面（内页结构无法识别），失败时稍等重试一次。
    fn resolve_link(&self, file_id: &str) -> Result<LinkInfo, String> {
        if let Some(hit) = self.links.lock().unwrap().get(file_id).cloned() {
            if hit.at.elapsed() < LINK_TTL {
                return Ok(hit);
            }
        }
        let mut last_err = String::new();
        for attempt in 0..2 {
            match self.resolve_link_once(file_id) {
                Ok(info) => {
                    self.links
                        .lock()
                        .unwrap()
                        .insert(file_id.to_string(), info.clone());
                    return Ok(info);
                }
                Err(e) => {
                    last_err = e;
                    if attempt == 0 {
                        std::thread::sleep(Duration::from_millis(400));
                    }
                }
            }
        }
        Err(last_err)
    }

    fn resolve_link_once(&self, file_id: &str) -> Result<LinkInfo, String> {
        let v = self.api(&[("task", "22"), ("file_id", file_id)])?;
        let info = v.get("info").ok_or("未取得蓝奏云分享信息")?;
        let str_of = |k: &str| info.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let base = str_of("is_newd").trim_end_matches('/').to_string();
        let f_id = str_of("f_id");
        if base.is_empty() || f_id.is_empty() {
            return Err("蓝奏云分享信息不完整（文件可能已被限制分享）".to_string());
        }
        // 分享页所在主域/子域也可能被风控：按候选域名依次尝试，拿到含 iframe 的分享页为止。
        let mut working_base = base.clone();
        let mut share_url = format!("{base}/{f_id}");
        let mut text = String::new();
        let mut share_err = String::new();
        for cand in lanzou_host_candidates(&base) {
            let url = format!("{cand}/{f_id}");
            match self.request(
                false,
                "GET",
                &url,
                None,
                "",
                &[("Referer", "https://pc.woozooo.com/mydisk.php")],
            ) {
                Ok(page) => {
                    let body = String::from_utf8_lossy(&page.body).to_string();
                    if body.contains("取消分享") || body.contains("文件不存在") {
                        return Err("蓝奏云分享已失效或文件不存在".to_string());
                    }
                    if page.status == 200 && body.contains("<iframe") {
                        text = body;
                        share_url = url;
                        working_base = cand;
                        break;
                    }
                    share_err = format!("HTTP {}，{} 字节", page.status, body.len());
                }
                Err(e) => {
                    share_err = e;
                }
            }
        }
        if text.is_empty() {
            return Err(if share_err.is_empty() {
                "蓝奏云分享页打开失败".to_string()
            } else {
                format!("蓝奏云分享页打开失败（{share_err}）")
            });
        }
        let iframe_re = Regex::new(r#"<iframe[^>]*src="([^"]+)""#).map_err(|e| e.to_string())?;
        let iframe = iframe_re
            .captures(&text)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .ok_or("蓝奏云分享页缺少下载内页地址")?;
        let inner_path = if iframe.starts_with("http") {
            iframe.clone()
        } else {
            format!("{base}{iframe}")
        };
        // 依次尝试候选域名：某个主域/子域被限流/风控返回 403 时自动换域。
        // 内页地址是绝对 URL 时域名已固定，只请求一次（以前会把同一个 URL 重复请求几十次）；
        // 单个候选网络出错只记录并继续下一个候选，不让第一个候选的错误直接终止整次解析。
        let mut inner_url = inner_path.clone();
        let mut inner = String::new();
        let candidates: Vec<(String, String)> = if iframe.starts_with("http") {
            vec![(String::new(), iframe.clone())]
        } else {
            lanzou_host_candidates(&base)
                .into_iter()
                .map(|cand| {
                    let url = format!("{cand}{iframe}");
                    (cand, url)
                })
                .collect()
        };
        let mut inner_err = String::new();
        for (cand, url) in candidates {
            let resp = match self.request(
                false,
                "GET",
                &url,
                None,
                "",
                &[("Referer", share_url.as_str())],
            ) {
                Ok(resp) => resp,
                Err(e) => {
                    inner_err = e;
                    continue;
                }
            };
            let body = String::from_utf8_lossy(&resp.body).to_string();
            if resp.status == 200
                && !body.trim().is_empty()
                && (body.contains("wp_sign") || body.contains("ajaxdata") || body.contains("/ajax"))
            {
                inner = body;
                inner_url = url;
                if !cand.is_empty() {
                    working_base = cand;
                }
                break;
            }
            inner_err = format!("HTTP {}，{} 字节", resp.status, body.len());
        }
        if inner.is_empty() {
            return Err(if inner_err.is_empty() {
                "蓝奏云下载内页结构无法识别".to_string()
            } else {
                format!("蓝奏云下载内页结构无法识别（{inner_err}）")
            });
        }

        let sign_re = Regex::new(r"var\s+wp_sign\s*=\s*'([^']*)'").map_err(|e| e.to_string())?;
        let ad_re = Regex::new(r"var\s+ajaxdata\s*=\s*'([^']*)'").map_err(|e| e.to_string())?;
        let ep_re = Regex::new(r"(/ajax[A-Za-z]*\.php\?file=\d+)").map_err(|e| e.to_string())?;
        let wp_sign = sign_re
            .captures(&inner)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string());
        let ajaxdata = ad_re
            .captures(&inner)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string());
        let endpoint = ep_re
            .captures(&inner)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string());
        let (wp_sign, ajaxdata, endpoint) = match (wp_sign, ajaxdata, endpoint) {
            (Some(a), Some(b), Some(c)) => (a, b, c),
            _ => return Err("蓝奏云下载内页结构无法识别".to_string()),
        };
        let kd_re = Regex::new(r"var\s+kdns\s*=\s*(\d+)").map_err(|e| e.to_string())?;
        let kd = kd_re
            .captures(&inner)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .unwrap_or_else(|| "1".to_string());
        let ajax_url = format!("{working_base}{endpoint}");
        let down_resp = self.request(
            false,
            "POST",
            &ajax_url,
            Some(&[
                ("action", "downprocess"),
                ("websignkey", ajaxdata.as_str()),
                ("signs", ajaxdata.as_str()),
                ("sign", wp_sign.as_str()),
                ("websign", ""),
                ("kd", kd.as_str()),
                ("ves", "1"),
            ]),
            "",
            &[("Referer", inner_url.as_str()), ("X-Requested-With", "XMLHttpRequest")],
        )?;
        let dv: Value = serde_json::from_slice(&down_resp.body)
            .map_err(|e| format!("蓝奏云直链应答解析失败：{e}"))?;
        let dom = dv.get("dom").and_then(|x| x.as_str()).unwrap_or("").trim_end_matches('/').to_string();
        let url_part = dv.get("url").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if dom.is_empty() || url_part.is_empty() {
            return Err("蓝奏云未返回下载直链参数".to_string());
        }
        // 下载页同样可能遇到某个子域 403：换域重试；单个候选网络出错不终止，继续下一个。
        let mut direct = String::new();
        let mut last_dl_err = String::new();
        for cand_dom in lanzou_host_candidates(&dom) {
            let dl_page = format!("{cand_dom}/file/{url_part}");
            let dl_resp = match self.request(
                true,
                "GET",
                &dl_page,
                None,
                "down_ip=1",
                &[("Referer", format!("{cand_dom}/").as_str()), ("Accept-Language", "zh-CN,zh;q=0.9")],
            ) {
                Ok(resp) => resp,
                Err(e) => {
                    last_dl_err = e;
                    continue;
                }
            };
            match dl_resp.location {
                Some(loc) if !loc.is_empty() => {
                    direct = loc;
                    break;
                }
                _ => {
                    let t = String::from_utf8_lossy(&dl_resp.body);
                    last_dl_err = format!(
                        "蓝奏云下载页未返回跳转（HTTP {}，{} 字节）",
                        dl_resp.status,
                        t.len()
                    );
                }
            }
        }
        if direct.is_empty() {
            return Err(if last_dl_err.is_empty() {
                "蓝奏云下载页未返回跳转".to_string()
            } else {
                last_dl_err
            });
        }
        // 用 HEAD 取精确大小；失败再退回 Range 0-0 看 Content-Range。
        let mut size = send_once(
            &self.agent,
            "HEAD",
            &direct,
            &[
                ("User-Agent".to_string(), UA.to_string()),
                ("Referer".to_string(), format!("{dom}/")),
            ],
            None,
        )
        .ok()
        .and_then(|r| r.total_size)
        .unwrap_or(0);
        if size == 0 {
            if let Ok(probe) = send_once(
                &self.agent,
                "GET",
                &direct,
                &[
                    ("User-Agent".to_string(), UA.to_string()),
                    ("Range".to_string(), "bytes=0-0".to_string()),
                    ("Referer".to_string(), format!("{dom}/")),
                ],
                None,
            ) {
                size = probe.total_size.unwrap_or(0);
            }
        }
        if size == 0 {
            size = self
                .files
                .lock()
                .unwrap()
                .values()
                .find(|f| f.id == file_id)
                .map(|f| f.size)
                .unwrap_or(0);
        }
        Ok(LinkInfo {
            url: direct,
            size,
            at: Instant::now(),
            dom,
        })
    }

    fn direct_range(&self, link: &LinkInfo, offset: u64, length: u32) -> Result<(u16, Vec<u8>), String> {
        if length == 0 {
            return Ok((206, Vec::new()));
        }
        let end = offset + length as u64 - 1;
        let headers = [
            ("User-Agent".to_string(), UA.to_string()),
            ("Range".to_string(), format!("bytes={offset}-{end}")),
            ("Referer".to_string(), format!("{}/", link.dom)),
        ];
        let mut last = String::new();
        for attempt in 0..2 {
            match send_once(&self.agent, "GET", &link.url, &headers, None) {
                Ok(resp) => return Ok((resp.status, resp.body)),
                Err(e) => {
                    last = e;
                    if attempt == 0 {
                        std::thread::sleep(Duration::from_millis(600));
                    }
                }
            }
        }
        Err(last)
    }

    fn download_full<F: FnMut(&[u8]) -> Result<(), String> + ?Sized>(
        &self,
        link: &LinkInfo,
        sink: &mut F,
    ) -> Result<(), ReadError> {
        let mut req = self.agent.get(&link.url);
        req = req
            .set("User-Agent", UA)
            .set("Referer", &format!("{}/", link.dom));
        let resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let _ = r;
                return Err(ReadError::Other(format!("下载失败：HTTP {code}")));
            }
            Err(ureq::Error::Transport(e)) => return Err(ReadError::Network(format!("网络错误：{e}"))),
        };
        if resp.status() != 200 {
            return Err(ReadError::Other(format!("下载失败：HTTP {}", resp.status())));
        }
        let mut reader = resp.into_reader();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf).map_err(|e| ReadError::Network(e.to_string()))?;
            if n == 0 {
                break;
            }
            sink(&buf[..n]).map_err(ReadError::Other)?;
        }
        Ok(())
    }
}

fn parse_size(s: &str) -> u64 {
    let re = Regex::new(r"(?i)([0-9.]+)\s*([BKMGT]?)").unwrap();
    let Some(c) = re.captures(s) else { return 0 };
    let n: f64 = c.get(1).and_then(|m| m.as_str().parse().ok()).unwrap_or(0.0);
    let unit = c.get(2).map(|m| m.as_str().to_uppercase()).unwrap_or_default();
    let mult = match unit.as_str() {
        "K" => 1024.0,
        "M" => 1024.0 * 1024.0,
        "G" => 1024.0 * 1024.0 * 1024.0,
        "T" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    (n * mult) as u64
}

#[derive(Default)]
pub struct LanzouBackend {
    client: Option<Arc<LanzouClient>>,
}

impl LanzouBackend {
    fn client(&self) -> Result<&Arc<LanzouClient>, String> {
        self.client.as_ref().ok_or_else(|| "还没有连接蓝奏云".to_string())
    }
}

impl Backend for LanzouBackend {
    fn name(&self) -> &str {
        "蓝奏"
    }

    fn refresh(&self) {
        if let Some(client) = &self.client {
            client.clear_caches();
        }
    }

    fn invalidate_dir(&self, path: &str) {
        if let Some(client) = &self.client {
            client.invalidate_dir_cached(path);
        }
    }

    /// 蓝奏云单个文件上限 100MiB：物理密文分片最大 100MiB（由宿主按此上限拆分）。
    /// 环境变量 `FSC_LANZOU_MAX_PART_MB` 可临时覆盖上限（仅用于小流量真实联调，例如设为 1 验证重分片搬运）。
    fn max_part_mb(&self) -> Option<u32> {
        if let Ok(raw) = std::env::var("FSC_LANZOU_MAX_PART_MB") {
            if let Ok(mb) = raw.trim().parse::<u32>() {
                if mb > 0 {
                    return Some(mb);
                }
            }
        }
        Some(100)
    }

    fn channel_id(&self) -> String {
        "lanzou".to_string()
    }

    fn auth_methods(&self) -> Vec<fsc_plugin::AuthMethod> {
        use fsc_plugin::{AuthField, AuthMethod};
        vec![
            AuthMethod::Form {
                title: Some("账号登录".to_string()),
                fields: vec![
                    AuthField {
                        key: "username".into(),
                        label: "蓝奏云账号".into(),
                        placeholder: Some("用户名 / 邮箱 / 手机号".into()),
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
        ]
        .iter()
        .map(|c| c.to_string())
        .collect()
    }

    fn connect(&mut self, _url: &str, username: &str, password: &str) -> Result<(), String> {
        if username.trim().is_empty() || password.trim().is_empty() {
            return Err("缺少蓝奏云 ylogin 或 phpdisk_info".to_string());
        }
        let client = Arc::new(LanzouClient::new(username.trim(), password.trim()));
        // 验证登录态：列根目录文件夹。
        client.list_folders("-1")?;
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
        if let Some(folder) = client.find_folder_by_path(&norm)? {
            return Ok(Entry {
                name: folder.name,
                kind: EntryKind::Dir,
                size: 0,
                mtime: 0,
            });
        }
        let (_, item) = client.resolve_file(&norm)?;
        let link = client.resolve_link(&item.id)?;
        let size = if link.size > 0 { link.size } else { item.size };
        Ok(Entry {
            name: parent_of(&norm).1,
            kind: EntryKind::File,
            size,
            mtime: 0,
        })
    }

    fn list(&self, path: &str) -> Result<Vec<Entry>, String> {
        let client = self.client()?;
        let id = client.folder_id(path)?;
        let base = normalize(path);
        let child_path = |name: &str| {
            if base == "/" {
                format!("/{name}")
            } else {
                format!("{base}/{name}")
            }
        };
        let mut out = Vec::new();
        for f in client.list_folders(&id)? {
            // 回填 路径→目录 id：随后进入该子目录/按路径解析不再重复列父目录
            client.folders.lock().unwrap().insert(child_path(&f.name), f.id.clone());
            out.push(Entry {
                name: f.name,
                kind: EntryKind::Dir,
                size: 0,
                mtime: 0,
            });
        }
        for f in client.list_files(&id)? {
            let bare = strip_allowed_ext(&f.name).to_string();
            // 回填 路径→文件条目：随后 stat/open_read/read_range 解析该文件不再重复列目录
            client.files.lock().unwrap().insert(child_path(&bare), f.clone());
            out.push(Entry {
                name: bare,
                kind: EntryKind::File,
                size: f.size,
                mtime: 0,
            });
        }
        Ok(out)
    }

    fn read_range(&self, path: &str, offset: u64, length: u32) -> Result<Vec<u8>, ReadError> {
        let client = self.client().map_err(ReadError::Other)?;
        let (_, item) = client.resolve_file(path).map_err(ReadError::Other)?;
        let mut link = client.resolve_link(&item.id).map_err(ReadError::Other)?;
        let mut status_and_body = client
            .direct_range(&link, offset, length)
            .map_err(ReadError::Network)?;
        if matches!(status_and_body.0, 403 | 404 | 410) {
            client.links.lock().unwrap().remove(&item.id);
            link = client.resolve_link(&item.id).map_err(ReadError::Other)?;
            status_and_body = client
                .direct_range(&link, offset, length)
                .map_err(ReadError::Network)?;
        }
        match status_and_body.0 {
            206 | 200 => {
                if offset > 0 && status_and_body.0 == 200 {
                    return Err(ReadError::NoRange);
                }
                let mut body = status_and_body.1;
                body.truncate(length as usize);
                Ok(body)
            }
            416 => Ok(Vec::new()),
            code => Err(ReadError::Other(format!("蓝奏云下载失败：HTTP {code}"))),
        }
    }

    fn read_all(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), ReadError> {
        let client = self.client().map_err(ReadError::Other)?;
        let (_, item) = client.resolve_file(path).map_err(ReadError::Other)?;
        let link = client.resolve_link(&item.id).map_err(ReadError::Other)?;
        client.download_full(&link, sink)
    }

    fn create(&self, path: &str, size: u64) -> Result<Box<dyn Upload>, String> {
        let client = self.client()?.clone();
        let (parent, name) = parent_of(path);
        let parent_id = client.folder_id(&parent)?;
        let up_name = pick_upload_name(&name);
        let temp = std::env::temp_dir().join(format!(
            "fsc-lanzou-upload-{}-{}.bin",
            std::process::id(),
            rand_suffix()
        ));
        let file = File::create(&temp).map_err(|e| format!("创建上传临时文件失败：{e}"))?;
        Ok(Box::new(LanzouUpload {
            client,
            parent_id,
            virtual_name: name,
            full_path: normalize(path),
            up_name,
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
        let parent_id = client.folder_id(&parent)?;
        if client.find_folder_by_path(path)?.is_some() {
            return Err(format!("目录已存在：{name}"));
        }
        let v = client.api(&[
            ("task", "2"),
            ("parent_id", parent_id.as_str()),
            ("folder_name", name.as_str()),
            ("folder_description", ""),
        ])?;
        if let Some(id) = v.get("text").and_then(|x| x.as_str()) {
            let norm = normalize(path);
            client
                .folders
                .lock()
                .unwrap()
                .insert(norm, id.to_string());
        }
        client.file_lists.lock().unwrap().remove(&parent_id);
        client.folder_lists.lock().unwrap().remove(&parent_id);
        Ok(())
    }

    fn remove(&self, path: &str) -> Result<(), String> {
        let client = self.client()?;
        let norm = normalize(path);
        if norm == "/" {
            return Err("不能删除根目录".to_string());
        }
        if let Some(folder) = client.find_folder_by_path(&norm)? {
            client.api(&[("task", "3"), ("folder_id", folder.id.as_str())])?;
            client.invalidate_written(&norm);
            return Ok(());
        }
        let (_, item) = client.resolve_file(&norm)?;
        client.api(&[("task", "6"), ("file_id", item.id.as_str())])?;
        client.invalidate_written(&norm);
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let client = self.client()?;
        let from_norm = normalize(from);
        let to_norm = normalize(to);
        let (from_parent, _) = parent_of(&from_norm);
        let (to_parent, to_name) = parent_of(&to_norm);
        if from_norm == "/" {
            return Err("不能重命名根目录".to_string());
        }
        if from_parent != to_parent {
            return Err("蓝奏云只支持同目录内重命名".to_string());
        }
        if to_name.trim().is_empty() {
            return Err("目标名称不能为空".to_string());
        }
        // 目录重命名：doupload.php task=4（免费账号可用，网页端「修改目录名」走的就是它）。
        if let Some(folder) = client.find_folder_by_path(&from_norm)? {
            if let Some(existing) = client.find_folder_by_path(&to_norm)? {
                if existing.id != folder.id {
                    return Err(format!("目录已存在：{to_name}"));
                }
            }
            client.api(&[
                ("task", "4"),
                ("folder_id", folder.id.as_str()),
                ("folder_name", to_name.as_str()),
                ("folder_description", ""),
            ])?;
            client.invalidate_written(&from_norm);
            client.invalidate_written(&to_norm);
            return Ok(());
        }
        // 文件重命名：doupload.php task=46（蓝奏云会员功能，普通账号会被拒绝）。
        // 物理名必须带允许后缀，这里给无后缀的目标虚拟名补一个随机允许后缀（与上传一致）。
        let (_, item) = client.resolve_file(&from_norm)?;
        let target_name = if has_allowed_ext(&to_name) {
            to_name
        } else {
            pick_upload_name(&to_name)
        };
        client
            .api(&[
                ("task", "46"),
                ("file_id", item.id.as_str()),
                ("file_name", target_name.as_str()),
                ("type", "2"),
            ])
            .map_err(|e| format!("重命名文件失败（蓝奏云重命名文件为会员功能）：{e}"))?;
        client.invalidate_written(&from_norm);
        client.invalidate_written(&to_norm);
        Ok(())
    }

    fn quota(&self) -> Result<QuotaResult, String> {
        Ok(QuotaResult {
            used: None,
            total: None,
        })
    }

    fn auth(&self, op: &str, params: Value) -> Result<Value, String> {
        let get_str = |key: &str| -> String {
            params
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let connected = |ylogin: String, info: String| -> Value {
            let reply = fsc_plugin::AuthReply {
                status: "connected".to_string(),
                message: None,
                image: None,
                login_name: None,
                webview: None,
                account: Some(fsc_plugin::AccountSpec {
                    url: format!("lanzou://{ylogin}"),
                    username: ylogin,
                    password: info,
                    extra: String::new(),
                }),
            };
            serde_json::to_value(reply).unwrap_or(Value::Null)
        };
        match op {
            fsc_plugin::auth_op::FORM_LOGIN => {
                let username = get_str("username");
                let password = params
                    .get("password")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let (ylogin, info) = login_with_account(&username, password)?;
                Ok(connected(ylogin, info))
            }
            fsc_plugin::auth_op::WEBVIEW_LOGIN => {
                // 网页登录：打开官方登录页，等 Cookie 里同时出现 ylogin 与 phpdisk_info 即算成功。
                let reply = fsc_plugin::AuthReply {
                    status: "need_webview".to_string(),
                    message: None,
                    image: None,
                    login_name: None,
                    account: None,
                    webview: Some(fsc_plugin::WebviewRequest {
                        title: "蓝奏云登录".to_string(),
                        url: "https://accounts.woozooo.com/accounts.php?action=login&ref=pc.woozooo.com"
                            .to_string(),
                        width: Some(520.0),
                        height: Some(720.0),
                        init_script: None,
                        cookies_in: Vec::new(),
                        extract_cookies: Some(fsc_plugin::ExtractCookies {
                            domains: vec!["woozooo.com".to_string()],
                            names: vec!["ylogin".to_string(), "phpdisk_info".to_string()],
                        }),
                        success_url_prefix: None,
                        cancel_url_prefix: None,
                        success_cookie_names: vec![
                            "ylogin".to_string(),
                            "phpdisk_info".to_string(),
                        ],
                        success_on_cookie_change: false,
                    }),
                };
                serde_json::to_value(reply).map_err(|e| e.to_string())
            }
            fsc_plugin::auth_op::WEBVIEW_RESULT => {
                let outcome: fsc_plugin::WebviewOutcome =
                    serde_json::from_value(params).map_err(|e| format!("登录窗口结果无效：{e}"))?;
                if outcome.cancelled {
                    return Err("已取消登录".to_string());
                }
                let pick = |name: &str| -> String {
                    outcome
                        .cookies
                        .iter()
                        .find(|c| c.name == name)
                        .map(|c| c.value.clone())
                        .unwrap_or_default()
                };
                let ylogin = pick("ylogin");
                let info = pick("phpdisk_info");
                if ylogin.is_empty() || info.is_empty() {
                    return Err("未检测到蓝奏云登录 Cookie，请重试".to_string());
                }
                Ok(connected(ylogin, info))
            }
            other => Err(format!("不支持的蓝奏云认证操作：{other}")),
        }
    }
}

use rand::RngCore;
fn rand_suffix() -> String {
    let mut b = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

struct LanzouUpload {
    client: Arc<LanzouClient>,
    parent_id: String,
    virtual_name: String,
    full_path: String,
    up_name: String,
    temp: PathBuf,
    file: Option<File>,
    written: u64,
    size: u64,
}

impl Write for LanzouUpload {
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

impl Drop for LanzouUpload {
    fn drop(&mut self) {
        // 未提交就被丢弃（取消、关闭句柄、finish 中途出错）：清掉临时文件，不留在 %TEMP%。
        let _ = std::fs::remove_file(&self.temp);
    }
}

impl Upload for LanzouUpload {
    fn finish(mut self: Box<Self>) -> Result<(), String> {
        let mut file = self.file.take().ok_or("上传已结束")?;
        file.flush().map_err(|e| e.to_string())?;
        drop(file);
        if self.written != self.size {
            return Err(format!(
                "上传字节数 {} 与声明大小 {} 不一致",
                self.written, self.size
            ));
        }

        let boundary = format!("----WebKitFormBoundary{}", rand_suffix());
        let mut head: Vec<u8> = Vec::with_capacity(1024);
        for (k, v) in [
            ("task", "1"),
            ("vie", "2"),
            ("ve", "2"),
            ("id", "WU_FILE_0"),
            ("name", self.up_name.as_str()),
            ("folder_id_bb_n", self.parent_id.as_str()),
        ] {
            head.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
        }
        head.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"upload_file\"; filename=\"{}\"\r\nContent-Type: application/octet-stream\r\n\r\n",
                self.up_name
            )
            .as_bytes(),
        );
        let tail = format!("\r\n--{boundary}--\r\n");
        // 临时文件直接流式读进请求体（按精确大小预留）：不再先 fs::read 一份再复制一份，
        // 峰值内存从约 2×分片降到约 1×分片（默认分片 100MiB 时省约 100MiB/任务）。
        let mut body: Vec<u8> =
            Vec::with_capacity(head.len() + self.size as usize + tail.len());
        body.extend_from_slice(&head);
        let copy_result = (|| -> Result<(), String> {
            let mut src =
                File::open(&self.temp).map_err(|e| format!("打开上传临时文件失败：{e}"))?;
            let copied = std::io::copy(&mut src, &mut body)
                .map_err(|e| format!("读取上传临时文件失败：{e}"))?;
            if copied != self.size {
                return Err(format!(
                    "上传临时文件大小 {copied} 与声明大小 {} 不一致",
                    self.size
                ));
            }
            Ok(())
        })();
        // 内容已在内存里：立刻删临时文件，后面网络失败也不会残留。
        let _ = std::fs::remove_file(&self.temp);
        copy_result?;
        body.extend_from_slice(tail.as_bytes());

        let headers = vec![
            ("User-Agent".to_string(), UA.to_string()),
            ("Cookie".to_string(), self.client.cookie("")),
            ("Referer".to_string(), "https://pc.woozooo.com/mydisk.php".to_string()),
            (
                "Content-Type".to_string(),
                format!("multipart/form-data; boundary={boundary}"),
            ),
        ];
        let resp = send_once(
            &self.client.agent,
            "POST",
            &format!("{BASE}/html5up.php"),
            &headers,
            Some(&body),
        )?;
        let v: Value = serde_json::from_slice(&resp.body)
            .map_err(|e| format!("蓝奏云上传应答解析失败：{e}"))?;
        if v.get("zt").and_then(|x| x.as_i64()) != Some(1) {
            let msg = v.get("inf").or_else(|| v.get("info")).and_then(|x| x.as_str()).unwrap_or("上传失败");
            return Err(format!("蓝奏云上传失败：{msg}"));
        }
        let new_id = v
            .get("text")
            .and_then(|x| x.as_array())
            .and_then(|a| a.first())
            .and_then(|i| i.get("id"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        // 同名覆盖：上传后删掉同目录同名旧文件，保证覆盖保存的索引只保留最新一份。
        if let Ok(files) = self.client.list_files(&self.parent_id) {
            for old in files
                .into_iter()
                .filter(|f| lanzou_name_matches(&f.name, &self.virtual_name) && f.id != new_id)
            {
                let _ = self.client.api(&[("task", "6"), ("file_id", old.id.as_str())]);
            }
        }
        self.client.invalidate_written(&self.full_path);
        Ok(())
    }

    fn finish_resumable(
        self: Box<Self>,
        _control: UploadControl,
    ) -> Result<(), String> {
        self.finish()
    }
}

/// 蓝奏云账号密码登录（官方网页登录接口 accounts.php?task=uselogin）：
/// 返回 `(ylogin, phpdisk_info)` 两个 Cookie，供后续连接使用。全程只访问官方域名。
struct LzJar {
    cookies: HashMap<String, String>,
}

impl LzJar {
    fn new() -> Self {
        Self {
            cookies: HashMap::new(),
        }
    }
    fn absorb(&mut self, resp: &ureq::Response) {
        for raw in resp.all("set-cookie") {
            if let Some(first) = raw.split(';').next() {
                if let Some((name, value)) = first.split_once('=') {
                    let name = name.trim();
                    if !name.is_empty() {
                        self.cookies
                            .insert(name.to_string(), value.trim().to_string());
                    }
                }
            }
        }
    }
    fn header(&self) -> String {
        self.cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
    fn req(
        &mut self,
        agent: &Agent,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
    ) -> Result<(u16, Option<String>, Vec<u8>), String> {
        let mut req = agent.request(method, url);
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let cookie = self.header();
        if !cookie.is_empty() {
            req = req.set("Cookie", &cookie);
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
        self.absorb(&resp);
        let status = resp.status();
        let location = resp.header("location").map(str::to_string);
        let mut buf = Vec::new();
        resp.into_reader()
            .read_to_end(&mut buf)
            .map_err(|e| format!("读取蓝奏云应答失败：{e}"))?;
        Ok((status, location, buf))
    }
}

pub fn login_with_account(username: &str, password: &str) -> Result<(String, String), String> {
    let username = username.trim();
    let password = password.trim();
    if username.is_empty() {
        return Err("请输入蓝奏云账号".to_string());
    }
    if password.is_empty() {
        return Err("请输入蓝奏云密码".to_string());
    }
    let agent = make_agent(0);
    let mut jar = LzJar::new();
    let login_url = "https://accounts.woozooo.com/accounts.php?action=login&ref=pc.woozooo.com";
    let ua = UA.to_string();
    let html_headers = vec![
        ("User-Agent".to_string(), ua.clone()),
        (
            "Accept".to_string(),
            "text/html,application/xhtml+xml,*/*;q=0.8".to_string(),
        ),
        ("Accept-Language".to_string(), "zh-CN,zh;q=0.9".to_string()),
    ];

    // 1) 打开登录页并处理 acw_sc__v2 JS 挑战
    let mut solved = false;
    for _ in 0..4 {
        let (status, _, body) = jar.req(&agent, "GET", login_url, &html_headers, None)?;
        if let Some(v) = calc_acw(&body) {
            jar.cookies.insert("acw_sc__v2".to_string(), v);
            continue;
        }
        if status >= 400 {
            return Err(format!("打开蓝奏云登录页失败：HTTP {status}"));
        }
        if !String::from_utf8_lossy(&body).contains("username") {
            return Err("蓝奏云登录页异常，请稍后重试或改用网页登录".to_string());
        }
        solved = true;
        break;
    }
    if !solved {
        return Err("蓝奏云登录页验证失败，请稍后重试或改用网页登录".to_string());
    }

    // 2) 提交账号密码
    let form = form_encode(&[
        ("task", "uselogin"),
        ("username", username),
        ("password", password),
        ("ref", "pc.woozooo.com"),
    ]);
    let post_headers = vec![
        ("User-Agent".to_string(), ua.clone()),
        (
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded; charset=UTF-8".to_string(),
        ),
        (
            "Accept".to_string(),
            "application/json, text/javascript, */*; q=0.01".to_string(),
        ),
        ("X-Requested-With".to_string(), "XMLHttpRequest".to_string()),
        ("Origin".to_string(), "https://accounts.woozooo.com".to_string()),
        ("Referer".to_string(), login_url.to_string()),
    ];
    let (status, _, body) = jar.req(
        &agent,
        "POST",
        "https://accounts.woozooo.com/accounts.php",
        &post_headers,
        Some(form.as_bytes()),
    )?;
    if status >= 400 {
        return Err(format!("蓝奏云登录失败：HTTP {status}"));
    }
    let v: Value = serde_json::from_slice(&body)
        .map_err(|_| "蓝奏云登录应答解析失败，可能触发了滑块验证，请改用网页登录".to_string())?;
    let zt = v
        .get("zt")
        .and_then(|x| x.as_i64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(0);
    if zt != 1 {
        let msg = v
            .get("msgs")
            .and_then(|x| x.as_str())
            .unwrap_or("账号或密码错误");
        return Err(msg.to_string());
    }
    let next = v
        .get("msgs")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();

    // 3) 跟随官方跳转（可能多级）把登录 Cookie 收齐
    let mut target = if next.is_empty() {
        "https://pc.woozooo.com/mydisk.php".to_string()
    } else if next.starts_with("http://") || next.starts_with("https://") {
        next
    } else if next.starts_with('/') {
        format!("https://accounts.woozooo.com{next}")
    } else {
        format!("https://accounts.woozooo.com/{next}")
    };
    let follow_headers = vec![
        ("User-Agent".to_string(), ua.clone()),
        (
            "Accept".to_string(),
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
        ),
        ("Referer".to_string(), login_url.to_string()),
    ];
    for _ in 0..8 {
        if jar.cookies.contains_key("phpdisk_info") && jar.cookies.contains_key("ylogin") {
            break;
        }
        let (st, loc, _) = jar.req(&agent, "GET", &target, &follow_headers, None)?;
        if (300..400).contains(&st) {
            if let Some(loc) = loc {
                target = if loc.starts_with("http://") || loc.starts_with("https://") {
                    loc
                } else if loc.starts_with('/') {
                    let host = target
                        .split("//")
                        .nth(1)
                        .and_then(|s| s.split('/').next())
                        .unwrap_or("pc.woozooo.com");
                    format!("https://{host}{loc}")
                } else {
                    format!("https://pc.woozooo.com/{loc}")
                };
                continue;
            }
        }
        if st >= 400 || target.contains("mydisk.php") {
            break;
        }
        target = "https://pc.woozooo.com/mydisk.php".to_string();
    }
    let ylogin = jar.cookies.get("ylogin").cloned().unwrap_or_default();
    let info = jar.cookies.get("phpdisk_info").cloned().unwrap_or_default();
    if ylogin.is_empty() || info.is_empty() {
        return Err("蓝奏云登录成功但未取到登录 Cookie，请改用网页登录".to_string());
    }
    Ok((ylogin, info))
}
