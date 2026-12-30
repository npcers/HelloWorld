// 测试用的最小 WebDAV 服务器：只监听 127.0.0.1，存储放在内存里。
#![allow(dead_code)]

use base64::Engine;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

pub const BASE: &str = "/dav";
const LAST_MODIFIED: &str = "Wed, 21 Oct 2015 07:28:00 GMT";

#[derive(Default)]
pub struct Store {
    pub files: BTreeMap<String, Vec<u8>>,
    pub dirs: BTreeSet<String>,
    /// 服务器故意忽略 Range：用来测不支持区间读取时的退化。
    pub ignore_range: bool,
    /// 下一次不带 Range 的整文件 GET 只发这么多字节就断开：用来测下载中途失败。
    pub cut_body: Option<usize>,
    /// 拒绝带 Content-Range 的 PUT：用来测分段上传退回整体上传。
    pub no_content_range: bool,
    /// 下一次带 Content-Range 的 PUT 收到这么多字节就断开（收到的部分照样写入）：用来测续传。
    pub cut_put: Option<usize>,
    /// 收到过多少次带 Content-Range 的 PUT。
    pub range_puts: usize,
    /// 要求 Basic 认证时的用户名与密码。
    pub auth: Option<(String, String)>,
    /// 前这么多次请求不应答直接断开：用来测弱网重试。
    pub flaky: u32,
}

impl Store {
    pub fn new() -> Self {
        let mut dirs = BTreeSet::new();
        dirs.insert("/".to_string());
        Self {
            files: BTreeMap::new(),
            dirs,
            ignore_range: false,
            cut_body: None,
            no_content_range: false,
            cut_put: None,
            range_puts: 0,
            auth: None,
            flaky: 0,
        }
    }

    pub fn put(&mut self, path: &str, data: &[u8]) {
        self.files.insert(path.to_string(), data.to_vec());
    }

    pub fn mkdir(&mut self, path: &str) {
        self.dirs.insert(path.to_string());
    }

    pub fn keys(&self) -> Vec<String> {
        self.files.keys().cloned().collect()
    }
}

pub struct Server {
    pub url: String,
    pub store: Arc<Mutex<Store>>,
    _handle: JoinHandle<()>,
}

impl Server {
    pub fn start(store: Store) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("监听本机端口");
        let port = listener.local_addr().expect("取端口").port();
        let store = Arc::new(Mutex::new(store));
        let shared = store.clone();
        let handle = std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                let shared = shared.clone();
                std::thread::spawn(move || {
                    let _ = serve(conn, &shared);
                });
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}{BASE}"),
            store,
            _handle: handle,
        }
    }
}

fn serve(mut conn: TcpStream, store: &Mutex<Store>) -> std::io::Result<()> {
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    // 分段上传中途断开：收到的这一截照样写进存储，然后不应答直接关连接。
    let cut = if method == "PUT" && headers.contains_key("content-range") {
        store.lock().unwrap().cut_put.take()
    } else {
        None
    };
    if let Some(cut) = cut {
        let mut part = vec![0u8; cut.min(len)];
        if !part.is_empty() {
            reader.read_exact(&mut part)?;
        }
        let _ = handle(&method, &target, &headers, &part, store);
        return Ok(());
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut body)?;
    }
    if store.lock().unwrap().flaky > 0 {
        store.lock().unwrap().flaky -= 1;
        return Ok(());
    }
    let response = handle(&method, &target, &headers, &body, store);
    conn.write_all(&response)?;
    conn.flush()
}

