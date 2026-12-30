//! 真实账号端到端测试：百度网盘（新建/上传/下载/区间读/覆盖/改名/删除/配额）与蓝奏云（目录改名）。
//! 账号从程序数据目录 `bin/data/accounts.json` 读取（密码用内置根密钥解密），
//! 插件数据目录指向 `bin/data/<渠道>`（令牌/配置就在那里）。
//! 默认 `#[ignore]`，手工运行：
//!   cargo test -p fsc-app --test baidu_lanzou_real_e2e -- --ignored --nocapture

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use fsc_core::ReadAt;

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn spawn(exe_name: &str, channel: &str) -> Arc<fsc_plugin::Plugin> {
    let exe = manifest().join("../bin/plugins").join(exe_name);
    let data = manifest().join("../bin/data").join(channel);
    fsc_plugin::Plugin::spawn_with_data_dir(&exe, &data).expect("启动插件")
}

/// 读出某渠道已保存账号（按 accounts.json 顺序，最近登录的在前），返回 (url, username, password)。
fn saved_accounts(channel: &str) -> Vec<(String, String, String)> {
    let root = fsc_core::builtin_root_key();
    let path = manifest().join("../bin/data/accounts.json");
    let text = std::fs::read_to_string(&path).expect("读取 accounts.json");
    let value: serde_json::Value = serde_json::from_str(&text).expect("解析 accounts.json");
    let arr = value["accounts"].as_array().cloned().unwrap_or_default();
    arr.into_iter()
        .filter(|a| a["channel"].as_str() == Some(channel))
        .filter_map(|a| {
            let url = a["url"].as_str()?.to_string();
            let username = a["username"].as_str()?.to_string();
            let hex = a["secret"].as_str()?;
            if hex.len() % 2 != 0 {
                return None;
            }
            let blob: Vec<u8> = (0..hex.len() / 2)
                .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok())
                .collect::<Option<Vec<u8>>>()?;
            let plain = fsc_core::open_blob(&root, url.as_bytes(), &blob).ok()?;
            let password = String::from_utf8(plain).ok()?;
            Some((url, username, password))
        })
        .collect()
}

fn write_all(plugin: &Arc<fsc_plugin::Plugin>, path: &str, data: &[u8]) {
    let mut writer = plugin.open_write(path, data.len() as u64).expect("open_write");
    use std::io::Write;
    writer.write_all(data).expect("写入数据");
    writer.flush().unwrap();
    let cancel = AtomicBool::new(false);
    let done = AtomicU64::new(0);
    writer.finish_with(&cancel, &done, 0).expect("finish");
    // 不支持 upload_resumable 的插件（如蓝奏）同步提交，不会回报 done 进度，这里不强制校验。
    println!(
        "    -> 写入 {path} 完成 {} 字节（进度回调 {}）",
        data.len(),
        done.load(Ordering::Relaxed)
    );
}

fn read_range(plugin: &Arc<fsc_plugin::Plugin>, path: &str, offset: usize, len: usize) -> Vec<u8> {
    let file = plugin.open_read(path).expect("open_read");
    let mut buf = vec![0u8; len];
    file.read_exact_at(offset as u64, &mut buf).expect("read_exact_at");
    buf
}

fn ensure_work_dir(plugin: &Arc<fsc_plugin::Plugin>) -> String {
    let work = "/云上时光".to_string();
    match plugin.stat(&work) {
        Ok(e) if e.kind == fsc_plugin::EntryKind::Dir => {}
        _ => {
            plugin.mkdir(&work).expect("创建工作目录 /云上时光");
        }
    }
    work
}

// ───────────────────────── 百度网盘 ─────────────────────────

#[test]
#[ignore = "真实百度网盘账号：先登录，使用 bin/data/accounts.json 里的百度账号"]
fn baidu_plugin_end_to_end() {
    let accounts = saved_accounts("baidu");
    assert!(!accounts.is_empty(), "accounts.json 里没有百度账号，请先在应用里登录百度网盘");
    let pick = std::env::var("FSC_E2E_BAIDU_UID").ok();
    let picked: Vec<_> = accounts
        .into_iter()
        .filter(|(url, _, _)| match &pick {
            Some(uid) => url == &format!("baidu://{uid}") || url.ends_with(uid.as_str()),
            None => true,
        })
        .collect();
    assert!(!picked.is_empty(), "没有匹配 FSC_E2E_BAIDU_UID 的百度账号");

    let mut failures = Vec::new();
    for (url, username, password) in picked {
        println!("\n===== 百度账号 {url} =====");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            baidu_suite(&url, &username, &password);
        }));
        if let Err(e) = result {
            let msg = if let Some(s) = e.downcast_ref::<String>() {
                s.clone()
            } else if let Some(s) = e.downcast_ref::<&str>() {
                s.to_string()
            } else {
                "未知 panic".to_string()
            };
            println!("账号 {url} 失败：{msg}");
            failures.push(format!("{url}: {msg}"));
        }
    }
    assert!(failures.is_empty(), "失败的百度账号：{failures:#?}");
}

