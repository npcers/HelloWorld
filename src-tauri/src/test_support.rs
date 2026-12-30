//! 单元测试辅助（仅 `cfg(test)` 编译）：一个最小可用的本地 WebDAV 服务，供网盘相关单测
//! 通过真实 `fsc-webdav.exe` 插件 + 插件协议走通读写/改名/删除/引用计数等路径（不依赖外网）。
#![allow(dead_code)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

pub struct WebdavTestServer {
    pub base_url: String,
    pub root: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WebdavTestServer {
    pub fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "fsc-webdav-test-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let root_bg = root.clone();
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // Windows 上非阻塞监听套接字 accept 出来的连接也会是非阻塞的，
                        // 必须显式切回阻塞，否则 keep-alive 读下一请求会立刻 WouldBlock 关连接。
                        let _ = stream.set_nonblocking(false);
                        let root = root_bg.clone();
                        std::thread::spawn(move || {
                            let _ = handle_connection(stream, &root);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            root,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for WebdavTestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// 启动真实 `fsc-webdav.exe` 插件并连接到本地测试服务。
pub fn spawn_webdav_plugin(server: &WebdavTestServer, tag: &str) -> Arc<fsc_plugin::Plugin> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let exe = manifest.join("../bin/plugins/fsc-webdav.exe");
    let data = std::env::temp_dir().join(format!("fsc-webdav-data-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(&data).unwrap();
    let plugin = fsc_plugin::Plugin::spawn_with_data_dir(&exe, &data).expect("spawn fsc-webdav.exe");
    plugin
        .connect_extra(&server.base_url, "tester", "pw", "")
        .expect("连接本地 WebDAV 测试服务");
    plugin
}

struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn handle_connection(mut stream: TcpStream, root: &Path) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    stream.set_write_timeout(Some(Duration::from_secs(120)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    // 保持连接（HTTP/1.1 keep-alive）：ureq 会把连接放回连接池复用；每次请求后立刻关连接
    // 可能让复用中的下一次请求（如 PUT 上传）撞上已关闭的套接字被重置。
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("/").to_string();
        let mut headers = Vec::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let len = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        if len > 0 {
            reader.read_exact(&mut body)?;
        }
        let req = Request {
            method,
            target,
            headers,
            body,
        };
        let resp = handle_request(&req, root);
        stream.write_all(&resp)?;
        stream.flush()?;
    }
    Ok(())
}

fn handle_request(req: &Request, root: &Path) -> Vec<u8> {
    let raw_path = url_path(&req.target);
    let path_norm = decode_path(&raw_path);
    let Some(fs_path) = map_path(root, &path_norm) else {
        return respond(400, &[], b"bad path");
    };
    let mut header_out: Vec<(String, String)> = Vec::new();
    let status_body: (u16, Vec<u8>) = match req.method.as_str() {
        "OPTIONS" => {
            header_out.push(("Allow".into(), "OPTIONS, PROPFIND, GET, HEAD, PUT, MKCOL, DELETE, MOVE".into()));
            (200, Vec::new())
        }
        "PROPFIND" => propfind(req, &raw_path, &path_norm, &fs_path, &mut header_out),
        "MKCOL" => {
            if fs_path.exists() {
                (405, Vec::new())
            } else if fs_path.parent().map(|p| p.is_dir()).unwrap_or(false) {
                match fs::create_dir(&fs_path) {
                    Ok(()) => (201, Vec::new()),
                    Err(_) => (500, Vec::new()),
                }
            } else {
                (409, Vec::new())
            }
        }
        "PUT" => {
            if !fs_path.parent().map(|p| p.is_dir()).unwrap_or(false) || fs_path.is_dir() {
                (409, Vec::new())
            } else {
                put_file(req, &fs_path)
            }
        }
        "GET" | "HEAD" => get_file(req, &fs_path, req.method == "HEAD", &mut header_out),
        "DELETE" => {
            if !fs_path.exists() {
                (404, b"not found".to_vec())
            } else if fs_path.is_dir() {
                match fs::remove_dir_all(&fs_path) {
                    Ok(()) => (204, Vec::new()),
                    Err(_) => (500, Vec::new()),
                }
            } else {
                match fs::remove_file(&fs_path) {
                    Ok(()) => (204, Vec::new()),
                    Err(_) => (500, Vec::new()),
                }
            }
        }
        "MOVE" => {
            let dest = req.header("Destination").unwrap_or("");
            let dest_norm = decode_path(&url_path(dest));
            let Some(dest_path) = map_path(root, &dest_norm) else {
                return respond(400, &[], b"bad destination");
            };
            if !fs_path.exists() {
                (404, b"not found".to_vec())
            } else if !dest_path.parent().map(|p| p.is_dir()).unwrap_or(false) {
                (409, Vec::new())
            } else if dest_path.exists() && req.header("Overwrite") != Some("T") {
                (412, Vec::new())
            } else {
                if dest_path.exists() {
                    if dest_path.is_dir() {
                        let _ = fs::remove_dir_all(&dest_path);
                    } else {
                        let _ = fs::remove_file(&dest_path);
                    }
                }
                match fs::rename(&fs_path, &dest_path) {
                    Ok(()) => (201, Vec::new()),
                    Err(_) => (500, Vec::new()),
                }
            }
        }
        _ => (405, Vec::new()),
    };
    respond(status_body.0, &header_out, &status_body.1)
}

fn propfind(
    req: &Request,
    raw_path: &str,
    path_norm: &str,
    fs_path: &Path,
    headers: &mut Vec<(String, String)>,
) -> (u16, Vec<u8>) {
    if !fs_path.exists() {
        return (404, b"not found".to_vec());
    }
    if fs_path.is_dir() && path_norm != "/" && !raw_path.ends_with('/') {
        headers.push(("Location".into(), format!("{raw_path}/")));
        return (301, Vec::new());
    }
    let depth = req.header("Depth").unwrap_or("1");
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">",
    );
    push_prop(&mut xml, raw_path, fs_path);
    if depth != "0" && fs_path.is_dir() {
        let mut children: Vec<_> = fs::read_dir(fs_path)
            .map(|it| it.filter_map(|e| e.ok()).collect())
            .unwrap_or_default();
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let name = child.file_name();
            let name = name.to_string_lossy();
            let child_url = if raw_path == "/" {
                format!("/{name}")
            } else {
                format!("{raw_path}/{name}")
            };
            let child_url = encode_path(&decode_path(&child_url));
            push_prop(&mut xml, &child_url, &child.path());
        }
    }
    xml.push_str("</D:multistatus>");
    (207, xml.into_bytes())
}

fn push_prop(xml: &mut String, href: &str, path: &Path) {
    let encoded = encode_path(&decode_path(href));
    if path.is_dir() {
        let href = if encoded.ends_with('/') {
            encoded
        } else {
            format!("{encoded}/")
        };
        xml.push_str(&format!(
            "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
            href
        ));
    } else {
        let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        xml.push_str(&format!(
            "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:resourcetype/><D:getcontentlength>{}</D:getcontentlength></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
            encoded, len
        ));
    }
}

fn put_file(req: &Request, fs_path: &Path) -> (u16, Vec<u8>) {
    // 分段上传：`Content-Range: bytes start-end/total`，写到对应偏移；否则整文件覆盖。
    if let Some(range) = req.header("Content-Range") {
        let Some(spec) = range.strip_prefix("bytes ") else {
            return (400, Vec::new());
        };
        let Some((span, _)) = spec.split_once('/') else {
            return (400, Vec::new());
        };
        let Some((start, _)) = span.split_once('-') else {
            return (400, Vec::new());
        };
        let Ok(offset) = start.parse::<u64>() else {
            return (400, Vec::new());
        };
        let Ok(mut file) = fs::OpenOptions::new().create(true).write(true).open(fs_path) else {
            return (500, Vec::new());
        };
        if file.seek(SeekFrom::Start(offset)).is_err() || file.write_all(&req.body).is_err() {
            return (500, Vec::new());
        }
        let _ = file.flush();
        (200, Vec::new())
    } else {
        match fs::write(fs_path, &req.body) {
            Ok(()) => (200, Vec::new()),
            Err(_) => (500, Vec::new()),
        }
    }
}

fn get_file(
    req: &Request,
    fs_path: &Path,
    head_only: bool,
    headers: &mut Vec<(String, String)>,
) -> (u16, Vec<u8>) {
    if !fs_path.is_file() {
        return (404, b"not found".to_vec());
    }
    let data = fs::read(fs_path).unwrap_or_default();
    if let Some(range) = req.header("Range") {
        if let Some(rest) = range.strip_prefix("bytes=") {
            let (start_s, end_s) = rest.split_once('-').unwrap_or((rest, ""));
            let start = start_s.parse::<usize>().unwrap_or(0);
            let end = if end_s.is_empty() {
                data.len().saturating_sub(1)
            } else {
                end_s.parse::<usize>().unwrap_or(data.len().saturating_sub(1))
            };
            if start >= data.len() {
                headers.push(("Content-Range".into(), format!("bytes */{}", data.len())));
                return (416, Vec::new());
            }
            let end = end.min(data.len() - 1);
            headers.push((
                "Content-Range".into(),
                format!("bytes {}-{}/{}", start, end, data.len()),
            ));
            let body = if head_only {
                Vec::new()
            } else {
                data[start..=end].to_vec()
            };
            return (206, body);
        }
    }
    let body = if head_only { Vec::new() } else { data };
    (200, body)
}

fn respond(status: u16, headers: &[(String, String)], body: &[u8]) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        301 => "Moved Permanently",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        412 => "Precondition Failed",
        416 => "Range Not Satisfiable",
        _ => "Internal Server Error",
    };
    let mut out = Vec::new();
    out.extend_from_slice(format!("HTTP/1.1 {status} {reason}\r\n").as_bytes());
    for (k, v) in headers {
        out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    out.extend_from_slice(b"Connection: keep-alive\r\n\r\n");
    out.extend_from_slice(body);
    out
}

fn url_path(target: &str) -> String {
    if let Some(rest) = target.split_once("://").map(|(_, r)| r) {
        match rest.find('/') {
            Some(i) => rest[i..].to_string(),
            None => "/".to_string(),
        }
    } else {
        target.to_string()
    }
}

fn decode_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&path[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn encode_path(path: &str) -> String {
    let mut out = String::new();
    for b in path.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

fn map_path(root: &Path, path: &str) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        if seg == "." || seg == ".." || seg.contains('\\') || seg.contains(':') {
            return None;
        }
        out.push(seg);
    }
    Some(out)
}
