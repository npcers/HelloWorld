//! 方案 A 视频播放：只监听 127.0.0.1 的明文流服务，给前端 `<video>` 按区间喂解密后的字节。
//! 每次打开生成一个随机端口 + 一次性 token；关闭（切条目/离开预览/退出）即停止监听。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

#[cfg(test)]
use fsc_core::RootKey;

use crate::file::OpenedFile;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEADER_LINES: usize = 64;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 16;

struct StreamSource {
    file: OpenedFile,
    mime: String,
    ext: String,
}

pub struct LocalStream {
    url: String,
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LocalStream {
    /// 从逻辑文件（可由多个物理分片组成）启动明文流；只接受视频/音频 mime。
    pub fn from_file(file: OpenedFile, name: &str, mime: String) -> Result<Self, String> {
        if !mime.starts_with("video/") && !mime.starts_with("audio/") {
            return Err(format!("{name} 不是可播放的视频（{mime}）"));
        }
        let ext = name
            .rsplit_once('.')
            .map(|(_, ext)| ext)
            .filter(|ext| {
                !ext.is_empty() && ext.len() <= 8 && ext.chars().all(|c| c.is_ascii_alphanumeric())
            })
            .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
            .unwrap_or_default();
        let source = Arc::new(StreamSource { file, mime, ext });
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("启动本机流失败：{e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("取得本机端口失败：{e}"))?
            .port();
        let token = random_token();
        let url = format!("http://127.0.0.1:{port}/{token}{}", source.ext);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let token_bg = token.clone();
        let active = Arc::new(AtomicUsize::new(0));
        let handle = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                if active.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
                    let mut conn = conn;
                    let _ = write_simple(&mut conn, "503 Service Unavailable");
                    continue;
                }
                active.fetch_add(1, Ordering::Relaxed);
                let source = source.clone();
                let token = token_bg.clone();
                let active_conn = active.clone();
                std::thread::spawn(move || {
                    let _ = serve(conn, &source, &token);
                    active_conn.fetch_sub(1, Ordering::Relaxed);
                });
            }
        });
        Ok(Self {
            url,
            port,
            stop,
            handle: Some(handle),
        })
    }

    /// 本地文件便捷入口（测试用）。
    #[cfg(test)]
    pub fn start(path: &std::path::Path, root: &RootKey) -> Result<Self, String> {
        let file = OpenedFile::open_local_parts(&[path.to_path_buf()], root)?;
        Self::from_file(file, "clip.mp4", "video/mp4".to_string())
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for LocalStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // 连一次让 accept 返回，线程才能退出。
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn random_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn cors_headers() -> String {
    // 明文只在 127.0.0.1 + 随机 token 下可见；允许任意本地页面源读取以便开发服（127.0.0.1:5173）
    // 与打包后的 http://tauri.localhost 都能播、能用 canvas 抽帧。
    "Access-Control-Allow-Origin: *\r\n\
     Access-Control-Allow-Methods: GET, HEAD, OPTIONS\r\n\
     Access-Control-Allow-Headers: Range\r\n\
     Access-Control-Expose-Headers: Content-Range, Accept-Ranges, Content-Length\r\n\
     Cross-Origin-Resource-Policy: cross-origin\r\n\
     Cache-Control: no-store\r\n"
        .to_string()
}

fn serve(mut conn: TcpStream, source: &StreamSource, token: &str) -> std::io::Result<()> {
    let _ = conn.set_read_timeout(Some(REQUEST_TIMEOUT));
    let _ = conn.set_write_timeout(Some(REQUEST_TIMEOUT));
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_uppercase();
    let target = parts.next().unwrap_or_default().to_string();

    let mut range: Option<RangeSpec> = None;
    let mut header_bytes = 0usize;
    for _ in 0..MAX_HEADER_LINES {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        header_bytes += line.len();
        if header_bytes > MAX_HEADER_BYTES {
            return write_simple(&mut conn, "431 Request Header Fields Too Large");
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("range") {
                range = parse_range(value.trim());
            }
        }
    }

    if method == "OPTIONS" {
        let head = format!(
            "HTTP/1.1 204 No Content\r\n{}\r\n",
            cors_headers()
        );
        conn.write_all(head.as_bytes())?;
        return conn.flush();
    }
    if method != "GET" && method != "HEAD" {
        return write_simple(&mut conn, "405 Method Not Allowed");
    }

    let path = target.split('?').next().unwrap_or("").trim_start_matches('/');
    if path != token && !path.strip_prefix(token).is_some_and(|rest| rest.starts_with('.')) {
        return write_simple(&mut conn, "404 Not Found");
    }
    let size = source.file.size();
    if size == 0 {
        return write_simple(&mut conn, "204 No Content");
    }
    let (start, end) = match range {
        Some(RangeSpec::FromTo(s, e)) => {
            let start = s.min(size - 1);
            (start, e.unwrap_or(size - 1).min(size - 1).max(start))
        }
        Some(RangeSpec::Suffix(n)) => (size.saturating_sub(n), size - 1),
        None => (0, size - 1),
    };
    let len = end - start + 1;
    let cors = cors_headers();
    let head = if range.is_some() {
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: {}\r\nContent-Length: {len}\r\nContent-Range: bytes {start}-{end}/{size}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n{cors}\r\n",
            source.mime
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n{cors}\r\n",
            source.mime
        )
    };
    conn.write_all(head.as_bytes())?;
    if method == "HEAD" {
        return conn.flush();
    }

    let mut buf = vec![0u8; 64 * 1024];
    let mut pos = start;
    while pos <= end {
        let want = ((end - pos + 1) as usize).min(buf.len());
        let n = match source.file.read_plain_at(pos, &mut buf[..want]) {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        conn.write_all(&buf[..n])?;
        pos += n as u64;
    }
    conn.flush()
}

/// 解析单段 Range：`bytes=起-止`、`bytes=起-`、`bytes=-尾部长度`；多段只取第一段。
#[derive(Clone, Copy)]
enum RangeSpec {
    FromTo(u64, Option<u64>),
    Suffix(u64),
}

fn parse_range(value: &str) -> Option<RangeSpec> {
    let spec = value
        .split(',')
        .next()?
        .trim()
        .strip_prefix("bytes=")?
        .trim();
    let (a, b) = spec.split_once('-')?;
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 {
            return None;
        }
        return Some(RangeSpec::Suffix(n));
    }
    let start: u64 = a.parse().ok()?;
    let end = if b.is_empty() {
        None
    } else {
        Some(b.parse().ok()?)
    };
    Some(RangeSpec::FromTo(start, end))
}

