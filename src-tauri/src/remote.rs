//! 网盘侧操作（目录索引模式）：列目录、改名（只改索引）、新建目录、删除、读文本、系统打开。
//! 所有条目信息来自各目录的 `.fscindex`，改名/移动不再读写密文文件内容。
//!
//! 路径有两种：
//! - 逻辑 key（界面使用的目录路径与条目 key）：`/云上时光/<phys>/<phys>...`，目录移动后逻辑位置变化；
//! - 真实物理目录：目录条目可带 `phys_base`（同账号移动后物理内容留在原物理目录），
//!   真实路径 = `join(entry.physical_base(父真实目录), entry.phys)`。

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fsc_core::{export_name, random_name, EntryKind, RootKey};
use fsc_plugin::Plugin;

use crate::file::FileLoc;
use crate::index::{self, IndexEntry, IndexFile, RemoteCache};
use crate::ops::{self, validate_name, TEXT_LIMIT};

/// 网盘路径规范化：共享规则（拒绝 `..` 路径段、忽略 `.` 段、去重斜杠、根目录保留为 `/`）。
pub fn normalize_remote(path: &str) -> Result<String, String> {
    fsc_index::normalize_path(path)
}

/// 拼接网盘绝对路径（共享实现）。
pub use fsc_index::join_path as join;

pub(crate) fn put_cache(cache: &Arc<Mutex<RemoteCache>>, parent: &str, index: &IndexFile) {
    cache
        .lock()
        .unwrap()
        .indices
        .insert(parent.to_string(), std::sync::Arc::new(index.clone()));
}

fn drop_cache(cache: &Arc<Mutex<RemoteCache>>, parent: &str) {
    cache.lock().unwrap().indices.remove(parent);
}

/// 把桌面端插件 + 会话索引缓存适配成共享索引层的数据源。
struct CacheIndexSource<'a> {
    plugin: &'a Arc<Plugin>,
    indices: &'a Arc<Mutex<RemoteCache>>,
    root: &'a RootKey,
}

impl fsc_index::IndexSource for CacheIndexSource<'_> {
    fn load_index(&mut self, real_dir: &str) -> Result<IndexFile, String> {
        Ok((*index::load_remote_cached(self.plugin, self.indices, real_dir, self.root)?).clone())
    }
}

/// 删除路径用：在缓存索引读取之上提供物理删除与列目录。
struct CachePhysicalStore<'a> {
    plugin: &'a Arc<Plugin>,
    indices: &'a Arc<Mutex<RemoteCache>>,
    root: &'a RootKey,
}

impl fsc_index::IndexSource for CachePhysicalStore<'_> {
    fn load_index(&mut self, real_dir: &str) -> Result<IndexFile, String> {
        Ok((*index::load_remote_cached(self.plugin, self.indices, real_dir, self.root)?).clone())
    }
}

impl fsc_index::PhysicalStore for CachePhysicalStore<'_> {
    fn remove(&mut self, path: &str) -> Result<(), String> {
        self.plugin.remove(path)
    }

    fn list_names(&mut self, dir: &str) -> Result<Vec<String>, String> {
        Ok(self
            .plugin
            .list(dir)?
            .into_iter()
            .map(|e| e.name)
            .collect())
    }
}

/// 逻辑目录 key → 真实物理目录路径（共享解析：普通目录逻辑 key 即物理路径；
/// 被移动过的目录按 `phys_base` 链解析回原物理位置）。
pub fn resolve_dir_real(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    key: &str,
) -> Result<String, String> {
    let mut source = CacheIndexSource { plugin, indices, root };
    fsc_index::resolve_dir_real(key, &mut source)
}

