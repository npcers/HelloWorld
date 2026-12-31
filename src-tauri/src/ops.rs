//! 本机文件操作：列目录（读目录索引）、改名（只改索引）、删除、新建目录、读文本、系统打开。

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fsc_core::{export_name, random_name, EntryKind, RootKey};

use crate::file::FileLoc;
use crate::index::{self, IndexEntry, IndexFile};

pub const TEXT_LIMIT: u64 = 256 * 1024;
pub const IMAGE_MAX_FILE: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct LocalEntry {
    /// 物理 key：目录 = 物理目录路径；文件 = 第一个物理分片路径
    pub key: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub mime: String,
    /// 目录索引中的原始条目（缩略图/文件读取用）
    pub entry: IndexEntry,
}

/// 按扩展名与 mime 判断前端用哪种预览方式。
pub fn media_kind(mime: &str, name: &str) -> &'static str {
    if mime.starts_with("image/") {
        return "image";
    }
    if mime.starts_with("video/") {
        return "video";
    }
    if looks_like_text(mime, name) {
        return "text";
    }
    "other"
}

pub fn looks_like_text(mime: &str, name: &str) -> bool {
    if mime.starts_with("text/")
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/sql"
                | "application/toml"
                | "application/yaml"
                | "application/x-yaml"
                | "application/x-sh"
        )
    {
        return true;
    }
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "txt"
            | "md"
            | "log"
            | "csv"
            | "json"
            | "xml"
            | "yml"
            | "yaml"
            | "toml"
            | "ini"
            | "cfg"
            | "conf"
            | "properties"
            | "env"
            | "rs"
            | "py"
            | "js"
            | "ts"
            | "tsx"
            | "jsx"
            | "html"
            | "htm"
            | "css"
            | "sql"
            | "sh"
            | "bat"
            | "ps1"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "java"
            | "go"
            | "kt"
            | "swift"
            | "gradle"
    )
}

/// 列本机目录：直接读该目录的 `.fscindex`，不再扫描文件系统。
pub fn list_local(dir: &Path, root: &RootKey) -> Result<Vec<LocalEntry>, String> {
    if !dir.is_dir() {
        return Err(match std::fs::metadata(dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "目录不存在".to_string(),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                "没有权限访问这个目录".to_string()
            }
            _ => format!("无法打开目录：{}", dir.display()),
        });
    }
    // 自愈回写也要在全局锁内「重读 → 剔除 → 保存」：否则列目录会拿旧快照覆盖并行加密/复制刚并入的新条目。
    let index = {
        let _guard = index::lock_mutations();
        let mut index = index::load_local(dir, root)?;
        // 自愈：物理文件/目录被外部删除后，索引里的残留条目直接剔除，避免界面显示打不开的幽灵条目。
        let before = index.entries.len();
        index.entries.retain(|entry| {
            if entry.is_dir() {
                dir.join(&entry.phys).is_dir()
            } else {
                !entry.parts.is_empty() && entry.parts.iter().all(|p| dir.join(p).is_file())
            }
        });
        if index.entries.len() != before {
            let _ = index::save_local(dir, root, &index);
        }
        // 旧索引缺少目录总大小：列目录时一次性补齐（之后直接读已存的 dir_size）。
        if index::fill_dir_sizes_local(dir, root).is_ok() {
            if let Ok(fresh) = index::load_local(dir, root) {
                index = fresh;
            }
        }
        index
    };
    let mut out = Vec::with_capacity(index.entries.len());
    for entry in index.entries {
        let is_dir = entry.is_dir();
        let key = entry.local_key(dir);
        let mime = if is_dir {
            String::new()
        } else {
            entry.mime_or_guess()
        };
        out.push(LocalEntry {
            key,
            name: entry.name.clone(),
            is_dir,
            size: if is_dir {
                entry.dir_size.unwrap_or(0)
            } else {
                entry.size
            },
            mtime: entry.mtime,
            mime,
            entry,
        });
    }
    sort_entries(&mut out);
    Ok(out)
}

/// 目录在前；同级按名称。
pub fn sort_entries(entries: &mut [LocalEntry]) {
    entries.sort_by(|a, b| {
        (a.is_dir == false)
            .cmp(&(b.is_dir == false))
            .then(a.name.cmp(&b.name))
    });
}

