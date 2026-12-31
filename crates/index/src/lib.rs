//! 共享索引层（桌面端与安卓端共用）：
//! - `.fscindex` 数据模型与编解码（唯一实现，保证两端格式完全一致）
//! - 路径与名称规则（规范化、拒绝 `..`、名称校验、路径拆分）
//! - 逻辑目录 → 真实物理目录解析（`phys_base` 移动别名）
//! - 物理引用计数（全工作目录扫描）与物理目录清理（引用归零才删）
//!
//! 本 crate 只依赖 `fsc-core` 与 serde，不依赖插件宿主、Tauri 或 JNI；
//! 具体存储读写由调用方实现 [`IndexSource`] / [`PhysicalStore`]。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use fsc_core::{export_name, guess_mime, open_blob, seal_blob, EntryKind, RootKey};
use serde::{Deserialize, Serialize};

pub mod path;
pub use path::{join_path, normalize_path, split_key, validate_name};

/// 网盘工作目录名（根目录下的明文目录）：逻辑命名空间以它为根。
pub const WORK_DIR_NAME: &str = "云上时光";
/// 每个物理目录里的加密索引文件名。
pub const INDEX_NAME: &str = ".fscindex";
/// 本机保存索引时保留的上一版备份（主索引损坏时回退）。
pub const INDEX_BAK_NAME: &str = ".fscindex.bak";
/// 网盘侧写新索引时的临时文件：写完用插件 MOVE 原子替换正式索引，写一半失败不会破坏旧索引。
pub const INDEX_TMP_NAME: &str = ".fscindex.new";
/// 每个物理目录里的目录大小统计图文件名（桌面端维护，安卓端只负责在改索引后让它失效）。
pub const TOTALS_NAME: &str = ".fsctotals";
/// 索引格式版本（两端必须一致）。
pub const INDEX_VERSION: u32 = 1;
const INDEX_AAD: &[u8] = b"fsc-index-v2";
/// 索引文件大小上限（防异常文件占满内存）。
pub const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;

/// 默认的工作目录绝对路径：`/云上时光`。
pub fn default_work_dir() -> String {
    format!("/{WORK_DIR_NAME}")
}

fn default_version() -> u32 {
    INDEX_VERSION
}

/// 加密索引里的一项（桌面/安卓 `.fscindex` 字段完全兼容）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexEntry {
    /// 解密后的原名（文件或目录）
    pub name: String,
    pub kind: EntryKind,
    /// 目录：物理目录名（随机十六进制）
    #[serde(default)]
    pub phys: String,
    /// 文件：按顺序排列的物理分片文件名（随机十六进制），单分片时长度为 1
    #[serde(default)]
    pub parts: Vec<String>,
    /// 逻辑文件明文总大小（目录为 0）
    pub size: u64,
    pub mtime: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// 物理内容实际所在目录（网盘物理路径）。仅当条目被同账号「移动」到其他逻辑目录后使用；
    /// 为空表示物理内容就在本条目所在索引的目录里。移动不搬物理文件，靠它指回原物理目录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phys_base: Option<String>,
    /// 目录的子树明文总大小（其下全部文件明文大小之和；文件条目为 None）。
    /// 旧索引缺失或新建目录尚未计算时为 None，列目录/保存索引时会自动补齐并向上维护。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir_size: Option<u64>,
}