/// 按逻辑 key 定位条目：返回（父目录逻辑 key，父目录真实物理路径，父目录索引，条目下标）。
pub fn find_entry(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    key: &str,
) -> Result<(String, String, IndexFile, usize), String> {
    let key = normalize_remote(key)?;
    let (parent_key, name) = index::split_remote_key(&key)?;
    let parent_real = resolve_dir_real(plugin, indices, root, &parent_key)?;
    let index = index::load_remote(plugin, &parent_real, root)?;
    let pos = index
        .entries
        .iter()
        .position(|e| e.matches_key_name(&name))
        .ok_or_else(|| format!("目录索引里找不到条目：{}", export_name(&name)))?;
    Ok((parent_key, parent_real, index, pos))
}

/// 目录列表结果的内存缓存有效期：TTL 内重复进入同一目录零网盘请求；手动刷新或任何写操作会立即失效。
pub const DIR_LISTING_TTL: Duration = Duration::from_secs(30);
/// 单级轻对账的节流间隔（按物理基目录计）：与列表缓存 TTL 解耦，10 分钟内同一目录不重复向网盘 list 对账；
/// 列表缓存 30s 过期后仍用会话内索引缓存重算（零请求），到期或 F5 才真正 list 对账。
pub const RECONCILE_TTL: Duration = Duration::from_secs(600);

/// 列网盘目录（带内存结果缓存）：TTL 内且索引代次未变化时直接复用上次结果，零网盘请求。
/// 任何一次 `.fscindex` 落盘（加密/删除/改名/复制/同步等）都会推进索引代次，使旧列表自动失效；
/// 手动刷新（F5）由调用方清空缓存后强制重读并重新对账。
pub fn list_remote_cached(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    key: &str,
) -> Result<(Vec<IndexEntry>, String), String> {
    let key_norm = normalize_remote(key)?;
    let gen = index::index_generation();
    {
        let mut cache = indices.lock().unwrap();
        let hit = cache.listings.get(&key_norm).and_then(|hit| {
            if hit.generation == gen && hit.at.elapsed() < DIR_LISTING_TTL {
                Some((hit.entries.clone(), hit.real.clone()))
            } else {
                None
            }
        });
        if let Some(found) = hit {
            cache.listing_hits += 1;
            return Ok(found);
        }
    }
    let real = resolve_dir_real(plugin, indices, root, &key_norm)?;
    let rows = list_remote(plugin, indices, root, &key_norm)?;
    let generation = index::index_generation();
    {
        let mut cache = indices.lock().unwrap();
        cache.listing_misses += 1;
        if cache.listings.len() >= 256 {
            cache.listings.clear();
        }
        cache.listings.insert(
            key_norm,
            crate::index::DirListing {
                at: Instant::now(),
                generation,
                real: real.clone(),
                entries: rows.clone(),
            },
        );
    }
    Ok((rows, real))
}

/// 按逻辑 key 定位条目（只读路径用，如文本预览/系统打开）：优先复用会话内索引缓存，
/// 不清网络重下父目录 `.fscindex`（列表时已加载并缓存，且写操作后缓存同步更新）。
pub fn find_entry_cached(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    key: &str,
) -> Result<(String, String, IndexFile, usize), String> {
    let key = normalize_remote(key)?;
    let (parent_key, name) = index::split_remote_key(&key)?;
    let parent_real = resolve_dir_real(plugin, indices, root, &parent_key)?;
    let index = (*index::load_remote_cached(plugin, indices, &parent_real, root)?).clone();
    let pos = index
        .entries
        .iter()
        .position(|e| e.matches_key_name(&name))
        .ok_or_else(|| format!("目录索引里找不到条目：{}", export_name(&name)))?;
    Ok((parent_key, parent_real, index, pos))
}