fn baidu_suite(url: &str, username: &str, password: &str) {
    let plugin = spawn("fsc-baidu.exe", "baidu");
    assert!(plugin.supports("read_range"), "应支持区间读取");
    assert!(plugin.supports("write"), "应支持写入");
    assert!(plugin.supports("move"), "应支持 move（.fscindex 原子替换依赖它）");
    assert!(plugin.supports("remove"), "应支持删除");
    assert!(plugin.supports("upload_resumable"), "应支持可续传上传");

    plugin
        .connect_extra(url, username, password, "")
        .expect("连接百度网盘（使用 bin/data/baidu/<uid>.tok 令牌）");
    let name = plugin.account_name().unwrap_or_default();
    println!("[1] 连接成功，账号显示名：{name:?}");

    let work = ensure_work_dir(&plugin);
    let root = format!("{work}/fsc-bd-test-{}", std::process::id());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        plugin.mkdir(&root).expect("创建测试目录");

        // 1) 小文件（模拟索引）+ 5MiB 大文件（跨插件内部 4MiB 分片）
        let idx_path = format!("{root}/.fscindex");
        let idx_v1 = b"baidu-index-first-version-0123456789";
        write_all(&plugin, &idx_path, idx_v1);

        let big: Vec<u8> = (0..5 * 1024 * 1024 + 123u32).map(|i| (i % 251) as u8).collect();
        let big_path = format!("{root}/big.part");
        write_all(&plugin, &big_path, &big);
        println!("[2] 上传完成：.fscindex {}B + big.part {}B", idx_v1.len(), big.len());

        // 2) 列目录 / stat
        let entries = plugin.list(&root).expect("列测试目录");
        let names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
        println!("[3] 目录条目：{names:?}");
        assert!(names.contains(&".fscindex".to_string()), "缺少 .fscindex：{names:?}");
        assert!(names.contains(&"big.part".to_string()), "缺少 big.part：{names:?}");
        let big_entry = entries.iter().find(|e| e.name == "big.part").unwrap();
        assert_eq!(big_entry.size, big.len() as u64, "big.part 大小不一致");
        assert_eq!(plugin.stat(&big_path).unwrap().size, big.len() as u64);
        println!("[3] list/stat 通过");

        // 3) 区间读取：跨 4MiB 分片边界 + 文件末尾 + 小文件整读
        let off = 4 * 1024 * 1024 - 40;
        let got = read_range(&plugin, &big_path, off, 128);
        assert_eq!(&got[..], &big[off..off + 128], "跨 4MiB 边界读取不一致");
        let last = big.len() - 64;
        let got = read_range(&plugin, &big_path, last, 64);
        assert_eq!(&got[..], &big[last..], "末尾读取不一致");
        let got = read_range(&plugin, &idx_path, 0, idx_v1.len());
        assert_eq!(&got[..], &idx_v1[..], "小文件读取不一致");
        println!("[4] Range 读取通过（跨 4MiB 边界、末尾、小文件）");

        // 4) 同路径覆盖写
        let idx_v2 = b"baidu-index-second-version-abcdef";
        write_all(&plugin, &idx_path, idx_v2);
        let entries = plugin.list(&root).expect("覆盖后列目录");
        assert_eq!(entries.len(), 2, "覆盖后目录仍应为 2 项：{:?}", entries.iter().map(|e| &e.name).collect::<Vec<_>>());
        let got = read_range(&plugin, &idx_path, 0, idx_v2.len());
        assert_eq!(&got[..], &idx_v2[..], "覆盖后内容未更新");
        println!("[5] 同路径覆盖写通过");

        // 5) 同名改名（普通文件）
        let renamed = format!("{root}/big-renamed.part");
        plugin.rename(&big_path, &renamed).expect("重命名 big.part");
        assert!(plugin.stat(&big_path).is_err(), "旧路径应不存在");
        assert_eq!(plugin.stat(&renamed).unwrap().size, big.len() as u64);
        let got = read_range(&plugin, &renamed, off, 64);
        assert_eq!(&got[..], &big[off..off + 64], "改名后内容不一致");
        let names: Vec<String> = plugin.list(&root).unwrap().into_iter().map(|e| e.name).collect();
        assert!(!names.contains(&"big.part".to_string()), "列表仍含旧名：{names:?}");
        assert!(names.contains(&"big-renamed.part".to_string()), "列表缺少新名：{names:?}");
        println!("[6] 改名通过");

        // 协议 refresh（宿主刷新按钮）：清插件内部缓存后 dir 列表仍能正确读到改名后的条目
        plugin.refresh().expect("refresh 协议方法应成功");
        let names: Vec<String> = plugin.list(&root).unwrap().into_iter().map(|e| e.name).collect();
        assert!(names.contains(&"big-renamed.part".to_string()), "refresh 后列表缺少改名条目：{names:?}");
        assert!(!names.contains(&"big.part".to_string()), "refresh 后列表仍含旧名：{names:?}");
        println!("[6b] refresh 协议方法通过");

        // 6) 索引原子替换：写 .fscindex.new 后 rename 覆盖 .fscindex
        let tmp_path = format!("{root}/.fscindex.new");
        let idx_v3 = b"baidu-index-third-version-xyz";
        write_all(&plugin, &tmp_path, idx_v3);
        plugin.rename(&tmp_path, &idx_path).expect("rename 覆盖 .fscindex");
        assert!(plugin.stat(&tmp_path).is_err(), ".fscindex.new 应已被替换掉");
        let got = read_range(&plugin, &idx_path, 0, idx_v3.len());
        assert_eq!(&got[..], &idx_v3[..], "索引原子替换后内容不对");
        let names: Vec<String> = plugin.list(&root).unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names.len(), 2, "索引替换后应仍为 2 项：{names:?}");
        println!("[7] .fscindex.new -> .fscindex 覆盖式改名通过");

        // 7) 跨目录移动
        let sub = format!("{root}/sub");
        plugin.mkdir(&sub).expect("建子目录");
        let moved = format!("{sub}/big-renamed.part");
        plugin.rename(&renamed, &moved).expect("跨目录移动");
        assert!(plugin.stat(&renamed).is_err(), "移动后旧路径应不存在");
        assert_eq!(plugin.stat(&moved).unwrap().size, big.len() as u64);
        assert_eq!(plugin.list(&sub).unwrap().len(), 1);
        println!("[8] 跨目录移动通过");

        // 8) 配额
        let q = plugin.quota().expect("quota");
        println!("[9] quota: used={:?} total={:?}", q.used, q.total);

        // 9) 递归删除整个测试目录
        plugin.remove(&root).expect("删除测试目录");
        assert!(plugin.stat(&root).is_err(), "删除后目录仍存在");
        println!("[10] 删除目录通过");
    }));
    // 无论如何清理测试目录（尽力删除残留子项再删根）
    let _ = plugin.remove(&format!("{root}/.fscindex"));
    let _ = plugin.remove(&format!("{root}/.fscindex.new"));
    let _ = plugin.remove(&format!("{root}/big.part"));
    let _ = plugin.remove(&format!("{root}/big-renamed.part"));
    let _ = plugin.remove(&format!("{root}/sub"));
    let _ = plugin.remove(&root);
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
    println!("BAIDU ALL OK");
}

