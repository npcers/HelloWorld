// WebDAV 客户端对着一台本机假服务器的行为：列目录、取属性、区间读取、上传、建目录、删除、改名、配额。
mod common;

use std::sync::atomic::AtomicBool;

use common::{Server, Store};
use fsc_core::{encrypt_stream, Container, EncryptOptions, MemSource, ReadAt, RootKey, DEFAULT_CHUNK_SIZE};
use fsc_plugin::{Backend, Entry, EntryKind, ReadError};
use fsc_webdav::WebdavBackend;

fn seeded() -> Server {
    let mut store = Store::new();
    store.mkdir("/box");
    store.put("/box/a", &vec![7u8; 4204]);
    store.put("/box/b", b"hello");
    store.put("/top", b"x");
    Server::start(store)
}

fn names(entries: &[Entry]) -> Vec<String> {
    entries.iter().map(|e| e.name.clone()).collect()
}

#[test]
fn lists_and_stats() {
    let server = seeded();
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();
    client.check().unwrap();

    let entries = client.list("/box").unwrap();
    assert_eq!(names(&entries), ["a", "b"]);
    assert!(entries.iter().all(|e| e.kind == EntryKind::File));
    assert_eq!(entries[0].size, 4204);
    assert_eq!(entries[0].mtime, 1_445_412_480);
    assert_eq!(entries[1].size, 5);

    let dir = client.stat("/box").unwrap();
    assert_eq!(dir.kind, EntryKind::Dir);
    let file = client.stat("/box/a").unwrap();
    assert_eq!(file.kind, EntryKind::File);
    assert_eq!(file.name, "a");
    assert_eq!(file.size, 4204);

    assert_eq!(names(&client.list("/").unwrap()), ["box", "top"]);
    assert!(client.list("/nope").unwrap_err().contains("404"));
}

#[test]
fn reads_ranges() {
    let server = seeded();
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();
    let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    server.store.lock().unwrap().put("/f", &data);

    assert_eq!(client.read_range("/f", 0, 16).unwrap(), &data[..16]);
    assert_eq!(client.read_range("/f", 100, 50).unwrap(), &data[100..150]);
    // 文件末尾：少给；越界：没有数据。
    assert_eq!(client.read_range("/f", 9990, 50).unwrap(), &data[9990..]);
    assert!(client.read_range("/f", 10_000, 50).unwrap().is_empty());
    assert!(client.read_range("/f", 20_000, 50).unwrap().is_empty());
    assert_eq!(client.read_range("/f", 0, 0).unwrap(), Vec::<u8>::new());
    assert!(matches!(
        client.read_range("/missing", 0, 10),
        Err(ReadError::Other(m)) if m.contains("404")
    ));
}

#[test]
fn range_unsupported_falls_back_only_at_start() {
    let mut store = Store::new();
    store.put("/f", &vec![1u8; 1000]);
    store.ignore_range = true;
    let server = Server::start(store);
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();
    assert_eq!(client.read_range("/f", 0, 100).unwrap(), vec![1u8; 100]);
    assert_eq!(client.read_range("/f", 10, 100).unwrap_err(), ReadError::NoRange);
}

#[test]
fn reads_whole_file() {
    let server = seeded();
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    server.store.lock().unwrap().put("/big", &data);

    let mut out = Vec::new();
    client
        .read_all("/big", &mut |piece: &[u8]| {
            out.extend_from_slice(piece);
            Ok(())
        })
        .unwrap();
    assert_eq!(out, data);
    assert!(matches!(
        client.read_all("/missing", &mut |_| Ok(())),
        Err(ReadError::Other(m)) if m.contains("404")
    ));
}

