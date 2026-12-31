//! 数据校验与修复工具：扫描索引/分片完整性、列出孤儿物理文件并可清理。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use fsc_core::{ReadAt, RootKey};
use fsc_plugin::{EntryKind, Plugin};
use tauri::State;

use crate::file::FileLoc;
use crate::index::{self, RemoteCache};
use crate::state::AppState;

// 报告结构复用共享 crate 的定义（与安卓端 `fsc-space::maintain` 同一套字段与序列化格式）。
pub use fsc_space::{BrokenItem, IndexCandidate, MaintainReport};

fn is_index_like(name: &str) -> bool {
    name != index::INDEX_NAME && name.to_ascii_lowercase().contains("fscindex")
}

fn read_remote_bytes(plugin: &Arc<Plugin>, path: &str, limit: u64) -> Option<Vec<u8>> {
    let file = plugin.open_read(path).ok()?;
    let size = file.size();
    if size == 0 || size > limit {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    file.read_exact_at(0, &mut buf).ok()?;
    Some(buf)
}

fn local_index_candidates(dir: &Path, root: &RootKey, reps: &mut MaintainReport) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if !is_index_like(&name) {
            continue;
        }
        let p = ent.path();
        if !p.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&p) else { continue };
        if let Ok(idx) = index::decode_index_bytes(&bytes, root) {
            if !idx.entries.is_empty() {
                reps.index_candidates.push(IndexCandidate {
                    path: p.to_string_lossy().into_owned(),
                    name,
                    entries: idx.entries.len(),
                });
            }
        }
    }
}

fn scan_local(dir: &Path, root: &RootKey, reps: &mut MaintainReport, referenced: &mut HashSet<PathBuf>) {
    let idx = match index::load_local(dir, root) {
        Ok(v) => v,
        Err(e) => {
            reps.broken.push(BrokenItem {
                path: dir.to_string_lossy().into_owned(),
                name: index::INDEX_NAME.to_string(),
                reason: format!("索引无法读取：{e}"),
            });
            return;
        }
    };
    reps.dirs += 1;
    for e in &idx.entries {
        if e.is_dir() {
            let child = dir.join(&e.phys);
            if child.is_dir() {
                scan_local(&child, root, reps, referenced);
            } else {
                reps.broken.push(BrokenItem {
                    path: child.to_string_lossy().into_owned(),
                    name: e.name.clone(),
                    reason: "目录缺失".to_string(),
                });
            }
        } else {
            reps.files += 1;
            reps.parts += e.parts.len();
            for p in &e.parts {
                referenced.insert(dir.join(p));
            }
            let loc = FileLoc::Local {
                parent: dir.to_path_buf(),
                entry: e.clone(),
            };
            if let Err(reason) = loc.open(root) {
                let p0 = e.parts.first().cloned().unwrap_or_default();
                reps.broken.push(BrokenItem {
                    path: dir.join(p0).to_string_lossy().into_owned(),
                    name: e.name.clone(),
                    reason,
                });
            }
        }
    }
}

fn collect_local_orphans(dir: &Path, referenced: &HashSet<PathBuf>, out: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(".fscindex") {
            continue;
        }
        if p.is_dir() {
            collect_local_orphans(&p, referenced, out);
        } else if !referenced.contains(&p) {
            out.push(p.to_string_lossy().into_owned());
        }
    }
}

struct RemoteScan {
    plugin: Arc<Plugin>,
    cache: Arc<Mutex<RemoteCache>>,
    root: RootKey,
    referenced: HashSet<String>,
    dirs_seen: HashSet<String>,
    physical_dirs: Vec<String>,
    /// 物理目录 → 实际条目列表：每个目录只 list 一次（孤儿检查与索引候选检查共用）。
    items_by_dir: std::collections::HashMap<String, Vec<fsc_plugin::Entry>>,
    depth_guard: usize,
}