/// 列网盘目录（入参为逻辑 key）：读取真实物理目录的 `.fscindex`（优先复用会话内索引缓存，冷目录才下载），
/// 做单级轻对账后返回，目录在前、按名称排序。
pub fn list_remote(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    key: &str,
) -> Result<Vec<IndexEntry>, String> {
    let real = resolve_dir_real(plugin, indices, root, key)?;
    // 索引缓存复用：写入/保存/上次列目录都会更新会话内索引缓存，只有冷目录才真正下载 `.fscindex`；
    // 手动刷新（F5）由调用方清空缓存强制重读，对账发现外部删除时会在锁内重读最新索引再修改。
    let cached = index::load_remote_cached(plugin, indices, &real, root)?;
    let mut index = (*cached).clone();
    // ① 单级轻对账：只对当前目录（及其条目 phys_base 指向的物理基目录）比对云端实际列表，
    // 剔除被外部删除（网页端删除等）的失效条目；没有发现问题时不改写索引、不写大小表。
    // 对账本身按物理基目录节流（RECONCILE_TTL=10 分钟），与列表缓存 TTL 解耦：期间进入目录零请求。
    if reconcile_with_cloud(plugin, indices, root, &real, &mut index)? {
        put_cache(indices, &real, &index);
    }
    // 目录大小来自独立的 .fsctotals 图（缺失/损坏时按索引重建一次）；把本目录节点与最新索引同步。
    let _ = crate::totals::ensure_loaded_for(plugin);
    crate::totals::note_index_saved(plugin, &real, &index);
    let mut entries = index.entries;
    for entry in entries.iter_mut() {
        if entry.is_dir() {
            let child = join(entry.physical_base(&real), &entry.phys);
            if let Some(size) = crate::totals::size_of(plugin, &child) {
                entry.dir_size = Some(size);
            }
        }
    }
    entries.sort_by(|a, b| {
        (a.kind == EntryKind::File)
            .cmp(&(b.kind == EntryKind::File))
            .then(a.name.cmp(&b.name))
    });
    prefetch_media_links(plugin, &real, &entries);
    Ok(entries)
}

/// 目录列表出来后，为其中的图片/视频条目批量预热直链缓存：支持的渠道（百度/夸克）一次请求取多个直链，
/// 缩略图/预览/视频播放就不用逐个发元数据请求；已有有效直链的不会重复请求；不支持的渠道为空实现。
fn prefetch_media_links(plugin: &Arc<Plugin>, real: &str, entries: &[IndexEntry]) {
    const MAX_PREFETCH: usize = 120;
    let mut paths: Vec<String> = Vec::new();
    for entry in entries {
        if entry.is_dir() || entry.parts.is_empty() {
            continue;
        }
        let mime = entry.mime_or_guess();
        let kind = crate::ops::media_kind(&mime, &entry.name);
        if kind == "image" || kind == "video" {
            paths.push(join(entry.physical_base(real), &entry.parts[0]));
            if paths.len() >= MAX_PREFETCH {
                break;
            }
        }
    }
    if !paths.is_empty() {
        let _ = plugin.prefetch_links(&paths);
    }
}