#[test]
fn whole_file_read_never_resends_data() {
    let mut store = Store::new();
    let data: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8).collect();
    store.put("/f", &data);
    let server = Server::start(store);
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();

    // 还没交出数据就失败：照常重试，最后拿全。
    server.store.lock().unwrap().flaky = 2;
    let mut out = Vec::new();
    client
        .read_all("/f", &mut |piece: &[u8]| {
            out.extend_from_slice(piece);
            Ok(())
        })
        .unwrap();
    assert_eq!(out, data);

    // 已经交出过数据再失败：不能从头重试，sink 收到的只能是第一段。
    server.store.lock().unwrap().cut_body = Some(10_000);
    let mut out = Vec::new();
    let result = client.read_all("/f", &mut |piece: &[u8]| {
        out.extend_from_slice(piece);
        Ok(())
    });
    assert!(matches!(result, Err(ReadError::Other(_))));
    assert_eq!(out, data[..10_000]);
}

#[test]
fn retries_on_flaky_network() {
    let mut store = Store::new();
    store.put("/f", &vec![5u8; 1000]);
    store.flaky = 2;
    let server = Server::start(store);
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();

    // 前两次不应答：重试后拿到数据。
    assert_eq!(client.read_range("/f", 100, 50).unwrap(), vec![5u8; 50]);
    // 列目录同样重试。
    server.store.lock().unwrap().flaky = 1;
    assert_eq!(names(&client.list("/").unwrap()), ["f"]);
    // 一直失败：三次后报错，不无限重试。
    server.store.lock().unwrap().flaky = 10;
    assert!(matches!(
        client.read_range("/f", 0, 50),
        Err(ReadError::Network(_))
    ));
}

#[test]
fn resumable_upload_writes_in_segments() {
    const NAME: &str = "segments";
    let server = seeded();
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();
    let payload: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let temp = std::env::temp_dir().join(format!("fsc-resumable-{}-{}.bin", std::process::id(), NAME));
    std::fs::write(&temp, &payload).unwrap();

    let cancel = AtomicBool::new(false);
    let mut seen = Vec::new();
    client
        .put_resumable("/box/up", &temp, payload.len() as u64, &cancel, &mut |done| {
            seen.push(done)
        })
        .unwrap();
    assert_eq!(server.store.lock().unwrap().files["/box/up"], payload);
    // 每段 1 MiB，最后一段短；每段之后都核对过网盘上的长度。
    assert_eq!(seen, [1_048_576, 2_097_152, 3_000_000]);
    assert_eq!(server.store.lock().unwrap().range_puts, 3);

    std::fs::remove_file(&temp).unwrap();
}

#[test]
fn resumable_upload_falls_back_to_whole_file() {
    const NAME: &str = "fallback";
    let server = seeded();
    server.store.lock().unwrap().no_content_range = true;
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();
    let payload: Vec<u8> = (0..2_500_000u32).map(|i| (i % 251) as u8).collect();
    let temp = std::env::temp_dir().join(format!("fsc-resumable-{}-{}.bin", std::process::id(), NAME));
    std::fs::write(&temp, &payload).unwrap();

    let cancel = AtomicBool::new(false);
    let mut seen = Vec::new();
    client
        .put_resumable("/box/up", &temp, payload.len() as u64, &cancel, &mut |done| {
            seen.push(done)
        })
        .unwrap();
    assert_eq!(server.store.lock().unwrap().files["/box/up"], payload);
    assert_eq!(server.store.lock().unwrap().range_puts, 0);
    assert!(seen.is_empty());

    std::fs::remove_file(&temp).unwrap();
}

#[test]
fn resumable_upload_continues_after_a_dropped_segment() {
    const NAME: &str = "dropped";
    let server = seeded();
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();
    let payload: Vec<u8> = (0..2_500_000u32).map(|i| (i % 251) as u8).collect();
    let temp = std::env::temp_dir().join(format!("fsc-resumable-{}-{}.bin", std::process::id(), NAME));
    std::fs::write(&temp, &payload).unwrap();

    // 第一段只收到 1000 字节就断开：客户端核对长度后从那里接着传。
    server.store.lock().unwrap().cut_put = Some(1000);
    let cancel = AtomicBool::new(false);
    let mut seen = Vec::new();
    client
        .put_resumable("/box/up", &temp, payload.len() as u64, &cancel, &mut |done| {
            seen.push(done)
        })
        .unwrap();
    assert_eq!(server.store.lock().unwrap().files["/box/up"], payload);
    assert!(seen.contains(&1_049_576), "应当从断点续传：{seen:?}");
    assert!(server.store.lock().unwrap().range_puts >= 4);

    std::fs::remove_file(&temp).unwrap();
}

