//! 目录级加密索引：每个被管理的目录里有一个 `.fscindex`（根密钥 AES-GCM 加密的 JSON），
//! 记录该目录下每个逻辑条目的原名与物理密文文件（各物理分片）的映射。
//! 改名只修改索引文件，与文件内容完全无关。

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use fsc_core::{export_name, guess_mime, open_blob, random_name, seal_blob, EntryKind, ReadAt, RootKey};
use fsc_plugin::Plugin;
use serde::{Deserialize, Serialize};

use crate::remote::join;

pub const INDEX_NAME: &str = ".fscindex";
pub const INDEX_BAK_NAME: &str = ".fscindex.bak";
/// 网盘侧写新索引时的临时文件：写完用插件 MOVE 原子替换正式索引，写一半失败不会破坏旧索引。
pub const INDEX_TMP_NAME: &str = ".fscindex.new";
const INDEX_AAD: &[u8] = b"fsc-index-v2";
pub(crate) const INDEX_VERSION: u32 = 1;
const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;

fn default_version() -> u32 {
    INDEX_VERSION
}

#[derive(Clone, Debug, Serialize, Deserialize)]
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

/// 进程内所有目录索引「读-改-写」的全局互斥锁：并行加密/复制/新建/改名/删除同时修改同一目录索引时
/// 必须串行并基于最新索引合并，否则后写会用旧快照覆盖先写，导致条目丢失（两个文件夹并行加密丢了一个根条目）。
pub static MUTATION_LOCK: Mutex<()> = Mutex::new(());