impl RemoteScan {
    fn scan(&mut self, real: &str, reps: &mut MaintainReport) {
        if self.depth_guard > 64 || !self.dirs_seen.insert(real.to_string()) {
            return;
        }
        self.depth_guard += 1;
        // 只读校验：优先复用会话内已缓存的索引（最近列过/保存过的目录不再重下一份 .fscindex）。
        let idx = match index::load_remote_cached(&self.plugin, &self.cache, real, &self.root) {
            Ok(v) => v,
            Err(e) => {
                reps.broken.push(BrokenItem {
                    path: real.to_string(),
                    name: index::INDEX_NAME.to_string(),
                    reason: format!("索引无法读取：{e}"),
                });
                self.depth_guard -= 1;
                return;
            }
        };
        reps.dirs += 1;
        self.physical_dirs.push(real.to_string());
        for e in &idx.entries {
            if e.is_dir() {
                let child = crate::remote::join(e.physical_base(real), &e.phys);
                self.scan(&child, reps);
            } else {
                reps.files += 1;
                reps.parts += e.parts.len();
                let base = e.physical_base(real).to_string();
                for p in &e.parts {
                    self.referenced.insert(crate::remote::join(&base, p));
                }
                let loc = FileLoc::Remote {
                    plugin: self.plugin.clone(),
                    parent: real.to_string(),
                    entry: e.clone(),
                };
                if let Err(reason) = loc.open(&self.root) {
                    let p0 = e.parts.first().cloned().unwrap_or_default();
                    reps.broken.push(BrokenItem {
                        path: crate::remote::join(&base, &p0),
                        name: e.name.clone(),
                        reason,
                    });
                }
            }
        }
        self.depth_guard -= 1;
    }

    /// 某个物理目录的实际条目（每个目录只向网盘 list 一次，供孤儿检查与索引候选检查复用）。
    fn dir_items(&mut self, dir: &str) -> Vec<fsc_plugin::Entry> {
        if let Some(items) = self.items_by_dir.get(dir) {
            return items.clone();
        }
        let items = self.plugin.list(dir).unwrap_or_default();
        self.items_by_dir.insert(dir.to_string(), items.clone());
        items
    }

    fn collect_orphans(&mut self, reps: &mut MaintainReport) {
        let dirs = self.physical_dirs.clone();
        for dir in dirs {
            let items = self.dir_items(&dir);
            for it in items {
                if it.kind == EntryKind::File
                    && !it.name.starts_with(".fscindex")
                    && !it.name.starts_with(".fsctotals")
                    && !self.referenced.contains(&crate::remote::join(&dir, &it.name))
                {
                    reps.orphans.push(crate::remote::join(&dir, &it.name));
                }
            }
        }
    }
    /// 检查目录下名字像索引的文件（服务端冲突改名产生的候选），复用同一份目录列表。
    fn collect_index_candidates(&mut self, real: &str, reps: &mut MaintainReport) {
        let items = self.dir_items(real);
        for it in items {
            if it.kind != EntryKind::File || !is_index_like(&it.name) {
                continue;
            }
            let path = crate::remote::join(real, &it.name);
            let Some(bytes) = read_remote_bytes(&self.plugin, &path, 64 * 1024 * 1024) else {
                continue;
            };
            if let Ok(idx) = index::decode_index_bytes(&bytes, &self.root) {
                if !idx.entries.is_empty() {
                    reps.index_candidates.push(IndexCandidate {
                        path,
                        name: it.name,
                        entries: idx.entries.len(),
                    });
                }
            }
        }
    }
}