#[test]
fn resumable_upload_stops_when_cancelled() {
    const NAME: &str = "cancelled";
    let server = seeded();
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();
    let payload: Vec<u8> = (0..2_500_000u32).map(|i| (i % 251) as u8).collect();
    let temp = std::env::temp_dir().join(format!("fsc-resumable-{}-{}.bin", std::process::id(), NAME));
    std::fs::write(&temp, &payload).unwrap();

    let cancel = AtomicBool::new(true);
    let error = client
        .put_resumable("/box/up", &temp, payload.len() as u64, &cancel, &mut |_| {})
        .unwrap_err();
    assert!(error.contains("已取消"));
    // 半截密文不能留在网盘上。
    assert!(!server.store.lock().unwrap().files.contains_key("/box/up"));

    std::fs::remove_file(&temp).unwrap();
}

#[test]
fn rewrites_a_range_in_place() {
    let server = seeded();
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();
    let before = server.store.lock().unwrap().files["/box/a"].clone();

    client.write_range("/box/a", 100, b"XYZ").unwrap();
    let after = server.store.lock().unwrap().files["/box/a"].clone();
    assert_eq!(after.len(), before.len());
    assert_eq!(&after[..100], &before[..100]);
    assert_eq!(&after[100..103], b"XYZ");
    assert_eq!(&after[103..], &before[103..]);

    // 超出文件范围：拒绝，文件不动。
    assert!(client.write_range("/box/a", 4200, b"12345").is_err());
    assert_eq!(server.store.lock().unwrap().files["/box/a"], after);
}

#[test]
fn range_rewrite_reports_when_server_refuses_it() {
    let server = seeded();
    server.store.lock().unwrap().no_content_range = true;
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();
    assert!(client.write_range("/box/a", 100, b"XYZ").is_err());
    assert_eq!(server.store.lock().unwrap().files["/box/a"], vec![7u8; 4204]);
}

#[test]
fn uploads_and_cleans_up() {
    let server = seeded();
    let mut backend = WebdavBackend::default();
    backend.connect(&server.url, "", "").unwrap();

    let payload = vec![9u8; 300_000];
    let mut upload = backend.create("/box/up", payload.len() as u64).unwrap();
    for chunk in payload.chunks(70_000) {
        std::io::Write::write_all(&mut *upload, chunk).unwrap();
    }
    upload.finish().unwrap();
    assert_eq!(server.store.lock().unwrap().files["/box/up"], payload);
    assert_eq!(backend.stat("/box/up").unwrap().size, payload.len() as u64);
    assert!(names(&backend.list("/box").unwrap()).contains(&"up".to_string()));

    // 大小对不上：不提交，服务器上不能有半截文件。
    let mut wrong = backend.create("/box/bad", 10).unwrap();
    std::io::Write::write_all(&mut *wrong, &[1u8; 50]).unwrap();
    assert!(wrong.finish().unwrap_err().contains("不一致"));
    assert!(!server.store.lock().unwrap().files.contains_key("/box/bad"));

    // 中途放弃：服务器上没有，本机临时文件也删掉。
    let mut abandoned = backend.create("/box/gone", 1000).unwrap();
    std::io::Write::write_all(&mut *abandoned, &[1u8; 100]).unwrap();
    drop(abandoned);
    assert!(!server.store.lock().unwrap().files.contains_key("/box/gone"));
    let leftovers: Vec<_> = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(&format!("fsc-upload-{}-", std::process::id()))
        })
        .collect();
    assert!(leftovers.is_empty(), "临时文件没删干净：{leftovers:?}");
}