pub fn lock_mutations() -> std::sync::MutexGuard<'static, ()> {
    MUTATION_LOCK.lock().unwrap_or_else(|e| e.into_inner())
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
            join(parent, &self.phys)
        } else {
            join(parent, self.parts.first().map(String::as_str).unwrap_or(""))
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

#[derive(Clone, Debug, Serialize, Deserialize)]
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

/// 网盘索引落盘代次：每成功保存一次 `.fscindex` 自增，用于让依赖全工作目录引用计数的缓存失效。
static INDEX_GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn index_generation() -> u64 {
    INDEX_GENERATION.load(Ordering::Acquire)
}

fn bump_generation() {
    INDEX_GENERATION.fetch_add(1, Ordering::AcqRel);
}

/// 已连接的网盘会话里某个逻辑目录的列表结果缓存：短时间重复进入同一目录时直接复用，零网盘请求。
/// `generation` 记录生成时的索引代次：任何一次 `.fscindex` 落盘都会推进代次，使旧列表自动失效。
pub struct DirListing {
    pub at: std::time::Instant,
    pub generation: u64,
    /// 该逻辑目录对应的真实物理目录。
    pub real: String,
    pub entries: Vec<IndexEntry>,
}

/// 已连接的网盘会话里的缓存：物理目录路径 → 索引（Arc 共享）、逻辑目录 → 列表结果、引用计数。
#[derive(Default)]
pub struct RemoteCache {
    pub indices: HashMap<String, Arc<IndexFile>>,
    /// 全工作目录物理引用计数缓存：(索引代次, 引用表)。
    pub(crate) refs: Option<(u64, crate::remote::PhysicalRefs)>,
    /// 逻辑目录路径 → 列表结果缓存（配合 TTL 与索引代次校验）。
    pub listings: HashMap<String, DirListing>,
    /// 物理基目录 → 上次成功对账（云端实际 list 比对）的时间。
    /// 对账与列表缓存 TTL 解耦：列表 30s 过期后仍复用缓存索引重算（零请求），
    /// 只有距上次对账超过 RECONCILE_TTL（10 分钟）的物理基目录才重新 list 对账；手动刷新（F5）清空本表强制对账。
    pub reconcile_at: HashMap<String, std::time::Instant>,
    /// 列表缓存命中 / 未命中次数（排查与测试用）。
    pub listing_hits: u64,
    pub listing_misses: u64,
}

fn encode_index(index: &IndexFile, root: &RootKey) -> Result<Vec<u8>, String> {
    let mut copy = index.clone();
    copy.version = INDEX_VERSION;
    let json = serde_json::to_vec(&copy).map_err(|e| format!("序列化目录索引失败：{e}"))?;
    Ok(seal_blob(root, INDEX_AAD, &json))
}

/// 解密并解析任意一份索引文件字节（用于校验/修复工具识别可恢复的索引候选）。
pub fn decode_index_bytes(bytes: &[u8], root: &RootKey) -> Result<IndexFile, String> {
    decode_index(bytes, root)
}

fn decode_index(bytes: &[u8], root: &RootKey) -> Result<IndexFile, String> {
    let plain = open_blob(root, INDEX_AAD, bytes).map_err(|e| format!("目录索引解密失败：{e}"))?;
    let index: IndexFile =
        serde_json::from_slice(&plain).map_err(|e| format!("目录索引解析失败：{e}"))?;
    if index.version != INDEX_VERSION {
        return Err(format!("目录索引版本不支持：{}", index.version));
    }
    Ok(index)
}

pub fn load_local(parent: &Path, root: &RootKey) -> Result<IndexFile, String> {
    let path = parent.join(INDEX_NAME);
    match fs::read(&path) {
        Ok(bytes) => match decode_index(&bytes, root) {
            Ok(index) => Ok(index),
            Err(primary_err) => {
                // 主索引损坏时回退到上一次保存留下的备份（INDEX_BAK_NAME）。
                let bak = parent.join(INDEX_BAK_NAME);
                match fs::read(&bak).map_err(|e| e.to_string()).and_then(|b| decode_index(&b, root)) {
                    Ok(index) => {
                        eprintln!("[索引] {} 损坏（{primary_err}），已回退到备份索引", path.display());
                        Ok(index)
                    }
                    Err(_) => Err(primary_err),
                }
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(IndexFile::default()),
        Err(e) => Err(format!("读取目录索引失败：{e}")),
    }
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

/// 递归补齐本机目录索引里缺失的子目录大小（`dir_size == None`），直接写盘（不走大小传播，避免递归）。
fn ensure_local_dir_sizes(
    dir: &Path,
    root: &RootKey,
    depth: usize,
    persist: bool,
) -> Result<u64, String> {
    if depth > 64 {
        return Err("目录层级过深".to_string());
    }
    let mut idx = load_local(dir, root)?;
    let mut changed = false;
    for i in 0..idx.entries.len() {
        if idx.entries[i].is_dir() && idx.entries[i].dir_size.is_none() {
            let child = dir.join(&idx.entries[i].phys);
            let total = if child.is_dir() {
                ensure_local_dir_sizes(&child, root, depth + 1, persist)?
            } else {
                0
            };
            idx.entries[i].dir_size = Some(total);
            changed = true;
        }
    }
    if changed && persist {
        save_local_raw(dir, root, &idx)?;
    }
    Ok(dir_total(&idx.entries))
}

/// 从某个本机目录开始向上传播目录总大小：更新它在父目录索引里的 `dir_size`，直到根或值不变。
fn propagate_local_from(dir: &Path, root: &RootKey) -> Result<(), String> {
    let mut current = dir.to_path_buf();
    let mut total = ensure_local_dir_sizes(&current, root, 0, true)?;
    for _ in 0..64 {
        let Some(parent) = current.parent() else { break };
        let Some(phys) = current.file_name().and_then(|s| s.to_str()) else {
            break;
        };
        if phys.is_empty() {
            break;
        }
        let mut pidx = match load_local(parent, root) {
            Ok(v) => v,
            Err(_) => break,
        };
        let Some(pos) = pidx
            .entries
            .iter()
            .position(|e| e.is_dir() && e.phys == phys)
        else {
            break;
        };
        if pidx.entries[pos].dir_size == Some(total) {
            break;
        }
        pidx.entries[pos].dir_size = Some(total);
        let parent_total = dir_total(&pidx.entries);
        save_local_raw(parent, root, &pidx)?;
        current = parent.to_path_buf();
        total = parent_total;
    }
    Ok(())
}

/// 补齐本机某个目录索引里缺失的子目录大小并持久化（列目录时一次性迁移旧索引）。
pub fn fill_dir_sizes_local(dir: &Path, root: &RootKey) -> Result<(), String> {
    if !dir.is_dir() {
        return Ok(());
    }
    ensure_local_dir_sizes(dir, root, 0, true).map(|_| ())
}

pub fn save_local(parent: &Path, root: &RootKey, index: &IndexFile) -> Result<(), String> {
    save_local_raw(parent, root, index)?;
    if let Err(e) = propagate_local_from(parent, root) {
        eprintln!("[索引] 更新目录总大小失败 {}：{e}", parent.display());
    }
    Ok(())
}

fn save_local_raw(parent: &Path, root: &RootKey, index: &IndexFile) -> Result<(), String> {
    let path = parent.join(INDEX_NAME);
    let bytes = encode_index(index, root)?;
    // 每次保存用独立临时名（并发写入不会互相踩，崩溃残留也不会被当成索引）；写完 fsync 再原子替换。
    let tmp = parent.join(format!("{INDEX_NAME}.{}.tmp", random_name()));
    {
        let mut file = fs::File::create(&tmp).map_err(|e| format!("写入目录索引失败：{e}"))?;
        if let Err(e) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("写入目录索引失败：{e}"));
        }
    }
    // 覆盖前保留上一版为备份索引（供损坏时回退）。
    if path.is_file() {
        let bak = parent.join(INDEX_BAK_NAME);
        let _ = fs::copy(&path, &bak);
    }
    // 不能先删旧索引再改名：那样中间存在「索引已删、新索引未就位」的窗口，崩溃/断电即整个目录条目丢失。
    // Rust 的 rename 在 Windows 上用 MOVEFILE_REPLACE_EXISTING 原子替换目标，失败时旧索引保持原样。
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("保存目录索引失败：{e}"));
    }
    Ok(())
}