pub fn mtime_of(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or_else(now_secs)
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 校验新名字（改名、新建目录共用；规则与安卓端共享同一实现）。
pub fn validate_name(name: &str) -> Result<(), String> {
    fsc_index::validate_name(name, "名字")
}

/// 重命名：只改父目录 `.fscindex` 里该条目的原名，完全不碰密文文件内容（任意大小都是瞬间完成）。
pub fn rename_local(key: &Path, _is_dir: bool, new_name: &str, root: &RootKey) -> Result<String, String> {
    let new_name = new_name.trim();
    validate_name(new_name)?;
    let _guard = index::lock_mutations();
    let (parent, mut index, pos) = index::find_local(key, root)?;
    if index
        .entries
        .iter()
        .enumerate()
        .any(|(i, e)| i != pos && index::name_taken(std::slice::from_ref(e), new_name))
    {
        return Err(format!("已存在同名条目：{new_name}"));
    }
    index.entries[pos].name = new_name.to_string();
    index::save_local(&parent, root, &index)?;
    Ok(format!("已重命名为 {new_name}"))
}

fn remove_entry_files(parent: &Path, entry: &IndexEntry) -> Result<(), String> {
    if entry.is_dir() {
        let dir = parent.join(&entry.phys);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("{}：{e}", entry.name)),
        }
    } else {
        let mut first_error = None;
        for part in &entry.parts {
            if let Err(e) = std::fs::remove_file(parent.join(part)) {
                if e.kind() != std::io::ErrorKind::NotFound && first_error.is_none() {
                    first_error = Some(format!("{}：{e}", entry.name));
                }
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// 删除条目（文件删全部分片，目录整棵删掉），并同步从父目录索引移除。
pub fn delete_paths(items: &[(String, bool)], root: &RootKey) -> Result<String, String> {
    let mut done = 0usize;
    let mut first_error = None;
    for (key, _is_dir) in items {
        let path = Path::new(key);
        let result = (|| -> Result<(), String> {
            let _guard = index::lock_mutations();
            let (parent, mut index, pos) = index::find_local(path, root)?;
            let entry = index.entries[pos].clone();
            if entry.is_dir() {
                // 同目录复制出来的目录条目共享同一物理目录：还有别的条目引用时不删物理内容。
                let shared = index
                    .entries
                    .iter()
                    .enumerate()
                    .any(|(i, e)| i != pos && e.is_dir() && e.phys == entry.phys);
                if !shared {
                    remove_entry_files(&parent, &entry)?;
                }
            } else {
                // 同目录复制出来的文件条目共享同一批分片名：逐分片判断是否仍被其他条目引用，
                // 只有最后一个引用被删时才真正删物理分片。
                let shared_parts: HashSet<&String> = index
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(i, e)| *i != pos && !e.is_dir())
                    .flat_map(|(_, e)| e.parts.iter())
                    .collect();
                let mut first_error = None;
                for part in &entry.parts {
                    if shared_parts.contains(part) {
                        continue;
                    }
                    if let Err(e) = std::fs::remove_file(parent.join(part)) {
                        if e.kind() != std::io::ErrorKind::NotFound && first_error.is_none() {
                            first_error = Some(format!("{}：{e}", entry.name));
                        }
                    }
                }
                if let Some(e) = first_error {
                    return Err(e);
                }
            }
            index.entries.remove(pos);
            index::save_local(&parent, root, &index)
        })();
        match result {
            Ok(()) => done += 1,
            Err(e) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
    }
    match first_error {
        Some(e) => Err(format!("已删除 {done} 个，失败：{e}")),
        None => Ok(format!("已删除 {done} 个条目")),
    }
}

/// 新建一个加密目录：物理目录名随机，原名只记录在父目录索引里；新目录内放一个空索引。
pub fn create_dir_local(dir: &Path, name: &str, root: &RootKey) -> Result<String, String> {
    let name = name.trim();
    validate_name(name)?;
    let _guard = index::lock_mutations();
    let mut index = index::load_local(dir, root)?;
    if index::name_taken(&index.entries, name) {
        return Err(format!("已存在同名条目：{name}"));
    }
    let phys = random_name();
    let path = dir.join(&phys);
    std::fs::create_dir(&path).map_err(|e| format!("创建目录失败：{e}"))?;
    if let Err(e) = index::save_local(&path, root, &IndexFile::default()) {
        let _ = std::fs::remove_dir(&path);
        return Err(e);
    }
    index.entries.push(IndexEntry {
        name: name.to_string(),
        kind: EntryKind::Dir,
        phys: phys.clone(),
        parts: Vec::new(),
        size: 0,
        mtime: now_secs(),
        mime: None,
        phys_base: None,
        dir_size: None,
});
    if let Err(e) = index::save_local(dir, root, &index) {
        let _ = std::fs::remove_dir_all(&path);
        return Err(e);
    }
    Ok(format!("已新建目录：{name}"))
}

/// 去掉 Windows canonicalize 的 `\\?\` / `\\?\UNC\` 前缀，便于展示与解析。
fn clean_display_path(raw: &str) -> PathBuf {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        PathBuf::from(s)
    }
}

fn display_dir_name(parent: &Path, phys: &str, root: &RootKey, fallback: &str) -> String {
    if let Ok(index) = index::load_local(parent, root) {
        if let Some(entry) = index
            .entries
            .iter()
            .find(|e| e.is_dir() && e.phys == phys)
        {
            return entry.name.clone();
        }
    }
    fallback.to_string()
}

/// 物理目录路径 → 解密后的显示路径：逐级用父目录索引里的原名替换物理目录名。
pub fn local_display_path(dir: &Path, root: &RootKey) -> String {
    let cleaned = clean_display_path(&dir.to_string_lossy());
    let mut prefix = String::new();
    let mut physical = PathBuf::new();
    let mut labels: Vec<String> = Vec::new();
    for comp in cleaned.components() {
        match comp {
            std::path::Component::Prefix(p) => {
                prefix.push_str(&p.as_os_str().to_string_lossy());
                physical.push(comp.as_os_str());
            }
            std::path::Component::RootDir => {
                prefix.push('\\');
                physical.push(comp.as_os_str());
            }
            std::path::Component::Normal(seg) => {
                let parent = physical.clone();
                physical.push(seg);
                let fallback = seg.to_string_lossy().into_owned();
                labels.push(display_dir_name(&parent, &fallback, root, &fallback));
            }
            _ => {}
        }
    }
    if labels.is_empty() {
        return if prefix.is_empty() {
            cleaned.to_string_lossy().into_owned()
        } else {
            prefix
        };
    }
    let mut out = prefix;
    for (index, label) in labels.iter().enumerate() {
        if index > 0 {
            out.push('\\');
        }
        out.push_str(label);
    }
    out
}

/// 本机空间在侧边栏显示用的「最后一层明文根目录」名：
/// 从当前物理目录往上走，若当前目录本身是加密目录（父目录 .fscindex 里能找到它的物理名）就继续上溯，
/// 直到遇到普通明文目录（例如 分裂\6fe3...\... 最终得到「分裂」）。
pub fn local_space_label(dir: &Path, root: &RootKey) -> String {
    let mut cur = clean_display_path(&dir.to_string_lossy());
    loop {
        let Some(parent) = cur.parent() else { break };
        let Some(name) = cur.file_name().and_then(|n| n.to_str()) else { break };
        if name.is_empty() {
            break;
        }
        let encrypted = index::load_local(parent, root)
            .ok()
            .map(|idx| {
                idx.entries
                    .iter()
                    .any(|e| e.is_dir() && e.phys.eq_ignore_ascii_case(name))
            })
            .unwrap_or(false);
        if encrypted {
            cur = parent.to_path_buf();
        } else {
            break;
        }
    }
    cur.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| cur.to_string_lossy().into_owned())
}

/// 解密后的显示路径 → 实际物理路径（输入框「转到」用）。
pub fn resolve_local_display_path(input: &Path, root: &RootKey) -> Result<String, String> {
    let cleaned = clean_display_path(&input.to_string_lossy());
    if let Ok(canon) = std::fs::canonicalize(&cleaned) {
        if canon.is_dir() {
            return Ok(canon.to_string_lossy().into_owned());
        }
        return Err(format!("不是目录：{}", cleaned.display()));
    }
    let mut physical = PathBuf::new();
    let mut resolved = false;
    for comp in cleaned.components() {
        match comp {
            std::path::Component::Prefix(p) => {
                physical.push(p.as_os_str());
            }
            std::path::Component::RootDir => {
                let mut joined = physical.as_os_str().to_string_lossy().into_owned();
                joined.push('\\');
                physical = PathBuf::from(joined);
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                physical.push("..");
            }
            std::path::Component::Normal(seg) => {
                let seg_text = seg.to_string_lossy().into_owned();
                let literal = physical.join(seg);
                if literal.is_dir() {
                    physical = literal;
                    resolved = true;
                    continue;
                }
                if !physical.is_dir() {
                    return Err(format!("找不到目录：{}", physical.display()));
                }
                let index = index::load_local(&physical, root)
                    .map_err(|e| format!("找不到目录：{seg_text}（{e}）"))?;
                let found = index
                    .entries
                    .iter()
                    .find(|e| e.is_dir() && e.name == seg_text)
                    .map(|e| physical.join(&e.phys));
                match found {
                    Some(path) => {
                        physical = path;
                        resolved = true;
                    }
                    None => return Err(format!("找不到目录：{seg_text}")),
                }
            }
        }
    }
    if resolved && physical.is_dir() {
        Ok(physical.to_string_lossy().into_owned())
    } else {
        Err(format!("目录不存在：{}", cleaned.display()))
    }
}

/// 读文本预览（最多 256 KiB）。
pub fn read_text_local(key: &Path, root: &RootKey) -> Result<(String, bool), String> {
    let (parent, index, pos) = index::find_local(key, root)?;
    let entry = index.entries[pos].clone();
    if entry.is_dir() {
        return Err("这是目录，不能按文本读取".to_string());
    }
    let file = FileLoc::Local { parent, entry }.open(root)?;
    let (buf, truncated) = file.read_prefix(TEXT_LIMIT as usize)?;
    Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

pub(crate) fn temp_open_path(name: &str) -> PathBuf {
    let mut path = std::env::temp_dir().join(format!(
        "fsc-open-{}-{}",
        std::process::id(),
        random_name()
    ));
    // 带上原始扩展名，系统程序才认得出类型。
    if let Some(ext) = name
        .rsplit_once('.')
        .map(|(_, ext)| ext)
        .filter(|ext| {
            !ext.is_empty() && ext.len() <= 16 && ext.chars().all(|c| c.is_ascii_alphanumeric())
        })
    {
        path.set_extension(ext);
    }
    path
}

/// 解密到本机临时文件，再用系统默认程序打开。临时文件留到下次启动时清掉。
pub fn open_with_system_local(key: &Path, name: &str, root: &RootKey) -> Result<String, String> {
    let (parent, index, pos) = index::find_local(key, root)?;
    let entry = index.entries[pos].clone();
    if entry.is_dir() {
        return Err("目录不能用系统程序打开".to_string());
    }
    let file = FileLoc::Local { parent, entry }.open(root)?;
    let path = temp_open_path(name);
    let result = (|| -> Result<(), String> {
        let sink = std::fs::File::create(&path).map_err(|e| e.to_string())?;
        let mut sink = std::io::BufWriter::new(sink);
        file.decrypt_to(&mut sink)?;
        sink.flush().map_err(|e| e.to_string())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    spawn_open(&path)?;
    Ok(format!("已用系统程序打开 {name}"))
}

#[cfg(windows)]
pub(crate) fn spawn_open(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    // 直接调 ShellExecuteW，不经过 cmd 解析：URL 里的 & 等元字符不会被当成命令分隔符。
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut core::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show_cmd: i32,
        ) -> *mut core::ffi::c_void;
    }
    const SW_SHOWNORMAL: i32 = 1;
    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }
    let operation = wide(std::ffi::OsStr::new("open"));
    let target = wide(path.as_os_str());
    // 返回值大于 32 表示成功。
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if result > 32 {
        Ok(())
    } else {
        Err(format!("启动系统程序失败（错误码 {result}）"))
    }
}

#[cfg(not(windows))]
pub(crate) fn spawn_open(path: &Path) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("启动系统程序失败：{e}"))
}

