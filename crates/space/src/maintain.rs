//! 维护与校验（平台无关，桌面/安卓共用候选）：
//! 扫描目录子树的 `.fscindex` 与物理分片完整性、列出未被任何索引引用的孤儿文件并清理、
//! 用可恢复的候选索引修复正式 `.fscindex`。
//! 算法与桌面 `src-tauri/src/maintain.rs` 保持一致，仅依赖 `fsc_plugin::Backend`。

use std::collections::{HashMap, HashSet};

use fsc_core::RootKey;
use fsc_index::{decode_index, join_path, INDEX_NAME};
use fsc_plugin::{Backend, EntryKind};
use serde::Serialize;

use crate::{Space, OPS_LOCK};

#[derive(Serialize, Clone, Debug)]
pub struct BrokenItem {
    pub path: String,
    pub name: String,
    pub reason: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct IndexCandidate {
    pub path: String,
    pub name: String,
    pub entries: usize,
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct MaintainReport {
    pub scope: String,
    pub dirs: usize,
    pub files: usize,
    pub parts: usize,
    pub broken: Vec<BrokenItem>,
    pub orphans: Vec<String>,
    pub index_candidates: Vec<IndexCandidate>,
}

fn is_index_like(name: &str) -> bool {
    name != INDEX_NAME && name.to_ascii_lowercase().contains("fscindex")
}

fn read_remote_bytes(backend: &dyn Backend, path: &str, limit: u64) -> Option<Vec<u8>> {
    let entry = backend.stat(path).ok()?;
    if entry.size == 0 || entry.size > limit {
        return None;
    }
    let mut buf = Vec::with_capacity(entry.size as usize);
    backend
        .read_all(path, &mut |piece| {
            buf.extend_from_slice(piece);
            Ok(())
        })
        .ok()?;
    Some(buf)
}

struct RemoteScan<'a> {
    space: &'a Space,
    root: RootKey,
    referenced: HashSet<String>,
    dirs_seen: HashSet<String>,
    physical_dirs: Vec<String>,
    /// 物理目录 → 实际条目列表：每个目录只 list 一次（孤儿检查与索引候选检查共用）。
    items_by_dir: HashMap<String, Vec<fsc_plugin::Entry>>,
}

impl RemoteScan<'_> {
    fn dir_items(&mut self, dir: &str) -> Vec<fsc_plugin::Entry> {
        if let Some(items) = self.items_by_dir.get(dir) {
            return items.clone();
        }
        let items = self.space.backend.list(dir).unwrap_or_default();
        self.items_by_dir.insert(dir.to_string(), items.clone());
        items
    }

    fn scan(&mut self, real: &str, reps: &mut MaintainReport, depth: usize) {
        if depth > 64 || !self.dirs_seen.insert(real.to_string()) {
            return;
        }
        let idx = match self.space.load_index(real) {
            Ok(v) => v,
            Err(e) => {
                reps.broken.push(BrokenItem {
                    path: real.to_string(),
                    name: INDEX_NAME.to_string(),
                    reason: format!("索引无法读取：{e}"),
                });
                return;
            }
        };
        reps.dirs += 1;
        self.physical_dirs.push(real.to_string());
        for e in &idx.entries {
            if e.is_dir() {
                let child = join_path(e.physical_base(real), &e.phys);
                self.scan(&child, reps, depth + 1);
            } else {
                reps.files += 1;
                reps.parts += e.parts.len();
                let base = e.physical_base(real).to_string();
                let existing: HashSet<String> = self
                    .dir_items(&base)
                    .into_iter()
                    .map(|it| it.name)
                    .collect();
                let mut missing: Option<String> = None;
                for p in &e.parts {
                    let full = join_path(&base, p);
                    self.referenced.insert(full);
                    if missing.is_none() && !existing.contains(p) {
                        missing = Some(p.clone());
                    }
                }
                if e.parts.is_empty() {
                    reps.broken.push(BrokenItem {
                        path: base,
                        name: e.name.clone(),
                        reason: "索引条目没有任何物理分片".to_string(),
                    });
                } else if let Some(p) = missing {
                    reps.broken.push(BrokenItem {
                        path: join_path(&base, &p),
                        name: e.name.clone(),
                        reason: format!("分片缺失：{p}"),
                    });
                }
            }
        }
    }