// ───────────────────────── 蓝奏云 ─────────────────────────

#[test]
#[ignore = "真实蓝奏云账号：先登录，使用 bin/data/accounts.json 里的蓝奏账号"]
fn lanzou_rename_end_to_end() {
    let accounts = saved_accounts("lanzou");
    assert!(!accounts.is_empty(), "accounts.json 里没有蓝奏账号，请先在应用里登录蓝奏云");
    let (url, username, password) = accounts.into_iter().next().unwrap();
    println!("===== 蓝奏账号 {url} =====");

    let plugin = spawn("fsc-lanzou.exe", "lanzou");
    plugin
        .connect(&url, &username, &password)
        .expect("连接蓝奏云（使用 accounts.json 中保存的 phpdisk_info）");
    println!("[1] 连接成功");

    let work = ensure_work_dir(&plugin);
    let before = plugin.list(&work).expect("列工作目录");
    println!(
        "[2] 工作目录 {work} 当前共 {} 项（目录 {} / 文件 {}）",
        before.len(),
        before.iter().filter(|e| e.kind == fsc_plugin::EntryKind::Dir).count(),
        before.iter().filter(|e| e.kind == fsc_plugin::EntryKind::File).count()
    );

    let tag = format!("fsc-lz-ren-{}", std::process::id());
    let old_dir = format!("{work}/{tag}");
    let new_name = format!("{tag}-新名");
    let new_dir = format!("{work}/{new_name}");
    let dup_dir = format!("{work}/{tag}-另一目录");

    // 清理上次可能残留（先删目录里的子文件，再删目录）
    let cleanup = |plugin: &Arc<fsc_plugin::Plugin>| {
        for f in ["ren-file", "ren-file-new"] {
            let _ = plugin.remove(&format!("{new_dir}/{f}"));
            let _ = plugin.remove(&format!("{old_dir}/{f}"));
        }
        for p in [&new_dir, &old_dir, &dup_dir] {
            let _ = plugin.remove(p);
        }
    };
    cleanup(&plugin);

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // 1) 建目录并确认存在
        plugin.mkdir(&old_dir).expect("创建测试目录");
        assert_eq!(plugin.stat(&old_dir).expect("stat 新目录").kind, fsc_plugin::EntryKind::Dir);
        let names = |plugin: &Arc<fsc_plugin::Plugin>, dir: &str| -> Vec<String> {
            plugin.list(dir).unwrap().into_iter().map(|e| e.name).collect()
        };
        assert!(names(&plugin, &work).contains(&tag), "工作目录列表缺少新建目录");
        println!("[3] 创建目录 {tag} 成功，已出现在工作目录列表");

        // 2) 目录改名（task=4）
        plugin
            .rename(&old_dir, &new_dir)
            .expect("蓝奏云目录改名（task=4）");
        assert!(plugin.stat(&old_dir).is_err(), "改名后旧目录仍存在");
        assert_eq!(
            plugin.stat(&new_dir).expect("stat 改名后目录").kind,
            fsc_plugin::EntryKind::Dir,
            "改名后新目录不可用"
        );
        let list = names(&plugin, &work);
        assert!(!list.contains(&tag), "改名后列表仍含旧名：{}", list.join(","));
        assert!(list.contains(&new_name), "改名后列表缺少新名：{}", list.join(","));
        println!("[4] 目录改名 {tag} -> {new_name} 通过（rename 内部已清缓存，stat/list 立即可见）");

        // 协议 refresh（宿主刷新按钮）：显式清空插件内部目录/列表缓存后再 stat/list 仍正确
        plugin.refresh().expect("refresh 协议方法应成功");
        assert_eq!(
            plugin.stat(&new_dir).expect("refresh 后 stat 新目录").kind,
            fsc_plugin::EntryKind::Dir
        );
        assert!(names(&plugin, &work).contains(&new_name), "refresh 后工作目录列表缺少新名");
        println!("[4b] refresh 协议方法通过");

        // 3) 改到已存在的目录名应报错且不影响原目录
        plugin.mkdir(&dup_dir).expect("创建第二个目录");
        let err = plugin
            .rename(&new_dir, &dup_dir)
            .expect_err("改到已存在目录名应失败");
        println!("[5] 目标已存在时报错符合预期：{err}");
        assert!(err.contains("目录已存在"), "错误文案不含「目录已存在」：{err}");
        assert_eq!(plugin.stat(&new_dir).unwrap().kind, fsc_plugin::EntryKind::Dir, "原目录应保持不变");
        assert_eq!(plugin.stat(&dup_dir).unwrap().kind, fsc_plugin::EntryKind::Dir, "已存在目录应保持不变");
        plugin.remove(&dup_dir).expect("删除第二个目录");

        // 4) 文件改名（task=46，普通账号应为会员限制报错；会员账号则应成功）
        let file_old = format!("{new_dir}/ren-file");
        write_all(&plugin, &file_old, b"lanzou-rename-file-test");
        match plugin.rename(&file_old, &format!("{new_dir}/ren-file-new")) {
            Ok(()) => {
                assert!(plugin.stat(&file_old).is_err(), "文件改名后旧名仍存在");
                let got = read_range(&plugin, &format!("{new_dir}/ren-file-new"), 0, 24);
                assert_eq!(&got[..], b"lanzou-rename-file-test");
                println!("[6] 文件改名（task=46）成功，账号具备会员权限");
                let _ = plugin.remove(&format!("{new_dir}/ren-file-new"));
            }
            Err(e) => {
                println!("[6] 文件改名（task=46）按预期失败（普通账号会员限制）：{e}");
                assert!(plugin.stat(&file_old).is_ok(), "文件改名失败后旧文件应仍存在");
                plugin.remove(&file_old).expect("删除测试文件");
            }
        }

        // 5) 删除改名后的目录
        plugin.remove(&new_dir).expect("删除改名后的目录");
        assert!(plugin.stat(&new_dir).is_err(), "删除后目录仍存在");
        let list = names(&plugin, &work);
        assert!(!list.contains(&new_name), "删除后列表仍含该目录");
        println!("[7] 删除改名后的目录通过");
    }));

    // 清理残留
    cleanup(&plugin);
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
    println!("LANZOU RENAME ALL OK");
}