/// 单级轻对账：比较当前目录索引与网盘实际列表，返回是否剔除过失效条目。
/// - 文件条目任一分片在云端不存在 → 判定外部删除了该文件，移除条目；
/// - 目录条目对应物理目录不存在 → 判定外部删除了该目录，移除条目（不递归扫描其内部）；
/// - 实际列表请求失败时跳过该物理基目录，绝不误删。
/// - 云端有但索引没有的物理对象属于外部上传（非 FSC 加密数据），不自动写入索引。
/// - 节流：每个物理基目录最多每 RECONCILE_TTL 真正 list 一次（F5 清空时间表强制对账）。
fn reconcile_with_cloud(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    real: &str,
    index: &mut index::IndexFile,
) -> Result<bool, String> {
    use std::collections::{HashMap, HashSet};
    if index.entries.is_empty() {
        return Ok(false);
    }
    let mut bases: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for entry in &index.entries {
        let base = entry.physical_base(real).to_string();
        if seen.insert(base.clone()) {
            bases.push(base);
        }
    }
    // 到期的物理基目录（从未对账过或距上次成功对账 ≥ RECONCILE_TTL）
    let now = Instant::now();
    let due: Vec<String> = {
        let cache = indices.lock().unwrap();
        bases
            .iter()
            .filter(|base| {
                cache
                    .reconcile_at
                    .get(*base)
                    .map_or(true, |at| now.duration_since(*at) >= RECONCILE_TTL)
            })
            .cloned()
            .collect()
    };
    if due.is_empty() {
        return Ok(false);
    }
    // 物理基目录 → 实际条目（文件名 → 是否目录）；None 表示列表失败（跳过该基目录的条目，且不计入已对账）
    let mut listings: HashMap<String, Option<HashMap<String, bool>>> = HashMap::new();
    for base in &due {
        // 只让这个物理基目录的实际列表缓存失效（纯本地清空，无网络成本），保证下面 list 看到云端最新状态；
        // 不再全量 refresh：保留直链与路径映射缓存，避免对账后读取索引时被迫重新解析/重取直链。
        let _ = plugin.invalidate_dir(base);
        let listing = plugin.list(base).ok().map(|items| {
            items
                .into_iter()
                .map(|it| (it.name, it.kind == fsc_plugin::EntryKind::Dir))
                .collect::<HashMap<String, bool>>()
        });
        listings.insert(base.clone(), listing);
    }
    {
        let mut cache = indices.lock().unwrap();
        if cache.reconcile_at.len() >= 256 {
            cache.reconcile_at.clear();
        }
        for (base, listing) in &listings {
            if listing.is_some() {
                cache.reconcile_at.insert(base.clone(), Instant::now());
            }
        }
    }
    let stale = |entry: &IndexEntry| -> bool {
        let base = entry.physical_base(real);
        let Some(Some(names)) = listings.get(base) else {
            return false;
        };
        if entry.is_dir() {
            names.get(&entry.phys).copied() != Some(true)
        } else {
            entry
                .parts
                .iter()
                .any(|p| names.get(p).copied() != Some(false))
        }
    };
    if !index.entries.iter().any(|e| stale(e)) {
        return Ok(false);
    }
    // 锁内重读最新索引后按同样条件剔除，避免覆盖并发写入的新条目；只保存一次。
    let _guard = index::lock_mutations();
    let mut latest = index::load_remote(plugin, real, root)?;
    let before = latest.entries.len();
    latest.entries.retain(|e| !stale(e));
    if latest.entries.len() == before {
        *index = latest;
        return Ok(false);
    }
    index::save_remote(plugin, real, root, &latest)?;
    *index = latest;
    Ok(true)
}

/// 逻辑目录 key → 解密后的显示路径：逐级用父目录索引把随机物理名替换成原名。
pub fn display_path(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    key: &str,
) -> String {
    let Ok(key) = normalize_remote(key) else {
        return key.to_string();
    };
    if key == "/" {
        return "/".to_string();
    }
    let mut logical = String::from("/");
    let mut real = String::new();
    for seg in key.split('/').filter(|s| !s.is_empty()) {
        let parent_real = if real.is_empty() {
            "/".to_string()
        } else {
            real.clone()
        };
        let loaded = index::load_remote_cached(plugin, indices, &parent_real, root).ok();
        let found = loaded
            .as_ref()
            .and_then(|idx| idx.entries.iter().find(|e| e.is_dir() && e.phys == seg));
        let name = found
            .map(|e| e.name.clone())
            .unwrap_or_else(|| seg.to_string());
        logical = join(&logical, &name);
        real = match found {
            Some(e) => join(e.physical_base(&parent_real), &e.phys),
            None => join(&parent_real, seg),
        };
    }
    logical
}

/// 网盘工作目录：网盘根目录下的明文目录，FSC 只在这个目录里维护索引与加密条目。
pub use fsc_index::WORK_DIR_NAME;