fn write_simple(conn: &mut TcpStream, status: &str) -> std::io::Result<()> {
    write!(
        conn,
        "HTTP/1.1 {status}\r\n{}\r\nContent-Length: 0\r\nConnection: close\r\n",
        cors_headers()
    )?;
    conn.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsc_core::{encrypt_stream, EncryptOptions, RootKey, DEFAULT_CHUNK_SIZE};
    use std::io::Read;

    #[test]
    fn serves_range_requests_from_encrypted_video() {
        let dir = std::env::temp_dir().join(format!("fsc-media-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secret.bin");
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let key = RootKey::from_bytes([7u8; 32]);
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        let mut sink = std::fs::File::create(&path).unwrap();
        encrypt_stream(&mut &data[..], data.len() as u64, &key, &opts, &mut sink).unwrap();
        drop(sink);

        let stream = LocalStream::start(&path, &key).unwrap();
        let url = stream.url().to_string();
        let rest = url.strip_prefix("http://127.0.0.1:").unwrap();
        let (port, path_part) = rest.split_once('/').unwrap();
        assert!(path_part.ends_with(".mp4"));
        let mut conn = TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
        let req = format!(
            "GET /{path_part} HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=2-5\r\n\r\n"
        );
        conn.write_all(req.as_bytes()).unwrap();
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 206 Partial Content"), "{text}");
        assert!(text.contains("Content-Range: bytes 2-5/1000"), "{text}");
        assert!(text.contains("Access-Control-Allow-Origin: *"), "{text}");
        let body_start = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(&resp[body_start..], &data[2..6]);

        // 错 token 回 404。
        let mut bad = TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
        bad.write_all(b"GET /wrongtoken.mp4 HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut bad_resp = Vec::new();
        bad.read_to_end(&mut bad_resp).unwrap();
        assert!(String::from_utf8_lossy(&bad_resp).starts_with("HTTP/1.1 404"));

        drop(stream);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_single_ranges() {
        assert!(matches!(parse_range("bytes=0-99"), Some(RangeSpec::FromTo(0, Some(99)))));
        assert!(matches!(parse_range("bytes=10-"), Some(RangeSpec::FromTo(10, None))));
        assert!(matches!(parse_range("bytes=-50"), Some(RangeSpec::Suffix(50))));
        assert!(parse_range("items=0-1").is_none());
    }
}
