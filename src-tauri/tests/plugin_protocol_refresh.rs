//! 协议层回归测试：所有插件都实现了 `refresh` 方法（宿主手动刷新目录时调用，清空插件内部缓存）。
//! 不需要联网/登录：未连接时调用应成功返回（空实现或清空空缓存）；插件 exe 不存在时跳过。

use std::path::PathBuf;

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn all_plugins_support_refresh_without_connection() {
    let dir = manifest().join("../bin/plugins");
    let mut checked = 0usize;
    for id in ["webdav", "lanzou", "tianyi", "aliyun", "quark", "baidu"] {
        let exe = dir.join(format!("fsc-{id}.exe"));
        if !exe.is_file() {
            eprintln!("[skip] {exe:?} 不存在（请先构建插件）");
            continue;
        }
        let data = std::env::temp_dir().join(format!("fsc-refresh-proto-{id}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        let plugin = fsc_plugin::Plugin::spawn_with_data_dir(&exe, &data)
            .unwrap_or_else(|e| panic!("启动 {id} 插件失败：{e}"));
        assert!(!plugin.name().is_empty(), "{id} 的显示名不应为空");
        plugin
            .refresh()
            .unwrap_or_else(|e| panic!("{id} 插件未实现 refresh 方法：{e}"));
        // 对账用的按目录失效：新插件直接支持；旧插件由宿主退回全量 refresh 也能成功。
        plugin
            .invalidate_dir("/云上时光")
            .unwrap_or_else(|e| panic!("{id} 插件 refresh_dir 失败：{e}"));
        // 批量直链预热接口：未连接时各插件（默认空实现/无客户端直接返回）应成功；
        // 若 bin 下仍是未实现该方法的旧插件，这里会失败，提示需要重编插件。
        plugin
            .prefetch_links(&["/云上时光/不存在的文件".to_string()])
            .unwrap_or_else(|e| panic!("{id} 插件 prefetch_links 失败：{e}"));
        checked += 1;
        let _ = std::fs::remove_dir_all(&data);
    }
    if checked == 0 {
        eprintln!("[skip] bin/plugins 下没有插件可执行文件，跳过协议 refresh 回归");
    } else {
        println!("已校验 {checked} 个插件的 refresh 协议方法");
    }
}