/// 确保网盘根目录下存在明文工作目录「云上时光」，返回其物理路径 `/云上时光`。
pub fn ensure_work_dir(plugin: &Arc<Plugin>) -> Result<String, String> {
    let path = join("/", WORK_DIR_NAME);
    match plugin.stat(&path) {
        Ok(entry) => {
            if entry.kind == fsc_plugin::EntryKind::Dir {
                Ok(path)
            } else {
                Err(format!(
                    "网盘根目录已存在同名文件「{WORK_DIR_NAME}」，无法作为工作目录"
                ))
            }
        }
        Err(e) if index::is_missing_error(&e) => {
            plugin
                .mkdir(&path)
                .map_err(|err| format!("创建工作目录「{WORK_DIR_NAME}」失败：{err}"))?;
            Ok(path)
        }
        Err(e) => Err(format!("检查工作目录「{WORK_DIR_NAME}」失败：{e}")),
    }
}

/// 解密后的显示路径 → 逻辑目录 key（输入框「转到」用）：
/// 网盘逻辑命名空间以工作目录 `/云上时光` 为根，`/` 或 `/云上时光` 都指向工作目录，
/// `/云上时光/原目录` 或 `/原目录` 都按工作目录里的索引逐级解析。
pub fn resolve_display_path(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    work_dir: &str,
    logical: &str,
) -> Result<String, String> {
    let work_dir = normalize_remote(work_dir)?;
    let logical = normalize_remote(logical)?;
    if logical == "/" {
        return Ok(work_dir);
    }
    let mut segments: Vec<&str> = logical.split('/').filter(|s| !s.is_empty()).collect();
    if segments.first().copied() == Some(WORK_DIR_NAME) {
        segments.remove(0);
    }
    let mut key = work_dir.clone();
    let mut real = resolve_dir_real(plugin, indices, root, &work_dir)?;
    for seg in segments {
        let index = index::load_remote_cached(plugin, indices, &real, root)?;
        let found = index
            .entries
            .iter()
            .find(|e| e.is_dir() && (e.name == seg || e.phys == seg));
        match found {
            Some(entry) => {
                key = join(&key, &entry.phys);
                real = join(entry.physical_base(&real), &entry.phys);
            }
            None => return Err(format!("找不到网盘目录：{seg}")),
        }
    }
    Ok(key)
}

/// 旧调用兼容（从根解析）；保留给未传工作目录的内部测试/工具。
#[allow(dead_code)]
pub fn resolve_display_path_from_root(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    logical: &str,
) -> Result<String, String> {
    resolve_display_path(plugin, indices, root, &join("/", WORK_DIR_NAME), logical)
}