pub fn is_missing_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    error.contains("找不到")
        || error.contains("不存在")
        || error.contains("没有返回该路径")
        || lower.contains("not found")
        || lower.contains("404")
}

pub fn load_remote(plugin: &Arc<Plugin>, parent: &str, root: &RootKey) -> Result<IndexFile, String> {
    let path = join(parent, INDEX_NAME);
    match plugin.open_read(&path) {
        Ok(file) => {
            let size = file.size();
            if size > MAX_INDEX_BYTES {
                return Err("目录索引异常过大".to_string());
            }
            let mut buf = vec![0u8; size as usize];
            if size > 0 {
                file.read_exact_at(0, &mut buf)
                    .map_err(|e| format!("读取目录索引失败：{e}"))?;
            }
            decode_index(&buf, root)
        }
        Err(e) if is_missing_error(&e) => Ok(IndexFile::default()),
        Err(e) => Err(format!("读取目录索引失败：{e}")),
    }
}

pub fn save_remote(
    plugin: &Arc<Plugin>,
    parent: &str,
    root: &RootKey,
    index: &IndexFile,
) -> Result<(), String> {
    save_remote_raw(plugin, parent, root, index)?;
    // 目录大小由独立的 .fsctotals 图维护：这里只把最新索引对应的节点同步进内存图，不写盘。
    crate::totals::note_index_saved(plugin, parent, index);
    Ok(())
}