/// 启动时清掉上次留给系统程序的明文临时文件（两小时以前的）。
pub fn cleanup_open_temps() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let cutoff = SystemTime::now() - Duration::from_secs(2 * 3600);
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("fsc-open-") {
            continue;
        }
        if entry
            .metadata()
            .and_then(|md| md.modified())
            .is_ok_and(|time| time < cutoff)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 导出的落盘名：先按 Windows 规则改写（export_name），再避开已有文件与本批已占用的名字。
pub fn export_path(dir: &Path, name: &str, taken: &mut HashSet<String>) -> PathBuf {
    let base = export_name(name);
    let (stem, ext) = match base.rfind('.') {
        Some(pos) if pos > 0 => (base[..pos].to_string(), base[pos..].to_string()),
        _ => (base.clone(), String::new()),
    };
    let mut candidate = base;
    let mut n = 2u32;
    loop {
        let path = dir.join(&candidate);
        if !path.exists() && taken.insert(candidate.clone()) {
            return path;
        }
        candidate = format!("{stem}（{n}）{ext}");
        n += 1;
        if n > 9_999 {
            let fallback = format!("{stem}-{}{ext}", random_name());
            taken.insert(fallback.clone());
            return dir.join(fallback);
        }
    }
}

/// 同一本机空间内的索引级复制/移动：
/// - 移动：物理分片/目录直接 `rename` 到目标目录（同卷瞬时、不读写内容）；同目录内只改名字。
/// - 复制：文件分片用 `hard_link` 在目标目录建硬链接共享同一物理数据（不拷贝、不额外占空间）；
///   删除任一链接只减引用，最后一份删除才真正释放磁盘块。目录递归建新随机目录 + 硬链接文件。
/// 返回 `Ok(Some(摘要))` 表示完成；`Ok(None)` 表示需要退回普通中转复制（如跨卷等）；
/// `Err` 为名称等确定性错误。
pub fn index_transfer_local(
    items: &[(String, bool)],
    dest_dir: &Path,
    cut: bool,
    root: &RootKey,
) -> Result<Option<String>, String> {
    let _guard = index::lock_mutations();
    let dest_parent = dest_dir.to_path_buf();
    if !dest_parent.is_dir() {
        return Err(format!("目标目录不存在：{}", dest_parent.display()));
    }
    let mut dest_index = index::load_local(&dest_parent, root)?;
    let mut used: HashSet<String> = dest_index.entries.iter().map(|e| e.name.trim().to_lowercase()).collect();
    let unique = |used: &mut HashSet<String>, name: &str, is_dir: bool| -> String {
        if used.insert(name.trim().to_lowercase()) {
            return name.to_string();
        }
        let (stem, ext) = if is_dir {
            (name, "")
        } else {
            match name.rfind('.') {
                Some(p) if p > 0 => (&name[..p], &name[p..]),
                _ => (name, ""),
            }
        };
        for n in 2..10_000u32 {
            let cand = format!("{stem}（{n}）{ext}");
            if used.insert(cand.trim().to_lowercase()) {
                return cand;
            }
        }
        name.to_string()
    };
    // 递归复制一个目录（物理目录 src_real → 新随机目录 dest_parent/<new_phys>），文件用硬链接。
    fn copy_dir_tree(src_real: &Path, dest_parent: &Path, root: &RootKey, depth: usize) -> Result<(String, IndexFile), String> {
        if depth > 64 {
            return Err("目录层级过深".to_string());
        }
        let src_idx = index::load_local(src_real, root)?;
        let phys = fsc_core::random_name();
        let new_dir = dest_parent.join(&phys);
        std::fs::create_dir(&new_dir).map_err(|e| format!("创建目录失败：{e}"))?;
        let mut child = IndexFile::default();
        let rollback = |new_dir: &Path| {
            let _ = std::fs::remove_dir_all(new_dir);
        };
        for e in src_idx.entries {
            if e.is_dir() {
                match copy_dir_tree(&src_real.join(&e.phys), &new_dir, root, depth + 1) {
                    Ok((cphys, cidx)) => {
                        let cdir = new_dir.join(&cphys);
                        if let Err(err) = index::save_local(&cdir, root, &cidx) {
                            rollback(&new_dir);
                            return Err(err);
                        }
                        child.entries.push(IndexEntry { phys: cphys, ..e });
                    }
                    Err(err) => {
                        rollback(&new_dir);
                        return Err(err);
                    }
                }
            } else {
                let mut new_entry = e.clone();
                for p in &e.parts {
                    let src = src_real.join(p);
                    let dst = new_dir.join(p);
                    if let Err(err) = std::fs::hard_link(&src, &dst) {
                        rollback(&new_dir);
                        return Err(format!("HARDLINK_FALLBACK:{err}"));
                    }
                }
                // 硬链接不能跨卷；同卷成功。保留原分片名（随机唯一）。
                let _ = &mut new_entry;
                child.entries.push(new_entry);
            }
        }
        Ok((phys, child))
    }
    let mut done = 0usize;
    let mut fallback = false;
    let mut same_dir_changed = false;
    for (key, _is_dir) in items {
        let key_path = Path::new(key);
        let (src_parent, mut src_index, pos) = index::find_local(key_path, root)?;
        let entry = src_index.entries[pos].clone();
        if src_parent == dest_parent && cut {
            // 同目录内移动 = 只改名字，不碰物理文件。
            let new_name = unique(&mut used, &entry.name, entry.is_dir());
            dest_index.entries.retain(|e| !(e.kind == entry.kind && e.name == entry.name && e.phys == entry.phys && e.parts == entry.parts));
            let mut moved = entry.clone();
            moved.name = new_name;
            dest_index.entries.push(moved);
            done += 1;
            same_dir_changed = true;
            continue;
        }
        let new_name = unique(&mut used, &entry.name, entry.is_dir());
        if cut {
            // 移动：把物理目录或分片 rename 到目标目录（同卷瞬时；跨卷失败则退回中转）。
            if entry.is_dir() {
                let src_dir = src_parent.join(&entry.phys);
                let dst_dir = dest_parent.join(&entry.phys);
                if dst_dir.exists() || std::fs::rename(&src_dir, &dst_dir).is_err() {
                    fallback = true;
                    let _ = unique(&mut HashSet::new(), "x", true);
                    continue;
                }
            } else {
                let mut moved_parts = Vec::new();
                let mut ok = true;
                for p in &entry.parts {
                    let src = src_parent.join(p);
                    let dst = dest_parent.join(p);
                    if dst.exists() || std::fs::rename(&src, &dst).is_err() {
                        ok = false;
                        break;
                    }
                    moved_parts.push(src);
                }
                if !ok {
                    // 回滚已移动的分片
                    for src in &moved_parts {
                        if let Some(name) = src.file_name() {
                            let _ = std::fs::rename(dest_parent.join(name), src);
                        }
                    }
                    fallback = true;
                    continue;
                }
            }
            let mut moved = entry.clone();
            moved.name = new_name.clone();
            src_index.entries.remove(pos);
            dest_index.entries.push(moved);
            // 目标先保存再删源；源失败则回滚目标
            index::save_local(&dest_parent, root, &dest_index)?;
            if let Err(e) = index::save_local(&src_parent, root, &src_index) {
                dest_index.entries.retain(|e| e.name != new_name);
                let _ = index::save_local(&dest_parent, root, &dest_index);
                return Err(e);
            }
            done += 1;
        } else {
            if entry.is_dir() {
                let src_dir = src_parent.join(&entry.phys);
                match copy_dir_tree(&src_dir, &dest_parent, root, 0) {
                    Ok((phys, child)) => {
                        let cdir = dest_parent.join(&phys);
                        if let Err(e) = index::save_local(&cdir, root, &child) {
                            let _ = std::fs::remove_dir_all(&cdir);
                            return Err(e);
                        }
                        let mut copy = entry.clone();
                        copy.name = new_name;
                        copy.phys = phys;
                        dest_index.entries.push(copy);
                        index::save_local(&dest_parent, root, &dest_index)?;
                        done += 1;
                    }
                    Err(e) if e.starts_with("HARDLINK_FALLBACK:") => {
                        fallback = true;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            } else {
                // 复制文件：目标目录里建硬链接。同目录复制（src_parent == dest_parent）必须为
                // 新条目分配新的分片名，否则两个条目会共用同一个物理 key（索引里无法区分、删除互相影响）。
                let same_dir = src_parent == dest_parent;
                let mut new_parts: Vec<String> = Vec::with_capacity(entry.parts.len());
                let mut linked: Vec<PathBuf> = Vec::new();
                let mut ok = true;
                for p in &entry.parts {
                    let src = src_parent.join(p);
                    let dst_name = if same_dir { fsc_core::random_name() } else { p.clone() };
                    let dst = dest_parent.join(&dst_name);
                    if dst.exists() || std::fs::hard_link(&src, &dst).is_err() {
                        ok = false;
                        break;
                    }
                    linked.push(dst);
                    new_parts.push(dst_name);
                }
                if !ok {
                    for dst in &linked {
                        let _ = std::fs::remove_file(dst);
                    }
                    fallback = true;
                    continue;
                }
                let mut copy = entry.clone();
                copy.name = new_name;
                copy.parts = new_parts;
                dest_index.entries.push(copy);
                index::save_local(&dest_parent, root, &dest_index)?;
                done += 1;
            }
        }
    }
    if done == 0 && fallback {
        return Ok(None);
    }
    // 同目录复制/改名只改了内存里的目标索引，循环结束统一落盘（否则操作等于没发生）。
    if same_dir_changed {
        index::save_local(&dest_parent, root, &dest_index)?;
    }
    Ok(Some(if cut {
        format!("已移动 {done} 项（索引级，未复制数据）")
    } else {
        format!("已复制 {done} 项（索引级，硬链接共享密文）")
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_resolve_encrypted_local_dir() {
        let root = fsc_core::builtin_root_key();
        let base = std::env::temp_dir().join(format!("fsc-app-display-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        create_dir_local(&base, "原目录A", &root).unwrap();
        let index = index::load_local(&base, &root).unwrap();
        let inner = base.join(&index.entries[0].phys);
        assert!(inner.is_dir());
        let expected_display = format!("{}\\原目录A", local_display_path(&base, &root));
        assert_eq!(local_display_path(&inner, &root), expected_display);
        let resolved = resolve_local_display_path(Path::new(&expected_display), &root).unwrap();
        assert_eq!(
            std::fs::canonicalize(&resolved).unwrap(),
            std::fs::canonicalize(&inner).unwrap()
        );
        let literal = resolve_local_display_path(&inner, &root).unwrap();
        assert_eq!(
            std::fs::canonicalize(&literal).unwrap(),
            std::fs::canonicalize(&inner).unwrap()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rename_only_touches_index() {
        let root = fsc_core::builtin_root_key();
        let base = std::env::temp_dir().join(format!("fsc-app-rename-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        create_dir_local(&base, "旧目录名", &root).unwrap();
        let idx = index::load_local(&base, &root).unwrap();
        let key = idx.entries[0].local_key(&base);
        rename_local(&key, true, "新目录名", &root).unwrap();
        let listed = list_local(&base, &root).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "新目录名");
        assert_eq!(listed[0].key, key);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn export_path_does_not_overwrite() {
        let dir = std::env::temp_dir().join(format!("fsc-app-opstest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut taken = HashSet::new();
        assert_eq!(export_path(&dir, "报告.txt", &mut taken), dir.join("报告.txt"));
        std::fs::write(dir.join("报告.txt"), b"x").unwrap();
        assert_eq!(export_path(&dir, "报告.txt", &mut taken), dir.join("报告（2）.txt"));
        assert_eq!(export_path(&dir, "a:b?c.txt", &mut taken), dir.join("a_b_c.txt"));
        assert_eq!(export_path(&dir, "CON", &mut taken), dir.join("_CON"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn validate_name_rejects_bad_names() {
        for bad in ["", "  ", ".", "..", "a/b", "a\\b"] {
            assert!(validate_name(bad).is_err(), "{bad:?} 不该通过");
        }
        assert!(validate_name("名字.txt").is_ok());
    }

    #[test]
    fn recognises_text_by_type_or_extension() {
        assert!(looks_like_text("text/plain", "x"));
        assert!(looks_like_text("application/octet-stream", "note.md"));
        assert!(!looks_like_text("application/octet-stream", "a.bin"));
    }
}

#[cfg(test)]
mod batch_b_local_tests {
    use super::*;
    use crate::transfer::{run_encrypt, Checkpoint, Destination, Progress};
    use fsc_core::{EncryptOptions, DEFAULT_CHUNK_SIZE};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fsc-ops-b-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read_local_file(parent: &Path, entry: &IndexEntry, root: &RootKey) -> Vec<u8> {
        let file = crate::file::FileLoc::Local {
            parent: parent.to_path_buf(),
            entry: entry.clone(),
        }
        .open(root)
        .unwrap();
        let mut out = Vec::new();
        file.decrypt_to(&mut out).unwrap();
        out
    }

    /// 本机索引级复制（硬链接共享密文）→ 删除源后副本仍可读；剪切（同卷 rename）后数据可读；
    /// 同目录复制自动改名为「（2）」、同目录剪切只改索引名；目录复制递归建新物理目录+硬链接，
    /// 删除原目录后副本完整保留。
    #[test]
    fn local_index_copy_hardlink_refcount_and_cut() {
        let base = temp_dir("copy");
        let input = base.join("input");
        let src = base.join("src");
        std::fs::create_dir_all(input.join("docs")).unwrap();
        let big: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(input.join("docs/报告.bin"), &big).unwrap();
        let root = RootKey::from_bytes([21u8; 32]);
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        run_encrypt(
            &[input.join("docs")],
            &Destination::Local(src.clone()),
            &root,
            &opts,
            1200, // 小分片：3000 字节拆成 3 个物理分片
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();

        // 找到源「docs」目录与里面的文件条目
        let src_root_idx = index::load_local(&src, &root).unwrap();
        let docs_entry = src_root_idx.entries[0].clone();
        assert_eq!(docs_entry.name, "docs");
        let docs_dir = src.join(&docs_entry.phys);
        let docs_idx = index::load_local(&docs_dir, &root).unwrap();
        let file_entry = docs_idx.entries[0].clone();
        assert_eq!(file_entry.name, "报告.bin");
        assert_eq!(file_entry.parts.len(), 3, "3000B / 1200B 应拆成 3 个物理分片");
        let file_key = file_entry.local_key(&docs_dir);
        let parts = file_entry.parts.clone();

        // 复制到另一个目录：索引级硬链接，不改名
        let dest_same = temp_dir("copy-same");
        std::fs::create_dir_all(dest_same.join("副本")).unwrap();
        let printed = index_transfer_local(
            &[(file_key.to_string_lossy().into_owned(), false)],
            &dest_same.join("副本"),
            false,
            &root,
        )
        .unwrap()
        .expect("跨目录复制应成功");
        assert!(printed.contains("索引级"), "{printed}");
        let copy_idx = index::load_local(&dest_same.join("副本"), &root).unwrap();
        let copy_entry = copy_idx.entries[0].clone();
        assert_eq!(copy_entry.name, "报告.bin");
        assert_eq!(copy_entry.parts, parts, "复制条目应与源共享分片名（硬链接）");
        assert_eq!(read_local_file(&dest_same.join("副本"), &copy_entry, &root), big);

        // 同目录再复制一份：自动改名为「报告（2）.bin」，两个条目共享同一批分片名
        let dup_msg = index_transfer_local(
            &[(copy_entry.local_key(&dest_same.join("副本")).to_string_lossy().into_owned(), false)],
            &dest_same.join("副本"),
            false,
            &root,
        )
        .unwrap()
        .expect("同目录复制应成功");
        assert!(dup_msg.contains("索引级"), "{dup_msg}");
        let dup_idx = index::load_local(&dest_same.join("副本"), &root).unwrap();
        assert_eq!(dup_idx.entries.len(), 2);
        assert_eq!(dup_idx.entries[1].name, "报告（2）.bin");
        assert_eq!(dup_idx.entries[1].parts.len(), parts.len());
        assert_ne!(dup_idx.entries[1].parts, parts, "同目录复制应为新条目分配独立分片名（硬链接），避免 key 冲突");

        // 删除同目录两份里的「报告（2）.bin」：分片仍被「报告.bin」引用，物理分片保留且可读
        delete_paths(
            &[(
                dup_idx.entries[1].local_key(&dest_same.join("副本")).to_string_lossy().into_owned(),
                false,
            )],
            &root,
        )
        .unwrap();
        let after_del = index::load_local(&dest_same.join("副本"), &root).unwrap();
        assert_eq!(after_del.entries.len(), 1);
        assert_eq!(after_del.entries[0].name, "报告.bin");
        for p in &parts {
            assert!(dest_same.join("副本").join(p).is_file(), "还有引用时共享分片 {p} 不应被删");
        }
        assert_eq!(read_local_file(&dest_same.join("副本"), &after_del.entries[0], &root), big);

        // 同目录剪切/改名：只改索引名、分片不动（报告.bin → 报告（2）.bin）
        let cut_same = index_transfer_local(
            &[(after_del.entries[0].local_key(&dest_same.join("副本")).to_string_lossy().into_owned(), false)],
            &dest_same.join("副本"),
            true,
            &root,
        )
        .unwrap()
        .expect("同目录剪切应成功");
        assert!(cut_same.contains("索引级"), "{cut_same}");
        let cut_idx = index::load_local(&dest_same.join("副本"), &root).unwrap();
        assert_eq!(cut_idx.entries.len(), 1);
        assert_eq!(cut_idx.entries[0].name, "报告（2）.bin");
        assert_eq!(cut_idx.entries[0].parts, parts, "同目录改名不改分片");

        // 跨目录剪切（移动）：分片 rename 到新目录，源条目删除、物理分片不复制
        let moved_dir = temp_dir("cut-moved");
        let moved_msg = index_transfer_local(
            &[(file_key.to_string_lossy().into_owned(), false)],
            &moved_dir,
            true,
            &root,
        )
        .unwrap()
        .expect("剪切应成功");
        assert!(moved_msg.contains("索引级"), "{moved_msg}");
        let moved_idx = index::load_local(&moved_dir, &root).unwrap();
        assert_eq!(moved_idx.entries.len(), 1);
        assert_eq!(moved_idx.entries[0].name, "报告.bin");
        assert_eq!(moved_idx.entries[0].parts, parts);
        assert!(index::load_local(&docs_dir, &root).unwrap().entries.is_empty());
        for p in &parts {
            assert!(docs_dir.join(p).exists() == false, "移动后源分片 {p} 不应还在");
            assert!(moved_dir.join(p).is_file(), "移动后分片 {p} 应在目标目录");
        }
        assert_eq!(read_local_file(&moved_dir, &moved_idx.entries[0], &root), big);
        // 同目录硬链接副本仍可读（删源不影响它）
        assert_eq!(read_local_file(&dest_same.join("副本"), &cut_idx.entries[0], &root), big);

        // 删除硬链接副本后，移动目录里的原文件仍可读
        delete_paths(
            &[(
                cut_idx.entries[0].local_key(&dest_same.join("副本")).to_string_lossy().into_owned(),
                false,
            )],
            &root,
        )
        .unwrap();
        assert!(index::load_local(&dest_same.join("副本"), &root).unwrap().entries.is_empty());
        assert_eq!(read_local_file(&moved_dir, &moved_idx.entries[0], &root), big);

        // 目录级复制（重新加密一份目录树）：硬链接递归复制，删源目录后副本完整
        let input2 = base.join("input2");
        let src2 = base.join("src2");
        std::fs::create_dir_all(input2.join("相册/2024")).unwrap();
        std::fs::write(input2.join("相册/a.txt"), b"hello-dir-copy").unwrap();
        std::fs::write(input2.join("相册/2024/b.bin"), &big).unwrap();
        run_encrypt(
            &[input2.join("相册")],
            &Destination::Local(src2.clone()),
            &root,
            &opts,
            1200,
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();
        let src2_idx = index::load_local(&src2, &root).unwrap();
        let album = src2_idx.entries[0].clone();
        let album_key = album.local_key(&src2);
        let dest_dir_copy = temp_dir("dir-copy");
        let dir_msg = index_transfer_local(
            &[(album_key.to_string_lossy().into_owned(), true)],
            &dest_dir_copy,
            false,
            &root,
        )
        .unwrap()
        .expect("目录复制应成功");
        assert!(dir_msg.contains("索引级"), "{dir_msg}");
        let copy_root_idx = index::load_local(&dest_dir_copy, &root).unwrap();
        assert_eq!(copy_root_idx.entries.len(), 1);
        assert_eq!(copy_root_idx.entries[0].name, "相册");
        let copy_album_dir = dest_dir_copy.join(&copy_root_idx.entries[0].phys);
        assert_ne!(copy_album_dir, src2.join(&album.phys), "目录复制应新建随机物理目录");
        let copy_album_idx = index::load_local(&copy_album_dir, &root).unwrap();
        let a_entry = copy_album_idx.entries.iter().find(|e| e.name == "a.txt").unwrap();
        assert_eq!(read_local_file(&copy_album_dir, a_entry, &root), b"hello-dir-copy");
        let sub_entry = copy_album_idx.entries.iter().find(|e| e.is_dir() && e.name == "2024").unwrap();
        let copy_sub_dir = copy_album_dir.join(&sub_entry.phys);
        let copy_sub_idx = index::load_local(&copy_sub_dir, &root).unwrap();
        let b_entry = copy_sub_idx.entries.iter().find(|e| e.name == "b.bin").unwrap();
        assert_eq!(read_local_file(&copy_sub_dir, b_entry, &root), big);

        // 删除源「相册」目录树：目标副本完整保留
        delete_paths(&[(album_key.to_string_lossy().into_owned(), true)], &root).unwrap();
        assert!(index::load_local(&src2, &root).unwrap().entries.is_empty());
        assert!(!src2.join(&album.phys).exists(), "源物理目录应已删除");
        assert_eq!(read_local_file(&copy_album_dir, a_entry, &root), b"hello-dir-copy");
        assert_eq!(read_local_file(&copy_sub_dir, b_entry, &root), big);

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&dest_same);
        let _ = std::fs::remove_dir_all(&moved_dir);
        let _ = std::fs::remove_dir_all(&dest_dir_copy);
    }

    /// 目录总大小持久化：加密生成目录树后父索引里的目录条目带 dir_size；删除/复制后自动更新。
    #[test]
    fn local_directory_sizes_track_encrypt_copy_delete() {
        let base = temp_dir("dir-size");
        let input = base.join("input");
        std::fs::create_dir_all(input.join("相册/2024")).unwrap();
        std::fs::write(input.join("相册/a.txt"), b"hello").unwrap();
        let big: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(input.join("相册/2024/b.bin"), &big).unwrap();
        let root = RootKey::from_bytes([61u8; 32]);
        let src = base.join("src");
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        run_encrypt(
            &[input.join("相册")],
            &Destination::Local(src.clone()),
            &root,
            &opts,
            0,
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();
        let total = (5 + big.len()) as u64;
        let root_list = list_local(&src, &root).unwrap();
        assert_eq!(root_list.len(), 1);
        assert!(root_list[0].is_dir);
        assert_eq!(root_list[0].size, total, "父目录条目应记录子树总大小");
        let album_dir = src.join(&root_list[0].entry.phys);
        let album_list = list_local(&album_dir, &root).unwrap();
        let sub = album_list.iter().find(|e| e.is_dir && e.name == "2024").unwrap();
        assert_eq!(sub.size, big.len() as u64, "嵌套目录条目应记录自己的子树大小");
        let sub_dir = album_dir.join(&sub.entry.phys);

        // 删除嵌套文件：其所在目录与祖先目录的 dir_size 都应减少。
        let sub_idx = index::load_local(&sub_dir, &root).unwrap();
        let b_entry = sub_idx.entries.iter().find(|e| e.name == "b.bin").unwrap();
        delete_paths(
            &[(b_entry.local_key(&sub_dir).to_string_lossy().into_owned(), false)],
            &root,
        )
        .unwrap();
        let root_after = list_local(&src, &root).unwrap();
        assert_eq!(root_after[0].size, 5, "删除文件后祖先目录总大小应减少");
        let album_after = list_local(&album_dir, &root).unwrap();
        let sub_after = album_after.iter().find(|e| e.name == "2024").unwrap();
        assert_eq!(sub_after.size, 0, "被删空的目录总大小应为 0");

        // 复制整个「相册」到目标目录：目标条目应带相同的总大小，删除源不影响目标。
        let dst = base.join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let album_key = root_after[0].key.to_string_lossy().into_owned();
        index_transfer_local(&[(album_key.clone(), true)], &dst, false, &root)
            .unwrap()
            .expect("目录复制应成功");
        let dst_list = list_local(&dst, &root).unwrap();
        assert_eq!(dst_list[0].size, 5, "复制后的目录条目应保留总大小");
        delete_paths(&[(album_key, true)], &root).unwrap();
        let dst_again = list_local(&dst, &root).unwrap();
        assert_eq!(dst_again[0].size, 5, "删除源目录后目标副本仍完整");
        let copy_album = dst.join(&dst_again[0].entry.phys);
        let copy_inner = list_local(&copy_album, &root).unwrap();
        let a = copy_inner.iter().find(|e| e.name == "a.txt").unwrap();
        assert_eq!(read_local_file(&copy_album, &a.entry, &root), b"hello");
        let _ = std::fs::remove_dir_all(&base);
    }
}