/// 读网盘文本预览（最多 256 KiB）。
pub fn read_text_remote(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    key: &str,
) -> Result<(String, bool), String> {
    let (_parent_key, parent_real, index, pos) = find_entry_cached(plugin, indices, root, key)?;
    let entry = index.entries[pos].clone();
    if entry.is_dir() {
        return Err("这是目录，不能按文本读取".to_string());
    }
    let file = FileLoc::Remote {
        plugin: plugin.clone(),
        parent: parent_real,
        entry,
    }
    .open(root)?;
    let (buf, truncated) = file.read_prefix(TEXT_LIMIT as usize)?;
    Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

/// 新建一个加密目录：物理目录名随机，原名记进父目录索引。
/// 子目录的空 `.fscindex` 不再立即写盘（懒创建）：索引读取对缺失文件本就按空索引处理，
/// 省去建目录时一整轮「上传临时索引 + MOVE + 校验」请求；首次往里写入内容时才生成索引。
pub fn create_dir_remote(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    parent_key: &str,
    name: &str,
) -> Result<String, String> {
    let name = name.trim();
    validate_name(name)?;
    let parent_key = normalize_remote(parent_key)?;
    let _guard = index::lock_mutations();
    let parent_real = resolve_dir_real(plugin, indices, root, &parent_key)?;
    let mut index_file = index::load_remote(plugin, &parent_real, root)?;
    if index::name_taken(&index_file.entries, name) {
        return Err(format!("已存在同名条目：{name}"));
    }
    let phys = random_name();
    let dir_real = join(&parent_real, &phys);
    plugin.mkdir(&dir_real)?;
    index_file.entries.push(IndexEntry {
        name: name.to_string(),
        kind: EntryKind::Dir,
        phys,
        parts: Vec::new(),
        size: 0,
        mtime: ops::now_secs(),
        mime: None,
        phys_base: None,
        dir_size: None,
    });
    if let Err(e) = index::save_remote(plugin, &parent_real, root, &index_file) {
        let _ = plugin.remove(&dir_real);
        return Err(e);
    }
    put_cache(indices, &parent_real, &index_file);
    Ok(format!("已新建目录：{name}"))
}

/// 扫描工作目录 `/云上时光` 下的全部索引，统计每个物理分片/物理目录被多少索引条目引用。
/// 供删除/清理判断：仅当引用归零时才真正删除物理对象（共享目录/文件不删，保留给其他副本）。
/// 共享实现只沿索引里的目录条目递归（含 `phys_base` 指向别处的移动/复制目录），索引走会话缓存。
fn collect_physical_refs(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
) -> HashMap<String, usize> {
    let mut source = CacheIndexSource { plugin, indices, root };
    fsc_index::collect_refs(&mut source, &fsc_index::default_work_dir())
}

/// 删除网盘条目：删物理分片/目录并同步从父目录索引移除。
/// 按父目录分组：同一父目录下的多个条目只读一次索引、只保存一次（批量删除不再每项各下一份索引 + 各存一次）。
pub fn delete_remote(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    items: &[(String, bool)],
) -> Result<String, String> {
    let mut done = 0usize;
    let mut first_error: Option<String> = None;
    let mut failed_parents: Vec<String> = Vec::new();
    // 引用计数：共享的物理分片/目录只有在最后一个引用被删时才真正清理。
    // 同一索引代次内复用上次结果（每次 .fscindex 落盘都会推进代次使其失效），避免连续删除反复全量扫描。
    let cached_refs = {
        let gen = index::index_generation();
        indices
            .lock()
            .unwrap()
            .refs
            .as_ref()
            .filter(|(at, _)| *at == gen)
            .map(|(_, refs)| refs.clone())
    };
    let mut refs = match cached_refs {
        Some(refs) => refs,
        None => collect_physical_refs(plugin, indices, root),
    };
    // 按父目录逻辑 key 分组（保持首次出现顺序）
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for (key, _is_dir) in items {
        match index::split_remote_key(key) {
            Ok((parent_key, name)) => {
                if let Some(group) = groups.iter_mut().find(|(p, _)| p == &parent_key) {
                    group.1.push(name);
                } else {
                    groups.push((parent_key, vec![name]));
                }
            }
            Err(e) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
    }
    for (parent_key, names) in groups {
        let mut group_first_err: Option<String> = None;
        let outcome = (|| -> Result<usize, String> {
            let _guard = index::lock_mutations();
            let parent_real = resolve_dir_real(plugin, indices, root, &parent_key)?;
            // 写操作保留 fresh 读：锁内一次读入该父目录最新索引，整组处理完只保存一次。
            let mut index = index::load_remote(plugin, &parent_real, root)?;
            let mut removed = 0usize;
            let mut changed = false;
            for name in &names {
                let Some(pos) = index.entries.iter().position(|e| e.matches_key_name(name)) else {
                    if group_first_err.is_none() {
                        group_first_err = Some(format!(
                            "目录索引里找不到条目：{}",
                            export_name(name)
                        ));
                    }
                    continue;
                };
                let entry = index.entries[pos].clone();
                let base = entry.physical_base(&parent_real).to_string();
                let result = (|| -> Result<(), String> {
                    if entry.is_dir() {
                        let real = join(&base, &entry.phys);
                        if fsc_index::dec_ref(&mut refs, &real) == 0 {
                            let mut store = CachePhysicalStore { plugin, indices, root };
                            fsc_index::purge_dir(&mut store, &real, &mut refs, 0)?;
                        }
                    } else {
                        let mut failed_part = None;
                        for part in &entry.parts {
                            let pkey = join(&base, part);
                            if fsc_index::dec_ref(&mut refs, &pkey) == 0 {
                                if let Err(e) = plugin.remove(&pkey) {
                                    if failed_part.is_none() && !index::is_missing_error(&e) {
                                        failed_part = Some(format!("{}：{e}", entry.name));
                                    }
                                }
                            }
                        }
                        // 某个分片删不掉时仍移除条目：否则索引会继续引用已经被删掉的分片。
                        // 残留的物理分片不再被任何索引引用，之后可由「清理孤儿」回收。
                        if let Some(e) = failed_part {
                            if group_first_err.is_none() {
                                group_first_err = Some(format!(
                                    "{e}（分片未删除，可稍后用清理孤儿回收）"
                                ));
                            }
                        }
                    }
                    Ok(())
                })();
                match result {
                    Ok(()) => {
                        index.entries.remove(pos);
                        changed = true;
                        removed += 1;
                    }
                    Err(e) => {
                        if group_first_err.is_none() {
                            group_first_err = Some(e);
                        }
                    }
                }
            }
            if changed {
                index::save_remote(plugin, &parent_real, root, &index)?;
                put_cache(indices, &parent_real, &index);
            }
            Ok(removed)
        })();
        match outcome {
            Ok(removed) => done += removed,
            Err(e) => {
                if group_first_err.is_none() {
                    group_first_err = Some(e);
                }
                if !failed_parents.iter().any(|x| x == &parent_key) {
                    failed_parents.push(parent_key.clone());
                }
            }
        }
        if let Some(e) = group_first_err {
            if first_error.is_none() {
                first_error = Some(e);
            }
            // 该父目录下有条目失败：让索引缓存失效，下次重读避免残留旧快照。
            if let Ok(real) = resolve_dir_real(plugin, indices, root, &parent_key) {
                drop_cache(indices, &real);
            }
        }
    }
    for p in failed_parents {
        if let Ok(real) = resolve_dir_real(plugin, indices, root, &p) {
            drop_cache(indices, &real);
        }
    }
    // 引用计数缓存：成功时按当前索引代次保存（后续删除直接命中），有失败则清掉等下次重算。
    {
        let mut cache = indices.lock().unwrap();
        if first_error.is_none() {
            cache.refs = Some((index::index_generation(), refs));
        } else {
            cache.refs = None;
        }
    }
    match first_error {
        Some(e) => Err(format!("已删除 {done} 个，失败：{e}")),
        None => Ok(format!("已删除 {done} 个条目")),
    }
}

/// 重命名：只改父目录 `.fscindex` 里的原名并上传这一个很小的索引文件；不读取/上传任何密文文件。
pub fn rename_remote(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    key: &str,
    _is_dir: bool,
    new_name: &str,
) -> Result<String, String> {
    let new_name = new_name.trim();
    validate_name(new_name)?;
    let _guard = index::lock_mutations();
    let (_parent_key, parent_real, mut index, pos) = find_entry(plugin, indices, root, key)?;
    if index
        .entries
        .iter()
        .enumerate()
        .any(|(i, e)| i != pos && index::name_taken(std::slice::from_ref(e), new_name))
    {
        return Err(format!("已存在同名条目：{new_name}"));
    }
    index.entries[pos].name = new_name.to_string();
    index::save_remote(plugin, &parent_real, root, &index)?;
    put_cache(indices, &parent_real, &index);
    Ok(format!("已重命名为 {new_name}"))
}

/// 解密到本机临时文件，再用系统默认程序打开。
pub fn open_with_system_remote(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    key: &str,
    name: &str,
) -> Result<String, String> {
    let (_parent_key, parent_real, index, pos) = find_entry_cached(plugin, indices, root, key)?;
    let entry = index.entries[pos].clone();
    if entry.is_dir() {
        return Err("目录不能用系统程序打开".to_string());
    }
    let file = FileLoc::Remote {
        plugin: plugin.clone(),
        parent: parent_real,
        entry,
    }
    .open(root)?;
    let path = ops::temp_open_path(name);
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
    ops::spawn_open(&path)?;
    Ok(format!("已用系统程序打开 {name}"))
}
