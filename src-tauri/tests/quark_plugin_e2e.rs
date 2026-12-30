use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

use fsc_core::{FileSource, ReadAt};

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
#[ignore = "需要真实夸克网盘账号：先扫码登录把 Cookie 存到 .workbuddy/quark-probe/quark-cookies.json"]
fn quark_plugin_end_to_end() {
    let cookie_file = manifest().join("../.workbuddy/quark-probe/quark-cookies.json");
    let text = std::fs::read_to_string(&cookie_file).expect("需要 quark-cookies.json");
    let map: serde_json::Value = serde_json::from_str(&text).unwrap();
    let uid = map["__uid"].as_str().unwrap().to_string();
    let mut pairs: Vec<(String, String)> = map
        .as_object()
        .unwrap()
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect();
    pairs.sort();
    let cookie = pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    let state = manifest().join("../.workbuddy/quark-probe/token-state.json");
    let _ = std::fs::remove_file(&state);
    let exe = manifest().join("../bin/plugins/fsc-quark.exe");
    let plugin = fsc_plugin::Plugin::spawn(&exe).expect("spawn fsc-quark.exe");
    assert!(plugin.supports("upload_resumable"), "应支持可续传上传");
    plugin
        .connect_extra(&format!("quark://{uid}"), &uid, &cookie, &state.to_string_lossy())
        .expect("连接夸克网盘");

    let work = "/云上时光";
    if plugin.stat(work).is_err() {
        plugin.mkdir(work).expect("创建工作目录 /云上时光");
    }
    let root = format!("{work}/fsc-quark-test-{}", std::process::id());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        plugin.mkdir(&root).expect("建测试目录");
        let idx_path = format!("{root}/.fscindex");
        let idx_data = b"index-first-version-0123456789";
        write_all(&plugin, &idx_path, idx_data);
        // 6MB 大于常见分片大小（4MB/8MB 下都能验证上传路径；若平台分片更大则走单片）
        let big: Vec<u8> = (0..6 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
        let big_path = format!("{root}/big.part");
        write_all(&plugin, &big_path, &big);
        println!("[1] 上传完成：.fscindex {}B + big.part {}B", idx_data.len(), big.len());

        let entries = plugin.list(&root).expect("列目录");
        let names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
        assert!(names.contains(&".fscindex".to_string()), "列表缺少 .fscindex: {names:?}");
        assert!(names.contains(&"big.part".to_string()), "列表缺少 big.part: {names:?}");
        let big_entry = entries.iter().find(|e| e.name == "big.part").unwrap();
        assert_eq!(big_entry.size, big.len() as u64);
        println!("[2] list/stat 通过：{}", names.join(", "));

        // Range 读取（含跨 4MB 边界）
        let rf = plugin.open_read(&big_path).expect("打开读取");
        let mut buf = vec![0u8; 128];
        let off = 4 * 1024 * 1024 - 40;
        rf.read_exact_at(off as u64, &mut buf).expect("跨 4MiB Range 读取");
        assert_eq!(&buf[..], &big[off..off + 128]);
        let mut tail = vec![0u8; 64];
        let last = big.len() - 64;
        rf.read_exact_at(last as u64, &mut tail).expect("末尾 Range 读取");
        assert_eq!(&tail[..], &big[last..]);
        drop(rf);
        println!("[3] Range 读取通过（跨 4MiB 边界字节一致）");

        // 覆盖同名文件
        let idx_data2 = b"index-second-version-abcdef";
        write_all(&plugin, &idx_path, idx_data2);
        let entries2 = plugin.list(&root).unwrap();
        assert_eq!(entries2.len(), 2, "覆盖后目录应仍为 2 项: {:?}", entries2.iter().map(|e| &e.name).collect::<Vec<_>>());
        let rf = plugin.open_read(&idx_path).unwrap();
        let mut small = vec![0u8; idx_data2.len()];
        rf.read_exact_at(0, &mut small).unwrap();
        assert_eq!(&small[..], idx_data2);
        drop(rf);
        println!("[4] 同路径覆盖写入通过（无重复条目，内容已更新）");

        let q = plugin.quota().expect("quota");
        println!("[5] quota: used={:?} total={:?}", q.used, q.total);

        plugin.remove(&root).expect("删除测试目录");
        assert!(plugin.stat(&root).is_err(), "删除后目录仍存在");
        println!("[6] 删除目录通过");
    }));
    let _ = plugin.remove(&root);
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
    println!("ALL OK");
}

fn write_all(plugin: &Arc<fsc_plugin::Plugin>, path: &str, data: &[u8]) {
    let writer = plugin.open_write(path, data.len() as u64).expect("open_write");
    use std::io::Write;
    let mut writer = writer;
    writer.write_all(data).expect("写数据");
    writer.flush().unwrap();
    let cancel = AtomicBool::new(false);
    let done = AtomicU64::new(0);
    writer.finish_with(&cancel, &done, 0).expect("finish_with");
    println!("    -> 写入 {path} 完成，done={} / {}", done.load(std::sync::atomic::Ordering::Relaxed), data.len());
    let _ = FileSource::open(std::path::Path::new(path));
}
