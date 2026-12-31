//! 共享路径与名称规则：桌面端、安卓端、WebDAV 插件统一使用同一套语义。

/// 拼接网盘/本机逻辑路径。
pub fn join_path(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// 规范化路径：去重斜杠、忽略 `.` 段、去掉结尾斜杠（根目录保留为 `/`），
/// 并**拒绝 `..` 路径段**（防路径穿越）。桌面端 `normalize_remote`、安卓端 `normalize` 共用。
pub fn normalize_path(path: &str) -> Result<String, String> {
    let mut out = String::with_capacity(path.len() + 1);
    for segment in path.split('/').filter(|s| !s.is_empty()) {
        if segment == ".." {
            return Err("路径不能包含 ..".to_string());
        }
        if segment == "." {
            continue;
        }
        out.push('/');
        out.push_str(segment);
    }
    if out.is_empty() {
        out.push('/');
    }
    Ok(out)
}

/// 把逻辑 key 拆成（父目录 key, 名称）；根目录不可拆分。
pub fn split_key(key: &str) -> Result<(String, String), String> {
    let norm = normalize_path(key)?;
    if norm == "/" {
        return Err("不能对根目录执行此操作".to_string());
    }
    let pos = norm.rfind('/').unwrap_or(0);
    let parent = if pos == 0 {
        "/".to_string()
    } else {
        norm[..pos].to_string()
    };
    let name = norm[pos + 1..].to_string();
    if name.is_empty() {
        return Err("路径为空".to_string());
    }
    Ok((parent, name))
}

/// 条目名校验：非空、长度上限、不是 `.`/`..`、不含路径分隔符与控制字符。
/// `what` 用于错误提示（如「目录名」「文件名」「名字」）。
pub fn validate_name(name: &str, what: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(format!("{what}不能为空"));
    }
    if name.chars().count() > 255 {
        return Err(format!("{what}太长"));
    }
    if name == "." || name == ".." {
        return Err(format!("{what}不能是 . 或 .."));
    }
    if name.contains(['/', '\\', '\0']) {
        return Err(format!("{what}不能包含 / 或 \\"));
    }
    Ok(())
}