impl IndexEntry {
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }

    pub fn mime_or_guess(&self) -> String {
        self.mime
            .clone()
            .filter(|m| !m.is_empty())
            .or_else(|| guess_mime(&self.name))
            .unwrap_or_default()
    }

    /// 本机物理 key：目录 = 物理目录路径；文件 = 第一个物理分片的路径。
    pub fn local_key(&self, parent: &Path) -> PathBuf {
        if self.is_dir() {
            parent.join(&self.phys)
        } else {
            parent.join(self.parts.first().map(String::as_str).unwrap_or(""))
        }
    }

    /// 网盘物理 key：目录 = 物理目录路径；文件 = 第一个物理分片的路径。
    pub fn remote_key(&self, parent: &str) -> String {
        if self.is_dir() {
            join_path(parent, &self.phys)
        } else {
            join_path(parent, self.parts.first().map(String::as_str).unwrap_or(""))
        }
    }

    /// 条目物理内容所在的父目录（真实物理路径）：移动过的条目用 `phys_base`，否则就是索引所在目录。
    pub fn physical_base<'a>(&'a self, parent_real: &'a str) -> &'a str {
        self.phys_base
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(parent_real)
    }

    pub fn matches_key_name(&self, name: &str) -> bool {
        if self.is_dir() {
            self.phys == name
        } else {
            self.parts.first().map(|p| p == name).unwrap_or(false)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexFile {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub entries: Vec<IndexEntry>,
}

impl Default for IndexFile {
    fn default() -> Self {
        Self {
            version: INDEX_VERSION,
            entries: Vec::new(),
        }
    }
}

/// 把索引编码加密成 `.fscindex` 字节。
pub fn encode_index(index: &IndexFile, root: &RootKey) -> Result<Vec<u8>, String> {
    let mut copy = index.clone();
    copy.version = INDEX_VERSION;
    let json = serde_json::to_vec(&copy).map_err(|e| format!("序列化目录索引失败：{e}"))?;
    Ok(seal_blob(root, INDEX_AAD, &json))
}

/// 解密并解析一份 `.fscindex` 字节（版本不符/损坏返回错误）。
pub fn decode_index(bytes: &[u8], root: &RootKey) -> Result<IndexFile, String> {
    let plain = open_blob(root, INDEX_AAD, bytes).map_err(|e| format!("目录索引解密失败：{e}"))?;
    let index: IndexFile =
        serde_json::from_slice(&plain).map_err(|e| format!("目录索引解析失败：{e}"))?;
    if index.version != INDEX_VERSION {
        return Err(format!("目录索引版本不支持：{}", index.version));
    }
    Ok(index)
}

/// 解密并解析任意一份索引文件字节（用于校验/修复工具识别可恢复的索引候选）。
pub fn decode_index_bytes(bytes: &[u8], root: &RootKey) -> Result<IndexFile, String> {
    decode_index(bytes, root)
}

/// 错误信息是否表示「对象不存在」（网盘/本机通用判定）。
pub fn is_missing_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    error.contains("找不到")
        || error.contains("不存在")
        || error.contains("没有返回该路径")
        || lower.contains("not found")
        || lower.contains("404")
}

/// 两个索引条目是否指向同一个物理对象（目录比物理名，文件比分片列表），用于并发合并去重。
pub fn same_entry(a: &IndexEntry, b: &IndexEntry) -> bool {
    if a.kind != b.kind {
        return false;
    }
    if a.is_dir() {
        a.phys == b.phys
    } else {
        a.parts == b.parts
    }
}

/// 目录索引里是否已有同名条目（忽略大小写与首尾空白，按用户直觉判重）。
pub fn name_taken(entries: &[IndexEntry], name: &str) -> bool {
    let target = name.trim().to_lowercase();
    entries
        .iter()
        .any(|e| e.name.trim().to_lowercase() == target)
}

/// 把本任务新增条目合并进锁内重读的最新索引：同一物理对象去重；同名但不同物理对象视为并发冲突，
/// 返回错误由调用方清理本任务刚创建的物理产物（避免同名条目重复，也避免覆盖先完成任务的条目）。
pub fn merge_entries(current: &mut Vec<IndexEntry>, add: &[IndexEntry]) -> Result<(), String> {
    for e in add {
        if current.iter().any(|c| same_entry(c, e)) {
            continue;
        }
        if name_taken(current, &e.name) {
            return Err(format!(
                "目标目录已存在同名条目：{}，请刷新后重试",
                e.name
            ));
        }
        current.push(e.clone());
    }
    Ok(())
}

/// 目录索引的总大小（各子项明文大小之和；目录条目用其 `dir_size`）。
pub fn dir_total(entries: &[IndexEntry]) -> u64 {
    entries
        .iter()
        .map(|e| {
            if e.is_dir() {
                e.dir_size.unwrap_or(0)
            } else {
                e.size
            }
        })
        .sum()
}

/// 读取某个物理目录索引的抽象：桌面端可走会话缓存，安卓端直接读网盘。
pub trait IndexSource {
    fn load_index(&mut self, real_dir: &str) -> Result<IndexFile, String>;
}

/// 逻辑目录 key → 真实物理目录路径（`phys_base` 指向的共享目录也能解析）。
/// - `/` 与工作目录根的直接子目录按真实物理路径处理（FSC 不在网盘根目录维护索引）；
/// - 父目录索引存在条目却找不到该目录时直接报错，避免把物理目录当逻辑目录打开；
/// - 父目录索引为空/缺失时容错按真实物理路径处理。
pub fn resolve_dir_real(key: &str, source: &mut dyn IndexSource) -> Result<String, String> {
    let key = normalize_path(key)?;
    if key == "/" {
        return Ok("/".to_string());
    }
    let (parent_key, token) = split_key(&key)?;
    if parent_key == "/" {
        return Ok(key);
    }
    let parent_real = resolve_dir_real(&parent_key, source)?;
    let index = source.load_index(&parent_real)?;
    if let Some(entry) = index
        .entries
        .iter()
        .find(|e| e.is_dir() && e.phys == token)
    {
        return Ok(join_path(entry.physical_base(&parent_real), &entry.phys));
    }
    if !index.entries.is_empty() {
        return Err(format!("目录索引里找不到目录：{}", export_name(&token)));
    }
    Ok(key)
}

/// 引用计数减一，返回剩余引用数（表中不存在视为 0 引用，即最后一份）。
pub fn dec_ref(map: &mut HashMap<String, usize>, key: &str) -> usize {
    match map.get_mut(key) {
        Some(v) => {
            if *v > 0 {
                *v -= 1;
            }
            *v
        }
        None => 0,
    }
}

/// 扫描整个工作目录统计物理分片/物理目录引用次数（同账号索引级复制/移动会共享同一物理内容）。
/// 只沿索引里的目录条目递归：不逐目录 list 网盘，且能覆盖 `phys_base` 指向别处的移动/复制目录
/// （它们不在父物理目录的 list 结果里）。读取索引失败的分支跳过（不误判为 0 引用去删）。
pub fn collect_refs(source: &mut dyn IndexSource, work_dir: &str) -> HashMap<String, usize> {
    fn walk(
        source: &mut dyn IndexSource,
        real: &str,
        refs: &mut HashMap<String, usize>,
        visited: &mut HashSet<String>,
        depth: usize,
    ) {
        if depth > 64 || !visited.insert(real.to_string()) {
            return;
        }
        let Ok(index) = source.load_index(real) else {
            return;
        };
        for e in &index.entries {
            let base = e.physical_base(real);
            if e.is_dir() {
                let child = join_path(base, &e.phys);
                *refs.entry(child.clone()).or_insert(0) += 1;
                walk(source, &child, refs, visited, depth + 1);
            } else {
                for p in &e.parts {
                    *refs.entry(join_path(base, p)).or_insert(0) += 1;
                }
            }
        }
    }
    let work_dir = normalize_path(work_dir).unwrap_or_else(|_| "/".to_string());
    let mut refs = HashMap::new();
    let mut visited = HashSet::new();
    walk(source, &work_dir, &mut refs, &mut visited, 0);
    refs
}

/// 删除物理对象所需的存储抽象（在 [`IndexSource`] 之上增加删除与列目录）。
pub trait PhysicalStore: IndexSource {
    fn remove(&mut self, path: &str) -> Result<(), String>;
    /// 列出物理目录下的条目名（用于判断目录是否已空）。
    fn list_names(&mut self, dir: &str) -> Result<Vec<String>, String>;
}

/// 清理一个物理目录里「属于它自己索引」的内容，然后删掉目录本身。
/// 如果物理目录仍被其他逻辑条目共享引用，或里面还剩外部条目引用的文件（同账号移动到别处的条目，
/// 物理分片仍留在这里），则保留这些文件与目录本身，只移除已经不再需要的 `.fscindex`。
pub fn purge_dir(
    store: &mut dyn PhysicalStore,
    real: &str,
    refs: &mut HashMap<String, usize>,
    depth: usize,
) -> Result<(), String> {
    if depth > 64 {
        return Err("目录层级过深".to_string());
    }
    // 该物理目录仍被其他逻辑条目共享引用：不删物理内容与目录索引，只由调用方移除逻辑条目。
    if refs.get(real).copied().unwrap_or(0) > 0 {
        return Ok(());
    }
    // 目录索引缺失（物理目录已被外部删除/从未写过索引）按空索引处理，不阻断逻辑条目删除。
    let index = match store.load_index(real) {
        Ok(index) => index,
        Err(err) if is_missing_error(&err) => IndexFile::default(),
        Err(err) => return Err(err),
    };
    let mut first_err: Option<String> = None;
    for e in &index.entries {
        if e.is_dir() {
            let child_real = join_path(e.physical_base(real), &e.phys);
            if dec_ref(refs, &child_real) == 0 {
                if let Err(err) = purge_dir(store, &child_real, refs, depth + 1) {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        } else {
            let base = e.physical_base(real);
            for p in &e.parts {
                let key = join_path(base, p);
                if dec_ref(refs, &key) == 0 {
                    if let Err(err) = store.remove(&key) {
                        if !is_missing_error(&err) && first_err.is_none() {
                            first_err = Some(format!("{}：{err}", e.name));
                        }
                    }
                }
            }
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    let _ = store.remove(&join_path(real, INDEX_NAME));
    let _ = store.remove(&join_path(real, INDEX_TMP_NAME));
    // 物理目录已不存在（missing）视作空目录；删除目录本身失败也不阻断条目移除，避免索引残留失效条目。
    let leftovers = match store.list_names(real) {
        Ok(names) => names,
        Err(err) if is_missing_error(&err) => Vec::new(),
        Err(err) => return Err(format!("检查物理目录失败：{err}")),
    };
    if leftovers.is_empty() {
        let _ = store.remove(real);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MemSource {
        indices: HashMap<String, IndexFile>,
        removed: Vec<String>,
        leftovers: HashMap<String, Vec<String>>,
    }

    impl MemSource {
        fn new() -> Self {
            Self {
                indices: HashMap::new(),
                removed: Vec::new(),
                leftovers: HashMap::new(),
            }
        }
        fn put_index(&mut self, real: &str, entries: Vec<IndexEntry>) {
            self.indices.insert(
                real.to_string(),
                IndexFile {
                    version: INDEX_VERSION,
                    entries,
                },
            );
        }
    }

    impl IndexSource for MemSource {
        fn load_index(&mut self, real_dir: &str) -> Result<IndexFile, String> {
            self.indices
                .get(real_dir)
                .cloned()
                .ok_or_else(|| format!("找不到目录：{real_dir}"))
        }
    }

    impl PhysicalStore for MemSource {
        fn remove(&mut self, path: &str) -> Result<(), String> {
            self.removed.push(path.to_string());
            Ok(())
        }
        fn list_names(&mut self, dir: &str) -> Result<Vec<String>, String> {
            Ok(self.leftovers.get(dir).cloned().unwrap_or_default())
        }
    }

    fn file_entry(name: &str, parts: &[&str]) -> IndexEntry {
        IndexEntry {
            name: name.to_string(),
            kind: EntryKind::File,
            phys: String::new(),
            parts: parts.iter().map(|p| p.to_string()).collect(),
            size: 10,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        }
    }

    fn dir_entry(name: &str, phys: &str, phys_base: Option<&str>) -> IndexEntry {
        IndexEntry {
            name: name.to_string(),
            kind: EntryKind::Dir,
            phys: phys.to_string(),
            parts: Vec::new(),
            size: 0,
            mtime: 1,
            mime: None,
            phys_base: phys_base.map(str::to_string),
            dir_size: None,
        }
    }

    #[test]
    fn index_codec_roundtrip_and_wrong_key() {
        let root = RootKey::from_bytes([7u8; 32]);
        let other = RootKey::from_bytes([8u8; 32]);
        let idx = IndexFile {
            version: 0,
            entries: vec![file_entry("小说.txt", &["p1", "p2"])],
        };
        let bytes = encode_index(&idx, &root).unwrap();
        let back = decode_index(&bytes, &root).unwrap();
        assert_eq!(back.version, INDEX_VERSION);
        assert_eq!(back.entries.len(), 1);
        assert_eq!(back.entries[0].name, "小说.txt");
        assert_eq!(back.entries[0].parts, vec!["p1", "p2"]);
        assert!(decode_index(&bytes, &other).is_err());
    }

    #[test]
    fn path_rules_reject_traversal_and_bad_names() {
        assert_eq!(normalize_path("/a//b/./c/").unwrap(), "/a/b/c");
        assert_eq!(normalize_path("").unwrap(), "/");
        assert!(normalize_path("/a/../b").is_err());
        assert!(normalize_path("..").is_err());
        assert_eq!(
            split_key("/云上时光/abc").unwrap(),
            ("/云上时光".to_string(), "abc".to_string())
        );
        assert!(split_key("/").is_err());
        assert_eq!(join_path("/", "x"), "/x");
        assert_eq!(join_path("/a/", "x"), "/a/x");
        assert_eq!(join_path("/a", "x"), "/a/x");
        for bad in ["", "  ", ".", "..", "a/b", "a\\b"] {
            assert!(validate_name(bad, "名字").is_err(), "{bad:?} 不该通过");
        }
        assert!(validate_name("名字.txt", "名字").is_ok());
        assert!(validate_name(&"x".repeat(256), "名字").is_err());
    }

    #[test]
    fn resolves_phys_base_moved_dir_and_rejects_unknown() {
        let mut src = MemSource::new();
        src.put_index(
            "/云上时光",
            vec![dir_entry("相册", "d1", Some("/云上时光/old")), file_entry("a", &["f1"])],
        );
        // 移动后的目录物理内容在 /云上时光/old/d1
        assert_eq!(
            resolve_dir_real("/云上时光/d1", &mut src).unwrap(),
            "/云上时光/old/d1"
        );
        // 根的直接子目录按真实路径
        assert_eq!(resolve_dir_real("/云上时光", &mut src).unwrap(), "/云上时光");
        assert_eq!(resolve_dir_real("/", &mut src).unwrap(), "/");
        // 父索引有内容但找不到：报错而不是当物理路径
        assert!(resolve_dir_real("/云上时光/nope", &mut src).is_err());
        // 路径穿越拒绝
        assert!(resolve_dir_real("/云上时光/../etc", &mut src).is_err());
    }

    #[test]
    fn collects_refs_across_moved_dir_and_shared_parts() {
        let mut src = MemSource::new();
        src.put_index(
            "/云上时光",
            vec![
                dir_entry("相册", "d1", Some("/云上时光/old")),
                file_entry("a", &["shared"]),
            ],
        );
        // 移动目录的索引里有一个共享分片 shared 与自己的分片 own
        src.put_index(
            "/云上时光/old/d1",
            vec![file_entry("b", &["shared", "own"])],
        );
        let refs = collect_refs(&mut src, "/云上时光");
        assert_eq!(refs.get("/云上时光/old/d1").copied(), Some(1));
        assert_eq!(refs.get("/云上时光/shared").copied(), Some(2));
        assert_eq!(refs.get("/云上时光/own").copied(), Some(1));
    }

    #[test]
    fn purge_dir_respects_shared_refs_and_keeps_leftovers() {
        let mut src = MemSource::new();
        src.put_index(
            "/云上时光",
            vec![
                dir_entry("d", "d1", None),
                file_entry("a", &["shared"]),
            ],
        );
        src.put_index(
            "/云上时光/d1",
            vec![file_entry("b", &["shared", "own"])],
        );
        let mut refs = collect_refs(&mut src, "/云上时光");
        // 模拟删除目录条目 d：目录引用归零
        assert_eq!(dec_ref(&mut refs, "/云上时光/d1"), 0);
        // d1 目录里还有外部条目引用？这里 shared 仍被根目录 a 引用，own 归零会被删
        purge_dir(&mut src, "/云上时光/d1", &mut refs, 0).unwrap();
        assert!(src.removed.contains(&"/云上时光/own".to_string()));
        assert!(!src.removed.contains(&"/云上时光/shared".to_string()));
        // 目录里无残留 → 删除目录本身
        assert!(src.removed.contains(&"/云上时光/d1".to_string()));

        // 目录里仍有外部条目（leftovers 非空）→ 不删目录本身
        let mut src2 = MemSource::new();
        src2.put_index("/云上时光", vec![dir_entry("d", "d1", None)]);
        src2.put_index("/云上时光/d1", vec![]);
        src2.leftovers
            .insert("/云上时光/d1".to_string(), vec!["keep".to_string()]);
        let mut refs2 = collect_refs(&mut src2, "/云上时光");
        dec_ref(&mut refs2, "/云上时光/d1");
        purge_dir(&mut src2, "/云上时光/d1", &mut refs2, 0).unwrap();
        assert!(!src2.removed.contains(&"/云上时光/d1".to_string()));
    }

    #[test]
    fn purge_dir_tolerates_missing_physical_dir() {
        let mut src = MemSource::new();
        // 索引里登记了目录 d1，但物理目录/索引已被外部删除
        src.put_index("/云上时光", vec![dir_entry("d", "d1", None)]);
        let mut refs = collect_refs(&mut src, "/云上时光");
        dec_ref(&mut refs, "/云上时光/d1");
        purge_dir(&mut src, "/云上时光/d1", &mut refs, 0).unwrap();
        assert!(src.removed.contains(&"/云上时光/d1".to_string()));
    }

    #[test]
    fn merge_entries_dedups_and_rejects_conflicts() {
        let mut cur = vec![file_entry("a.txt", &["p1"])];
        let dup = file_entry("alias.txt", &["p1"]);
        merge_entries(&mut cur, &[dup]).unwrap();
        assert_eq!(cur.len(), 1, "同一物理对象去重");
        let conflict = file_entry("a.txt", &["p2"]);
        assert!(merge_entries(&mut cur, &[conflict]).is_err());
    }
}
