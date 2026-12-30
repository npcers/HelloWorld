// 端到端：宿主通过 stdio 与命名管道驱动真正的插件进程，对着本机假 WebDAV 服务器。
mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use common::{Server, Store};
use fsc_core::{Error, ReadAt};
use fsc_plugin::Plugin;

fn plugin(server: &Server) -> Arc<Plugin> {
    let plugin = Plugin::spawn(Path::new(env!("CARGO_BIN_EXE_fsc-webdav"))).expect("启动插件");
    plugin.connect(&server.url, "", "").expect("连接网盘");
    plugin
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[test]
fn roundtrip_through_plugin() {
    let server = Server::start(Store::new());
    let plugin = plugin(&server);
    plugin.mkdir("/box").unwrap();

    // 上传：一次写超过单帧上限，宿主自己拆帧。
    let payload = pattern(3 * 1024 * 1024 + 17);
    let mut writer = plugin.open_write("/box/f", payload.len() as u64).unwrap();
    std::io::Write::write_all(&mut writer, &payload).unwrap();
    assert_eq!(writer.written(), payload.len() as u64);
    writer.finish().unwrap();
    assert_eq!(server.store.lock().unwrap().files["/box/f"], payload);

    // 列目录与取属性。
    let entries = plugin.list("/box").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "f");
    assert_eq!(entries[0].size, payload.len() as u64);
    assert_eq!(plugin.stat("/box/f").unwrap().size, payload.len() as u64);

    // 区间读取：按偏移取，跨过单帧上限也能拼齐。
    let file = plugin.open_read("/box/f").unwrap();
    assert_eq!(file.size(), payload.len() as u64);
    let mut head = vec![0u8; 4096];
    file.read_exact_at(0, &mut head).unwrap();
    assert_eq!(head, payload[..4096]);
    let mut middle = vec![0u8; 2 * 1024 * 1024 + 5];
    file.read_exact_at(1_000_000, &mut middle).unwrap();
    assert_eq!(middle, payload[1_000_000..1_000_000 + middle.len()]);
    let mut tail = vec![0u8; 100];
    file.read_exact_at(payload.len() as u64 - 100, &mut tail).unwrap();
    assert_eq!(tail, payload[payload.len() - 100..]);
    // 越过末尾：报提前结束，不返回半截数据。
    let mut over = vec![0u8; 10];
    assert!(matches!(
        file.read_exact_at(payload.len() as u64 - 5, &mut over),
        Err(Error::UnexpectedEof)
    ));
    drop(file);

    // 句柄关掉后还能再开。
    let again = plugin.open_read("/box/f").unwrap();
    let mut one = [0u8; 1];
    again.read_exact_at(payload.len() as u64 - 1, &mut one).unwrap();
    assert_eq!(one[0], *payload.last().unwrap());

    assert_eq!(plugin.quota().unwrap().used, Some(100));
    plugin.rename("/box/f", "/box/g").unwrap();
    plugin.remove("/box/g").unwrap();
    assert!(server.store.lock().unwrap().files.is_empty());
}

