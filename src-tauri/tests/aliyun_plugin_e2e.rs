use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use fsc_core::{FileSource, ReadAt};

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
#[ignore = "需要真实阿里云盘账号：先扫码登录并把官方 token 存到 .workbuddy/aliyun-test/web-token.json"]
fn aliyun_plugin_end_to_end() {
    let web = manifest().join("../.workbuddy/aliyun-test/web-token.json");
    let text = std::fs::read_to_string(&web).expect("需要 web-token.json（扫码登录后生成）");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let user = v["user_id"].as_str().unwrap().to_string();
    let refresh = v["refresh_token"].as_str().unwrap().to_string();
    let state = manifest().join("../.workbuddy/aliyun-test/plugin-state.json");
    let _ = std::fs::remove_file(&state);
    let exe = manifest().join("../bin/plugins/fsc-aliyun.exe");
    let plugin = fsc_plugin::Plugin::spawn(&exe).expect("启动 fsc-aliyun.exe");
    assert!(plugin.supports("upload_resumable"), "应支持可续传上传");
    let key = format!("aliyun://{user}");
    plugin
        .connect_extra(&key, &user, &refresh, &state.to_string_lossy())
        .expect("连接阿里云盘");
    let name = plugin.account_name().unwrap_or_default();
    println!("[1] 连接成功，账号显示名长度 {}", name.chars().count());

    let work = "/云上时光";
    if plugin.stat(work).is_err() {
        plugin.mkdir(work).expect("创建工作目录 /云上时光");
    }
    let root = format!("{work}/fsc-plugin-test-{}", std::process::id());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        plugin.mkdir(&root).expect("建测试目录");
        // 1) 小文件（模拟 .fscindex，隐藏文件名）
        let idx_path = format!("{root}/.fscindex");
        let idx_data = b"index-first-version-0123456789";
        write_all(&plugin, &idx_path, idx_data);
        // 2) 大文件 12MB（跨 10MB 分片，验证多分片上传）
        let big: Vec<u8> = (0..12 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
        let big_path = format!("{root}/big.part");
        write_all(&plugin, &big_path, &big);
        println!("[2] 上传完成：.fscindex {}B + big.part {}B", idx_data.len(), big.len());

        // 列出目录核对
        let entries = plugin.list(&root).expect("列目录");
        let names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
        assert!(names.contains(&".fscindex".to_string()), "列表缺少 .fscindex: {names:?}");
        assert!(names.contains(&"big.part".to_string()), "列表缺少 big.part");
        let big_entry = entries.iter().find(|e| e.name == "big.part").unwrap();
        assert_eq!(big_entry.size, big.len() as u64);
        assert_eq!(plugin.stat(&big_path).unwrap().size, big.len() as u64);
        println!("[3] list/stat 通过：{}", names.join(", "));

        // 区间读取：跨分片边界 + 首尾
        let src = FileSource::open(&manifest().join("../.workbuddy/aliyun-test/dummy")).ok();
        let _ = src;
        let rf = plugin.open_read(&big_path).expect("打开读取");
        let mut buf = vec![0u8; 128];
        let off = 10 * 1024 * 1024 - 40;
        rf.read_exact_at(off as u64, &mut buf).expect("跨分片 Range 读取");
        assert_eq!(&buf[..], &big[off..off + 128]);
        let mut tail = vec![0u8; 64];
        let last_off = big.len() - 64;
        rf.read_exact_at(last_off as u64, &mut tail).expect("末尾 Range 读取");
        assert_eq!(&tail[..], &big[last_off..]);
        drop(rf);
        let rf = plugin.open_read(&idx_path).unwrap();
        let mut small = vec![0u8; idx_data.len()];
        rf.read_exact_at(0, &mut small).unwrap();
        assert_eq!(&small[..], idx_data);
        drop(rf);
        println!("[4] Range 读取通过（跨 10MiB 分片边界字节一致）");

        // 覆盖同名文件（模拟索引覆盖保存）：内容应更新且不产生重名
        let idx_data2 = b"index-second-version-abcdef";
        write_all(&plugin, &idx_path, idx_data2);
        let entries2 = plugin.list(&root).unwrap();
        assert_eq!(entries2.len(), 2, "覆盖后目录应仍为 2 项: {:?}", entries2.iter().map(|e| &e.name).collect::<Vec<_>>());
        let rf = plugin.open_read(&idx_path).unwrap();
        let mut small2 = vec![0u8; idx_data2.len()];
        rf.read_exact_at(0, &mut small2).unwrap();
        assert_eq!(&small2[..], idx_data2);
        drop(rf);
        println!("[5] 同路径覆盖写入通过（无重复条目，内容已更新）");

        // 配额
        let q = plugin.quota().expect("quota");
        println!("[6] quota: used={:?} total={:?}", q.used, q.total);

        // 删除整个测试目录（含隐藏文件与大文件）
        plugin.remove(&root).expect("删除测试目录");
        assert!(plugin.stat(&root).is_err(), "删除后目录仍存在");
        println!("[7] 删除目录通过");
    }));
    // 无论成败清理测试目录
    let _ = plugin.remove(&root);
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
    println!("ALL OK");
}

fn write_all(plugin: &std::sync::Arc<fsc_plugin::Plugin>, path: &str, data: &[u8]) {
    let writer = plugin.open_write(path, data.len() as u64).expect("open_write");
    use std::io::Write;
    let mut writer = writer;
    writer.write_all(data).expect("写数据");
    writer.flush().unwrap();
    let cancel = AtomicBool::new(false);
    let done = AtomicU64::new(0);
    writer
        .finish_with(&cancel, &done, 0)
        .expect("finish_with");
    println!("    -> 写入 {path} 完成，done={} / {}", done.load(Ordering::Relaxed), data.len());
}