fn scan_local_scope(dir: &Path, root: &RootKey) -> Result<MaintainReport, String> {
    if !dir.is_dir() {
        return Err(format!("目录不存在：{}", dir.display()));
    }
    let mut reps = MaintainReport {
        scope: dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut referenced: HashSet<PathBuf> = HashSet::new();
    scan_local(dir, root, &mut reps, &mut referenced);
    collect_local_orphans(dir, &referenced, &mut reps.orphans);
    // 可恢复的索引文件不算孤儿（避免“清理孤儿”误删唯一可恢复的索引）。
    local_index_candidates(dir, root, &mut reps);
    reps.index_candidates.sort_by(|a, b| b.entries.cmp(&a.entries).then(b.name.cmp(&a.name)));
    reps.orphans.retain(|o| !reps.index_candidates.iter().any(|c| &c.path == o));
    reps.orphans.sort();
    Ok(reps)
}

fn scan_remote_scope(state: &AppState, dir: &str) -> Result<(MaintainReport, RemoteScan), String> {
    let active = state.active_remote.lock().unwrap().clone().ok_or("还没有连接网盘")?;
    let guard = state.remotes.lock().unwrap();
    let conn = guard.get(&active).ok_or("网盘连接已失效，请重新连接")?;
    let plugin = conn.plugin.clone();
    let cache = conn.indices.clone();
    let root = state.root.duplicate();
    let real = crate::remote::resolve_dir_real(&plugin, &cache, &root, dir)?;
    drop(guard);
    let mut scan = RemoteScan {
        plugin,
        cache,
        root,
        referenced: HashSet::new(),
        dirs_seen: HashSet::new(),
        physical_dirs: Vec::new(),
        items_by_dir: std::collections::HashMap::new(),
        depth_guard: 0,
    };
    let mut reps = MaintainReport {
        scope: dir.to_string(),
        ..Default::default()
    };
    scan.scan(&real, &mut reps);
    scan.collect_orphans(&mut reps);
    scan.collect_index_candidates(&real, &mut reps);
    reps.index_candidates.sort_by(|a, b| b.entries.cmp(&a.entries).then(b.name.cmp(&a.name)));
    reps.orphans.retain(|o| !reps.index_candidates.iter().any(|c| &c.path == o));
    reps.orphans.sort();
    Ok((reps, scan))
}

/// 校验指定目录（本机物理目录或网盘逻辑目录）整棵子树的索引与分片，并列出未被任何索引引用的孤儿文件。
#[tauri::command(async)]
pub fn maintain_scan(state: State<'_, AppState>, dir: String, remote: bool) -> Result<MaintainReport, String> {
    let dir = dir.trim();
    if dir.is_empty() {
        return Err("请先选择要校验的目录".to_string());
    }
    if remote {
        Ok(scan_remote_scope(&state, dir)?.0)
    } else {
        scan_local_scope(Path::new(dir), &state.root)
    }
}

/// 清理孤儿期间的互斥闸门：阻止传输队列/镜像同步启动新任务，退出时恢复并唤醒排队任务。
struct MaintenanceGuard<'a> {
    state: &'a AppState,
}

impl Drop for MaintenanceGuard<'_> {
    fn drop(&mut self) {
        self.state.maintenance.store(false, Ordering::SeqCst);
        self.state.queue.kick();
    }
}

/// 进入维护模式：置位全局标志后确认没有正在运行的传输/同步任务。
/// 置位与检查的先后顺序保证「检查期间新任务无法启动，已在运行的任务必然被看到」。
fn begin_maintenance(state: &AppState) -> Result<MaintenanceGuard<'_>, String> {
    if state.maintenance.swap(true, Ordering::SeqCst) {
        return Err("已有维护操作正在进行，请稍候".to_string());
    }
    let guard = MaintenanceGuard { state };
    state.queue.assert_idle()?;
    if state.sync.is_running() {
        return Err("有镜像同步任务正在运行，请等待完成或取消后再清理孤儿文件".to_string());
    }
    Ok(guard)
}

