//! 目录级加密索引：每个被管理的目录里有一个 `.fscindex`（根密钥 AES-GCM 加密的 JSON），
//! 记录该目录下每个逻辑条目的原名与物理密文文件（各物理分片）的映射。
//! 改名只修改索引文件，与文件内容完全无关。

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use fsc_core::{export_name, random_name, ReadAt, RootKey};
use fsc_plugin::Plugin;

// 索引模型、编解码、路径规则与引用计数统一来自共享 crate `fsc-index`（安卓端同样使用），
// 这里重导出以保持桌面端既有 `crate::index::*` 调用面不变，避免两端各维护一份实现。
pub use fsc_index::{
    decode_index, decode_index_bytes, dir_total, encode_index, is_missing_error, merge_entries,
    name_taken, IndexEntry, IndexFile, INDEX_BAK_NAME, INDEX_NAME, INDEX_TMP_NAME, INDEX_VERSION,
};
use fsc_index::MAX_INDEX_BYTES;

use crate::remote::join;

/// 进程内所有目录索引「读-改-写」的全局互斥锁：并行加密/复制/新建/改名/删除同时修改同一目录索引时
/// 必须串行并基于最新索引合并，否则后写会用旧快照覆盖先写，导致条目丢失（两个文件夹并行加密丢了一个根条目）。
pub static MUTATION_LOCK: Mutex<()> = Mutex::new(());

pub fn lock_mutations() -> std::sync::MutexGuard<'static, ()> {
    MUTATION_LOCK.lock().unwrap_or_else(|e| e.into_inner())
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
    pub(crate) refs: Option<(u64, HashMap<String, usize>)>,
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
    fsc_index::split_key(key)
}