    fn collect_orphans(&mut self, reps: &mut MaintainReport) {
        let dirs = self.physical_dirs.clone();
        for dir in dirs {
            let items = self.dir_items(&dir);
            for it in items {
                if it.kind == EntryKind::File
                    && !it.name.starts_with(".fscindex")
                    && !it.name.starts_with(".fsctotals")
                    && !self.referenced.contains(&join_path(&dir, &it.name))
                {
                    reps.orphans.push(join_path(&dir, &it.name));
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
            let path = join_path(real, &it.name);
            let Some(bytes) = read_remote_bytes(self.space.backend.as_ref(), &path, 64 * 1024 * 1024)
            else {
                continue;
            };
            if let Ok(idx) = decode_index(&bytes, &self.root) {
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

impl Space {
    fn scan_remote(&self, dir: &str) -> Result<(MaintainReport, RemoteScan<'_>), String> {
        let real = self.resolve_dir_real(dir)?;
        let mut scan = RemoteScan {
            space: self,
            root: self.root.duplicate(),
            referenced: HashSet::new(),
            dirs_seen: HashSet::new(),
            physical_dirs: Vec::new(),
            items_by_dir: HashMap::new(),
        };
        let mut reps = MaintainReport {
            scope: dir.to_string(),
            ..Default::default()
        };
        scan.scan(&real, &mut reps, 0);
        scan.collect_orphans(&mut reps);
        scan.collect_index_candidates(&real, &mut reps);
        reps.index_candidates
            .sort_by(|a, b| b.entries.cmp(&a.entries).then(b.name.cmp(&a.name)));
        reps.orphans
            .retain(|o| !reps.index_candidates.iter().any(|c| &c.path == o));
        reps.orphans.sort();
        Ok((reps, scan))
    }

    /// 校验指定逻辑目录整棵子树的索引与分片完整性，并列出未被任何索引引用的孤儿文件。
    pub fn maintain_scan(&self, dir: &str) -> Result<MaintainReport, String> {
        if dir.trim().is_empty() {
            return Err("请先选择要校验的目录".to_string());
        }
        Ok(self.scan_remote(dir)?.0)
    }

    /// 重新扫描并删除所有孤儿物理文件（只删第二次扫描仍然判定为孤儿的文件；不触碰索引与任何被引用分片）。
    pub fn maintain_clean_orphans(&self, dir: &str) -> Result<String, String> {
        if dir.trim().is_empty() {
            return Err("请先选择要清理的目录".to_string());
        }
        let _guard = OPS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (reps, _scan) = self.scan_remote(dir)?;
        let mut removed = 0usize;
        let mut first_err: Option<String> = None;
        for path in &reps.orphans {
            match self.backend.remove(path) {
                Ok(()) => removed += 1,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(format!("{path}：{e}"));
                    }
                }
            }
        }
        if let Some(cache) = &self.ref_cache {
            cache.clear();
        }
        match first_err {
            Some(e) => Err(format!("已清理 {removed} 个孤儿，失败：{e}")),
            None => Ok(format!("已清理 {removed} 个孤儿文件")),
        }
    }

    /// 重建整棵索引树的目录大小（`dir_size`）：自底向上计算并写回发生变化的目录索引。
    /// 返回（更新的目录索引数，根目录总大小字节数）。
    pub fn maintain_rebuild_dir_sizes(&self) -> Result<(usize, u64), String> {
        let _guard = OPS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = self.work_dir.clone();
        let mut seen = HashSet::new();
        let mut changed = 0usize;
        let total = self.rebuild_dir_sizes(&root, &mut seen, &mut changed, 0)?;
        if let Some(cache) = &self.ref_cache {
            cache.clear();
        }
        Ok((changed, total))
    }

    fn rebuild_dir_sizes(
        &self,
        real_dir: &str,
        seen: &mut HashSet<String>,
        changed: &mut usize,
        depth: usize,
    ) -> Result<u64, String> {
        if depth > 64 || !seen.insert(real_dir.to_string()) {
            return Ok(0);
        }
        let mut index = self.load_index(real_dir)?;
        let mut dirty = false;
        let mut total = 0u64;
        for e in index.entries.iter_mut() {
            if e.is_dir() {
                let child_real = join_path(e.physical_base(real_dir), &e.phys);
                let child_total = self.rebuild_dir_sizes(&child_real, seen, changed, depth + 1)?;
                if e.dir_size != Some(child_total) {
                    e.dir_size = Some(child_total);
                    dirty = true;
                }
                total = total.saturating_add(child_total);
            } else {
                total = total.saturating_add(e.size);
            }
        }
        if dirty {
            self.save_index(real_dir, &index)?;
            *changed += 1;
        }
        Ok(total)
    }

    /// 用指定的可恢复索引候选修复当前目录的正式索引（`.fscindex`）：
    /// 校验候选能被根密钥解出非空索引后，写回正式 `.fscindex`，删除候选文件并清理缓存；返回恢复后的条目数。
    pub fn maintain_repair_index(&self, dir: &str, candidate: &str) -> Result<String, String> {
        if dir.trim().is_empty() {
            return Err("请先选择要修复的目录".to_string());
        }
        let _guard = OPS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (reps, _scan) = self.scan_remote(dir)?;
        let cand = reps
            .index_candidates
            .iter()
            .find(|c| c.path == candidate)
            .ok_or("候选索引不存在或无法恢复")?;
        let data = read_remote_bytes(self.backend.as_ref(), &cand.path, 64 * 1024 * 1024)
            .ok_or("读取候选索引文件失败")?;
        let idx = decode_index(&data, &self.root)?;
        let count = idx.entries.len();
        let parent = candidate
            .rsplit_once('/')
            .map(|(p, _)| if p.is_empty() { "/" } else { p })
            .unwrap_or("/");
        self.save_index(parent, &idx)?;
        let _ = self.backend.remove(candidate);
        if let Some(cache) = &self.ref_cache {
            cache.clear();
        }
        Ok(format!(
            "已恢复目录索引：{} 个条目（来源 {}）；请刷新该目录查看",
            count, cand.name
        ))
    }
}