fn handle(
    method: &str,
    target: &str,
    headers: &HashMap<String, String>,
    body: &[u8],
    store: &Mutex<Store>,
) -> Vec<u8> {
    let mut store = store.lock().unwrap();
    if let Some((user, password)) = store.auth.clone() {
        let expected = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
        );
        if headers.get("authorization") != Some(&expected) {
            return respond(401, "Unauthorized", "text/plain", b"unauthorized".to_vec());
        }
    }
    let full = percent_decode(&path_of(target));
    let path = normalize(full.strip_prefix(BASE).unwrap_or(&full));
    let parent = |p: &str| -> String {
        match p.rfind('/') {
            Some(0) => "/".to_string(),
            Some(index) => p[..index].to_string(),
            None => "/".to_string(),
        }
    };
    let is_dir = store.dirs.contains(&path);
    let is_file = store.files.contains_key(&path);
    match method {
        "PROPFIND" => {
            // 像真服务器一样：文件路径带尾部斜杠是错误请求（InfiniCLOUD 等会返回 400）。
            if full.ends_with('/') && is_file && !is_dir {
                return respond(400, "Bad Request", "text/plain", b"bad request".to_vec());
            }
            // 目录路径不带尾部斜杠时 301 到带斜杠的地址。
            if is_dir && !full.ends_with('/') {
                return redirect(&format!("{BASE}{path}/"));
            }
            if !is_dir && !is_file {
                return respond(404, "Not Found", "text/plain", b"not found".to_vec());
            }
            let depth = headers.get("depth").map(String::as_str).unwrap_or("1");
            let mut props = vec![prop_xml(&path, is_dir, store.files.get(&path).map(Vec::len), body)];
            if depth != "0" && is_dir {
                for dir in &store.dirs {
                    if *dir != path && parent(dir) == path {
                        props.push(prop_xml(dir, true, None, body));
                    }
                }
                for (file, data) in &store.files {
                    if parent(file) == path {
                        props.push(prop_xml(file, false, Some(data.len()), body));
                    }
                }
            }
            let xml = format!(
                r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:">{}</D:multistatus>"#,
                props.join("")
            );
            respond(207, "Multi-Status", "application/xml", xml.into_bytes())
        }
        "GET" => {
            // 只对不带 Range 的整文件请求生效。
            let cut = if headers.contains_key("range") {
                None
            } else {
                store.cut_body.take()
            };
            let Some(data) = store.files.get(&path) else {
                return respond(404, "Not Found", "text/plain", b"not found".to_vec());
            };
            let range = headers
                .get("range")
                .and_then(|v| v.strip_prefix("bytes="))
                .and_then(|v| v.split_once('-'))
                .map(|(a, b)| (a.parse::<usize>().ok(), b.parse::<usize>().ok()));
            match (range, store.ignore_range) {
                (Some((Some(start), end)), false) => {
                    if start >= data.len() {
                        return respond(416, "Range Not Satisfiable", "text/plain", Vec::new());
                    }
                    let end = end.unwrap_or(data.len() - 1).min(data.len() - 1);
                    let slice = data[start..=end].to_vec();
                    let mut out = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                        slice.len(),
                        start,
                        end,
                        data.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(&slice);
                    out
                }
                _ => match cut {
                    // 头里声明完整长度，实体只发一部分：客户端会读到“提前结束”。
                    Some(cut) => {
                        let mut out = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                            data.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(&data[..cut.min(data.len())]);
                        out
                    }
                    None => respond(200, "OK", "application/octet-stream", data.clone()),
                },
            }
        }
        "PUT" => {
            if !store.dirs.contains(&parent(&path)) {
                return respond(409, "Conflict", "text/plain", b"no parent".to_vec());
            }
            if let Some(range) = headers.get("content-range") {
                if store.no_content_range {
                    return respond(400, "Bad Request", "text/plain", b"no content-range".to_vec());
                }
                // Content-Range: bytes a-b/total —— 从 a 处写入，a 必须接在已有内容后面。
                let start = range
                    .strip_prefix("bytes ")
                    .and_then(|v| v.split('-').next())
                    .and_then(|v| v.parse::<usize>().ok());
                let Some(start) = start else {
                    return respond(400, "Bad Request", "text/plain", b"bad range".to_vec());
                };
                store.range_puts += 1;
                let existing = store.files.get(&path).map(Vec::len).unwrap_or(0);
                if start > existing {
                    return respond(409, "Conflict", "text/plain", b"gap".to_vec());
                }
                let mut data = store.files.remove(&path).unwrap_or_default();
                if start + body.len() <= data.len() {
                    // 文件中间的一段：原地覆盖，后面的内容不动。
                    data[start..start + body.len()].copy_from_slice(body);
                } else {
                    // 接在已有内容后面（或跨过末尾）：截到起点再接上。
                    data.truncate(start);
                    data.extend_from_slice(body);
                }
                store.files.insert(path, data);
                return respond(
                    if existing == 0 { 201 } else { 204 },
                    if existing == 0 { "Created" } else { "No Content" },
                    "text/plain",
                    Vec::new(),
                );
            }
            store.files.insert(path, body.to_vec());
            respond(201, "Created", "text/plain", Vec::new())
        }
        "MKCOL" => {
            if is_dir || is_file {
                return respond(405, "Method Not Allowed", "text/plain", Vec::new());
            }
            if !store.dirs.contains(&parent(&path)) {
                return respond(409, "Conflict", "text/plain", b"no parent".to_vec());
            }
            store.dirs.insert(path);
            respond(201, "Created", "text/plain", Vec::new())
        }
        "DELETE" => {
            // 像真服务器一样：目录地址不带尾部斜杠时 301 到带斜杠的地址。
            if is_dir && !full.ends_with('/') {
                return redirect(&format!("{BASE}{path}/"));
            }
            if is_file {
                store.files.remove(&path);
                respond(204, "No Content", "text/plain", Vec::new())
            } else if is_dir {
                store.dirs.remove(&path);
                store.files.retain(|file, _| parent(file) != path);
                respond(204, "No Content", "text/plain", Vec::new())
            } else {
                respond(404, "Not Found", "text/plain", b"not found".to_vec())
            }
        }
        "MOVE" => {
            if is_dir && !full.ends_with('/') {
                return redirect(&format!("{BASE}{path}/"));
            }
            let Some(destination) = headers.get("destination") else {
                return respond(400, "Bad Request", "text/plain", Vec::new());
            };
            let full = percent_decode(&path_of(destination));
            let to = normalize(full.strip_prefix(BASE).unwrap_or(&full));
            let overwrite = headers.get("overwrite").map(String::as_str).unwrap_or("T");
            if !is_file && !is_dir {
                return respond(404, "Not Found", "text/plain", b"not found".to_vec());
            }
            if (store.files.contains_key(&to) || store.dirs.contains(&to)) && overwrite != "T" {
                return respond(412, "Precondition Failed", "text/plain", Vec::new());
            }
            if let Some(data) = store.files.remove(&path) {
                store.files.insert(to, data);
            } else {
                store.dirs.remove(&path);
                store.dirs.insert(to);
            }
            respond(201, "Created", "text/plain", Vec::new())
        }
        _ => respond(405, "Method Not Allowed", "text/plain", Vec::new()),
    }
}