#[test]
fn resumable_finish_uploads_in_segments() {
    let server = Server::start(Store::new());
    let plugin = plugin(&server);
    plugin.mkdir("/box").unwrap();

    let payload = pattern(3 * 1024 * 1024 + 17);
    let mut writer = plugin.open_write("/box/f", payload.len() as u64).unwrap();
    std::io::Write::write_all(&mut writer, &payload).unwrap();
    let cancel = AtomicBool::new(false);
    let done = AtomicU64::new(0);
    writer.finish_with(&cancel, &done, 0).unwrap();

    assert_eq!(server.store.lock().unwrap().files["/box/f"], payload);
    assert_eq!(done.load(Ordering::Relaxed), payload.len() as u64);
    assert!(server.store.lock().unwrap().range_puts >= 3);
    // 插件进程没有留下临时文件。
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
fn cancelling_resumable_finish_leaves_nothing() {
    let server = Server::start(Store::new());
    let plugin = plugin(&server);
    plugin.mkdir("/box").unwrap();

    let payload = pattern(3 * 1024 * 1024 + 17);
    let mut writer = plugin.open_write("/box/f", payload.len() as u64).unwrap();
    std::io::Write::write_all(&mut writer, &payload).unwrap();
    let cancel = AtomicBool::new(true);
    let done = AtomicU64::new(0);
    let error = writer.finish_with(&cancel, &done, 0).unwrap_err();
    assert!(error.contains("已取消"), "实际错误：{error}");
    assert!(server.store.lock().unwrap().files.is_empty());
    assert!(plugin.list("/box").unwrap().is_empty());
}

#[test]
fn rewrites_a_range_through_plugin() {
    let server = Server::start(Store::new());
    let plugin = plugin(&server);
    plugin.mkdir("/box").unwrap();
    let payload = pattern(5000);
    let mut writer = plugin.open_write("/box/f", payload.len() as u64).unwrap();
    std::io::Write::write_all(&mut writer, &payload).unwrap();
    writer.finish().unwrap();

    plugin.write_range("/box/f", 1000, b"patched").unwrap();
    let mut expected = payload.clone();
    expected[1000..1007].copy_from_slice(b"patched");
    assert_eq!(server.store.lock().unwrap().files["/box/f"], expected);
}

#[test]
fn whole_file_fallback_when_range_unsupported() {
    let mut store = Store::new();
    store.ignore_range = true;
    let server = Server::start(store);
    let plugin = plugin(&server);
    plugin.mkdir("/box").unwrap();
    let payload = pattern(5 * 1024 * 1024 + 123);
    let mut writer = plugin.open_write("/box/f", payload.len() as u64).unwrap();
    std::io::Write::write_all(&mut writer, &payload).unwrap();
    writer.finish().unwrap();

    let file = plugin.open_read("/box/f").unwrap();
    // 偏移 0 的读取照常，不触发下载。
    let mut head = vec![0u8; 100];
    file.read_exact_at(0, &mut head).unwrap();
    assert_eq!(head, payload[..100]);
    assert!(!file.downloaded());

    // 非零偏移：退化为整文件下载，之后按本机文件读。
    let mut middle = vec![0u8; 2 * 1024 * 1024 + 5];
    file.read_exact_at(3_000_000, &mut middle).unwrap();
    assert_eq!(middle, payload[3_000_000..3_000_000 + middle.len()]);
    assert!(file.downloaded());
    let mut tail = vec![0u8; 100];
    file.read_exact_at(payload.len() as u64 - 100, &mut tail).unwrap();
    assert_eq!(tail, payload[payload.len() - 100..]);
    drop(file);

    // 本机不留临时密文。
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
fn whole_file_fallback_retries_with_a_fresh_file() {
    let mut store = Store::new();
    store.ignore_range = true;
    let server = Server::start(store);
    let plugin = plugin(&server);
    plugin.mkdir("/box").unwrap();
    let payload = pattern(2 * 1024 * 1024 + 123);
    let mut writer = plugin.open_write("/box/f", payload.len() as u64).unwrap();
    std::io::Write::write_all(&mut writer, &payload).unwrap();
    writer.finish().unwrap();

    // 第一次整文件下载中途断开：宿主换一个临时文件重来，重发的数据不能接在后面。
    server.store.lock().unwrap().cut_body = Some(700_000);
    let file = plugin.open_read("/box/f").unwrap();
    let mut middle = vec![0u8; 1000];
    file.read_exact_at(1_000_000, &mut middle).unwrap();
    assert_eq!(middle, payload[1_000_000..1_000_000 + 1000]);
    let mut tail = vec![0u8; 123];
    file.read_exact_at(payload.len() as u64 - 123, &mut tail).unwrap();
    assert_eq!(tail, payload[payload.len() - 123..]);
    drop(file);

    // 失败那次的半截密文也不能留。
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
fn reports_server_errors() {
    let mut store = Store::new();
    store.auth = Some(("alice".to_string(), "hunter2".to_string()));
    let server = Server::start(store);
    let plugin = Plugin::spawn(Path::new(env!("CARGO_BIN_EXE_fsc-webdav"))).unwrap();
    assert!(plugin.connect(&server.url, "alice", "wrong").unwrap_err().contains("401"));
    plugin.connect(&server.url, "alice", "hunter2").unwrap();
    assert!(plugin.list("/nope").unwrap_err().contains("404"));
    assert!(plugin.stat("/nope").unwrap_err().contains("404"));
}

#[test]
fn abandoned_upload_leaves_nothing() {
    let server = Server::start(Store::new());
    let plugin = plugin(&server);
    plugin.mkdir("/box").unwrap();
    let mut writer = plugin.open_write("/box/half", 1000).unwrap();
    std::io::Write::write_all(&mut writer, &[5u8; 100]).unwrap();
    drop(writer);
    assert!(server.store.lock().unwrap().files.is_empty());
    assert!(plugin.list("/box").unwrap().is_empty());
}

/// 写了很多（插件会发进度事件）才放弃：控制通道要能接着应答，服务器与本机都不留东西。
#[test]
fn abandoned_large_upload_leaves_nothing() {
    let server = Server::start(Store::new());
    let plugin = plugin(&server);
    plugin.mkdir("/box").unwrap();
    let payload = pattern(20 * 1024 * 1024);
    let mut writer = plugin.open_write("/box/half", payload.len() as u64).unwrap();
    for part in payload.chunks(1024 * 1024) {
        std::io::Write::write_all(&mut writer, part).unwrap();
    }
    drop(writer);
    assert!(server.store.lock().unwrap().files.is_empty());
    assert!(plugin.list("/box").unwrap().is_empty());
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
fn handshake_reports_capabilities() {
    let server = Server::start(Store::new());
    let plugin = plugin(&server);
    let name = plugin.name();
    assert_eq!(name, "WebDAV");
    let hello: fsc_plugin::HelloResult =
        serde_json::from_value(plugin.call(fsc_plugin::method::HELLO, serde_json::Value::Null).unwrap())
            .unwrap();
    assert_eq!(hello.protocol, fsc_plugin::PROTOCOL_VERSION);
    assert_eq!(hello.id, "webdav");
    assert!(matches!(hello.auth.methods.as_slice(), [fsc_plugin::AuthMethod::Form { .. }]));
    assert!(hello.capabilities.iter().any(|c| c == fsc_plugin::capability::READ_RANGE));
    assert!(hello.pipe.starts_with(r"\\.\pipe\fsc-"));
}