/// 重新扫描并删除所有孤儿物理文件（只删第二次扫描仍然判定为孤儿的文件；不触碰索引与任何被引用分片）。
/// 清理期间阻止新的传输/同步任务启动，已有任务在运行时拒绝执行（在途上传的分片尚未写入索引）。
#[tauri::command(async)]
pub fn maintain_clean_orphans(state: State<'_, AppState>, dir: String, remote: bool) -> Result<String, String> {
    let dir = dir.trim();
    if dir.is_empty() {
        return Err("请先选择要清理的目录".to_string());
    }
    let _maintenance = begin_maintenance(&state)?;
    if remote {
        let (reps, scan) = scan_remote_scope(&state, dir)?;
        let mut removed = 0usize;
        let mut first_err = None;
        for path in &reps.orphans {
            match scan.plugin.remove(path) {
                Ok(()) => removed += 1,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(format!("{path}：{e}"));
                    }
                }
            }
        }
        match first_err {
            Some(e) => Err(format!("已清理 {removed} 个孤儿，失败：{e}")),
            None => Ok(format!("已清理 {removed} 个孤儿文件")),
        }
    } else {
        let base = Path::new(dir);
        let reps = scan_local_scope(base, &state.root)?;
        let mut removed = 0usize;
        let mut first_err = None;
        for path in &reps.orphans {
            let p = Path::new(path);
            if !p.starts_with(base) || !p.is_file() {
                continue;
            }
            match std::fs::remove_file(p) {
                Ok(()) => removed += 1,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(format!("{path}：{e}"));
                    }
                }
            }
        }
        match first_err {
            Some(e) => Err(format!("已清理 {removed} 个孤儿，失败：{e}")),
            None => Ok(format!("已清理 {removed} 个孤儿文件")),
        }
    }
}

/// 用指定的可恢复索引候选修复当前目录的正式索引（`.fscindex`）：
/// 校验候选能被根密钥解出非空索引后，写回正式 `.fscindex`（本机原子替换 / 网盘走 save_remote），
/// 删除候选文件并清理缓存；返回恢复后的条目数。
#[tauri::command(async)]
pub fn maintain_repair_index(
    state: State<'_, AppState>,
    dir: String,
    remote: bool,
    candidate: String,
) -> Result<String, String> {
    let dir = dir.trim();
    if dir.is_empty() {
        return Err("请先选择要修复的目录".to_string());
    }
    if remote {
        let (reps, scan) = scan_remote_scope(&state, dir)?;
        let cand = reps
            .index_candidates
            .iter()
            .find(|c| c.path == candidate)
            .ok_or("候选索引不存在或无法恢复")?;
        let data = read_remote_bytes(&scan.plugin, &cand.path, 64 * 1024 * 1024)
            .ok_or("读取候选索引文件失败")?;
        let idx = index::decode_index_bytes(&data, &state.root)?;
        let count = idx.entries.len();
        let parent = candidate
            .rsplit_once('/')
            .map(|(p, _)| if p.is_empty() { "/" } else { p })
            .unwrap_or("/");
        {
            let _guard = index::lock_mutations();
            index::save_remote(&scan.plugin, parent, &state.root, &idx)?;
            let _ = scan.plugin.remove(&candidate);
        }
        if let Some(active) = state.active_remote.lock().unwrap().clone() {
            if let Some(conn) = state.remotes.lock().unwrap().get(&active) {
                conn.indices.lock().unwrap().indices.remove(parent);
            }
        }
        Ok(format!(
            "已恢复目录索引：{} 个条目（来源 {}）；请刷新该目录查看",
            count, cand.name
        ))
    } else {
        let base = Path::new(dir);
        let reps = scan_local_scope(base, &state.root)?;
        let cand = reps
            .index_candidates
            .iter()
            .find(|c| c.path == candidate)
            .ok_or("候选索引不存在或无法恢复")?;
        let data = std::fs::read(&cand.path).map_err(|e| format!("读取候选索引失败：{e}"))?;
        let idx = index::decode_index_bytes(&data, &state.root)?;
        let count = idx.entries.len();
        {
            let _guard = index::lock_mutations();
            index::save_local(base, &state.root, &idx)?;
            let _ = std::fs::remove_file(&cand.path);
        }
        Ok(format!(
            "已恢复目录索引：{} 个条目（来源 {}）；请刷新该目录查看",
            count, cand.name
        ))
    }
}