fn prop_xml(path: &str, is_dir: bool, size: Option<usize>, request: &[u8]) -> String {
    let href = if is_dir {
        format!("{BASE}{path}/")
    } else {
        format!("{BASE}{path}")
    };
    let resource_type = if is_dir {
        "<D:resourcetype><D:collection/></D:resourcetype>"
    } else {
        "<D:resourcetype/>"
    };
    let length = size
        .map(|n| format!("<D:getcontentlength>{n}</D:getcontentlength>"))
        .unwrap_or_default();
    let quota = if contains(request, b"quota-used-bytes") {
        "<D:quota-used-bytes>100</D:quota-used-bytes><D:quota-available-bytes>900</D:quota-available-bytes>"
    } else {
        ""
    };
    format!(
        "<D:response><D:href>{href}</D:href><D:propstat><D:prop>{resource_type}{length}<D:getlastmodified>{LAST_MODIFIED}</D:getlastmodified>{quota}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
    )
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn respond(status: u16, reason: &str, content_type: &str, body: Vec<u8>) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(&body);
    out
}

fn redirect(location: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 301 Moved Permanently\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

fn path_of(url: &str) -> String {
    match url.split_once("://") {
        Some((_, rest)) => match rest.find('/') {
            Some(index) => rest[index..].to_string(),
            None => "/".to_string(),
        },
        None => url.to_string(),
    }
}

fn normalize(path: &str) -> String {
    let mut out = String::new();
    for segment in path.split('/').filter(|s| !s.is_empty()) {
        out.push('/');
        out.push_str(segment);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

fn percent_decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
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