fn save_remote_raw(
    plugin: &Arc<Plugin>,
    parent: &str,
    root: &RootKey,
    index: &IndexFile,
) -> Result<(), String> {
    let bytes = encode_index(index, root)?;
    let path = join(parent, INDEX_NAME);
    let tmp = join(parent, INDEX_TMP_NAME);
    // 先写临时文件再原子替换：中途写失败/断网只会留下未完成的临时文件，旧索引保持完好。
    // 注意：调用方必须在 MUTATION_LOCK 内「重读最新索引 → 合并 → 保存」，否则原子替换不解决丢更新。
    let write_to = |target: &str| -> Result<(), String> {
        let mut writer = plugin.open_write(target, bytes.len() as u64)?;
        writer
            .write_all(&bytes)
            .map_err(|e| format!("写入目录索引失败：{e}"))?;
        writer.finish()
    };
    if let Err(e) = write_to(&tmp) {
        let _ = plugin.remove(&tmp);
        return Err(e);
    }
    // 读回正式索引并与刚保存的内容逐字段对比：某些服务端同名冲突时会静默改名成
    // 「(时间戳).原名」或在同大小情况下留下旧内容，仅比大小不可靠。
    let saved_ok = |plugin: &Arc<Plugin>| -> bool {
        let Ok(file) = plugin.open_read(&path) else {
            return false;
        };
        let size = file.size();
        if size == 0 || size > MAX_INDEX_BYTES {
            return false;
        }
        let mut buf = vec![0u8; size as usize];
        if file.read_exact_at(0, &mut buf).is_err() {
            return false;
        }
        let Ok(decoded) = decode_index(&buf, root) else {
            return false;
        };
        let mut want = index.clone();
        want.version = INDEX_VERSION;
        serde_json::to_value(&want).ok() == serde_json::to_value(&decoded).ok()
    };
    if plugin.supports(fsc_plugin::capability::MOVE) {
        if plugin.rename(&tmp, &path).is_ok() {
            // 首次保存（该连接尚未确认 MOVE 可靠）回读整份索引逐字段校验一次；
            // 通过后本连接内信任该插件的 MOVE 原子替换，后续保存不再每次回读下载整份索引。
            if plugin.move_verified() || saved_ok(plugin) {
                plugin.mark_move_verified();
                bump_generation();
                return Ok(());
            }
            eprintln!("[索引] 改名后校验失败，退回直接覆盖写入：{path}");
        }
        // 个别插件（或服务端）不支持覆盖式 MOVE：退回直接写正式索引，再清掉临时文件。
    }
    let result = write_to(&path);
    let _ = plugin.remove(&tmp);
    result?;
    if !saved_ok(plugin) {
        return Err(format!("目录索引保存后校验失败：{path}"));
    }
    bump_generation();
    Ok(())
}

/// 强制从网盘重新读取目标目录索引并写入缓存（列目录 / 改名前使用）。
pub fn load_remote_forced(
    plugin: &Arc<Plugin>,
    cache: &Arc<Mutex<RemoteCache>>,
    parent: &str,
    root: &RootKey,
) -> Result<IndexFile, String> {
    let index = load_remote(plugin, parent, root)?;
    cache
        .lock()
        .unwrap()
        .indices
        .insert(parent.to_string(), Arc::new(index.clone()));
    Ok(index)
}

/// 优先从缓存取祖先目录索引，缓存没有再读网盘；命中时返回 Arc（O(1)，不深拷贝整份索引）。
pub fn load_remote_cached(
    plugin: &Arc<Plugin>,
    cache: &Arc<Mutex<RemoteCache>>,
    parent: &str,
    root: &RootKey,
) -> Result<Arc<IndexFile>, String> {
    if let Some(hit) = cache.lock().unwrap().indices.get(parent).cloned() {
        return Ok(hit);
    }
    let index = load_remote(plugin, parent, root)?;
    let arc = Arc::new(index);
    cache
        .lock()
        .unwrap()
        .indices
        .insert(parent.to_string(), arc.clone());
    Ok(arc)
}


/// 本机：按物理 key（目录物理路径 / 文件首分片路径）找到所在父目录、索引与条目下标。
pub fn find_local(key: &Path, root: &RootKey) -> Result<(PathBuf, IndexFile, usize), String> {
    let parent = key
        .parent()
        .ok_or_else(|| format!("无效的条目路径：{}", key.display()))?
        .to_path_buf();
    let name = key
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("无效的条目路径：{}", key.display()))?;
    let index = load_local(&parent, root)?;
    let pos = index
        .entries
        .iter()
        .position(|e| e.matches_key_name(name))
        .ok_or_else(|| format!("目录索引里找不到条目：{}", export_name(name)))?;
    Ok((parent, index, pos))
}

/// 网盘：把 key 拆成（父目录，物理名）。
pub fn split_remote_key(key: &str) -> Result<(String, String), String> {
    let norm = crate::remote::normalize_remote(key);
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



/// 目录索引里是否已有同名条目（忽略大小写与首尾空白，按用户直觉判重）。
pub fn name_taken(entries: &[IndexEntry], name: &str) -> bool {
    let target = name.trim().to_lowercase();
    entries
        .iter()
        .any(|e| e.name.trim().to_lowercase() == target)
}