#[test]
fn mkdir_rename_remove() {
    let server = seeded();
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();

    client.mkdir("/box/sub").unwrap();
    assert!(server.store.lock().unwrap().dirs.contains("/box/sub"));
    assert!(client.mkdir("/box/sub").unwrap_err().contains("已存在"));
    assert!(client.mkdir("/box/missing/deep").unwrap_err().contains("409"));

    client.rename("/box/a", "/box/c").unwrap();
    let store = server.store.lock().unwrap();
    assert!(!store.files.contains_key("/box/a"));
    assert!(store.files.contains_key("/box/c"));
    drop(store);

    client.remove("/box/c").unwrap();
    assert!(!server.store.lock().unwrap().files.contains_key("/box/c"));
    assert!(client.remove("/box/c").unwrap_err().contains("404"));
    assert!(client.rename("/box/nope", "/box/x").unwrap_err().contains("404"));
}

#[test]
fn directories_that_redirect_are_still_usable() {
    let server = seeded();
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();

    // 目录地址不带尾部斜杠时服务器回 301：客户端要自己改用带斜杠的地址重发。
    client.mkdir("/box/sub").unwrap();
    assert_eq!(client.stat("/box/sub").unwrap().kind, EntryKind::Dir);
    client.rename("/box/sub", "/box/sub2").unwrap();
    {
        let store = server.store.lock().unwrap();
        assert!(!store.dirs.contains("/box/sub"));
        assert!(store.dirs.contains("/box/sub2"));
    }
    client.remove("/box/sub2").unwrap();
    assert!(!server.store.lock().unwrap().dirs.contains("/box/sub2"));
}

#[test]
fn reports_quota() {
    let server = seeded();
    let client = fsc_webdav::Webdav::new(&server.url, "", "").unwrap();
    let quota = client.quota().unwrap();
    assert_eq!(quota.used, Some(100));
    assert_eq!(quota.total, Some(1000));
}

#[test]
fn checks_credentials() {
    let mut store = Store::new();
    store.auth = Some(("alice".to_string(), "hunter2".to_string()));
    let server = Server::start(store);

    let wrong = fsc_webdav::Webdav::new(&server.url, "alice", "nope").unwrap();
    assert!(wrong.check().unwrap_err().contains("401"));
    let right = fsc_webdav::Webdav::new(&server.url, "alice", "hunter2").unwrap();
    right.check().unwrap();
    assert!(fsc_webdav::Webdav::new("ftp://example.com", "", "").is_err());
}

#[test]
fn cloud_sees_only_ciphertext() {
    let server = seeded();
    let mut backend = WebdavBackend::default();
    backend.connect(&server.url, "", "").unwrap();

    let root = RootKey::from_bytes([3u8; 32]);
    let plain = b"secret content that must never reach the server".repeat(40);
    let opts = EncryptOptions {
        chunk_size: DEFAULT_CHUNK_SIZE,
    };
    let name = fsc_core::random_name();
    let total = fsc_core::sealed_len(plain.len() as u64, opts.chunk_size);
    let mut upload = backend.create(&format!("/box/{name}"), total).unwrap();
    let stats =
        encrypt_stream(&mut plain.as_slice(), plain.len() as u64, &root, &opts, &mut upload)
            .unwrap();
    upload.finish().unwrap();
    assert_eq!(stats.total_len, total);

    let store = server.store.lock().unwrap();
    let stored = &store.files[&format!("/box/{name}")];
    assert_eq!(stored.len() as u64, total);
    // 网盘上只有随机名、无后缀，内容里没有原始文件名。
    assert_eq!(name.len(), 32);
    assert!(name.chars().all(|c| c.is_ascii_hexdigit()));
    let needle = "我的秘密".as_bytes();
    assert!(!stored.windows(needle.len()).any(|w| w == needle));

    // 拿回密文仍能用根密钥打开并解密出原明文（格式 v2 头里不含文件名，名字由目录索引维护）。
    let src = MemSource::new(stored.clone());
    assert_eq!(src.size(), total as u64);
    let container = Container::open(&src, &root).unwrap();
    assert_eq!(container.plaintext_size(), plain.len() as u64);
    let mut out = Vec::new();
    container.decrypt_to(&src, &mut out).unwrap();
    assert_eq!(out, plain);
}
