//! 网盘空间目录大小表（B 方案）：每个网盘空间工作目录根一个加密小文件 `.fsctotals`，
//! 记录“物理目录真实路径 → 直接文件字节 own + 子目录引用边 kids（真实路径 → 引用次数）”，
//! 目录总大小按 `own + Σ count × size(child)` 在图（DAG）上计算，天然严格支持共享目录别名
//! （同账号目录复制/移动共享同一物理目录）而无需拷贝子树。
//!
//! 运行期只在内存更新图（由 `save_remote` 钩子按最新目录索引同步节点、`on_index_saved` 触发），
//! 写盘只在 `flush_for` / `flush_all_dirty`（任务结束/列目录对账后）发生一次。
//! `.fsctotals` 只是派生缓存：缺失或损坏时由全工作目录 `.fscindex` 重建。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use fsc_core::{open_blob, ReadAt};
use fsc_plugin::Plugin;
use serde::{Deserialize, Serialize};

use crate::index::{self, IndexFile};
use crate::remote;

use fsc_index::TOTALS_NAME;

const TOTALS_TMP_NAME: &str = ".fsctotals.new";
const TOTALS_AAD: &[u8] = b"fsc-totals-v1";
const TOTALS_VERSION: u32 = 1;
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DEPTH: usize = 128;

fn default_version() -> u32 {
    TOTALS_VERSION
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredNode {
    /// 该物理目录索引里直接文件条目的大小之和。
    #[serde(default)]
    own: u64,
    /// 子目录引用边：子目录真实路径 → 引用次数（同账号复制/移动共享目录时为多次）。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    kids: HashMap<String, u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredTotals {
    #[serde(default = "default_version")]
    v: u32,
    #[serde(default)]
    nodes: HashMap<String, StoredNode>,
}

/// 内存目录大小图。
#[derive(Clone)]
pub struct TotalsTree {
    root: String,
    nodes: HashMap<String, StoredNode>,
    /// 派生大小缓存（不落盘）：`size(node) = own + Σ count × size(child)`。
    sizes: HashMap<String, u64>,
}

impl TotalsTree {
    pub fn new(root: &str) -> Self {
        let mut nodes = HashMap::new();
        nodes.insert(root.to_string(), StoredNode::default());
        let mut t = Self {
            root: root.to_string(),
            nodes,
            sizes: HashMap::new(),
        };
        t.recompute_sizes();
        t
    }

    /// 目录真实路径对应的总大小（含所有子目录与文件明文大小）。
    pub fn size_of(&self, real: &str) -> Option<u64> {
        self.sizes.get(real).copied()
    }

    /// 从根按 `kids` 重建所有可达节点的大小缓存（DAG：共享节点只算一次，环路安全跳过）。
    fn recompute_sizes(&mut self) {
        let mut sizes: HashMap<String, u64> = HashMap::new();
        let mut visiting: HashSet<String> = HashSet::new();
        let root = self.root.clone();
        let nodes = &self.nodes;
        fn calc(
            path: &str,
            nodes: &HashMap<String, StoredNode>,
            sizes: &mut HashMap<String, u64>,
            visiting: &mut HashSet<String>,
        ) -> u64 {
            if let Some(v) = sizes.get(path) {
                return *v;
            }
            if !visiting.insert(path.to_string()) {
                return 0; // 环保护（正常操作不会产生环）
            }
            let mut total = 0u64;
            if let Some(node) = nodes.get(path) {
                total = node.own;
                for (child, count) in &node.kids {
                    total = total.saturating_add(calc(child, nodes, sizes, visiting).saturating_mul(*count as u64));
                }
            }
            visiting.remove(path);
            sizes.insert(path.to_string(), total);
            total
        }
        calc(&root, nodes, &mut sizes, &mut visiting);
        self.sizes = sizes;
    }

    /// 按某个物理目录的最新 `.fscindex` 同步节点（own 与子目录引用边），有变化返回 true。
    pub fn sync_node_from_index(&mut self, parent_real: &str, index: &IndexFile) -> bool {
        let parent_real = parent_real.trim_end_matches('/');
        let parent_real = if parent_real.is_empty() { "/" } else { parent_real };
        let mut new_own = 0u64;
        let mut new_kids: HashMap<String, u32> = HashMap::new();
        for entry in &index.entries {
            if entry.is_dir() {
                let child = remote::join(entry.physical_base(parent_real), &entry.phys);
                *new_kids.entry(child).or_insert(0) += 1;
            } else {
                new_own = new_own.saturating_add(entry.size);
            }
        }
        let mut nodes_changed = false;
        for child in new_kids.keys() {
            if !self.nodes.contains_key(child) {
                self.nodes.insert(child.clone(), StoredNode::default());
                nodes_changed = true;
            }
        }
        if !self.nodes.contains_key(parent_real) {
            self.nodes.insert(parent_real.to_string(), StoredNode::default());
            nodes_changed = true;
        }
        let changed = match self.nodes.get(parent_real) {
            Some(node) => nodes_changed || node.own != new_own || node.kids != new_kids,
            None => true,
        };
        if !changed {
            return false;
        }
        let node = self.nodes.entry(parent_real.to_string()).or_default();
        node.own = new_own;
        node.kids = new_kids;
        self.recompute_sizes();
        true
    }

    fn ensure_children_nodes(&mut self) {
        let mut seen: HashSet<String> = HashSet::new();
        let mut stack = vec![self.root.clone()];
        while let Some(path) = stack.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            let kids: Vec<String> = match self.nodes.get(&path) {
                Some(node) => node.kids.keys().cloned().collect(),
                None => continue,
            };
            for child in kids {
                if !self.nodes.contains_key(&child) {
                    self.nodes.insert(child.clone(), StoredNode::default());
                }
                stack.push(child);
            }
        }
    }

    fn from_stored(root: &str, stored: StoredTotals) -> Result<Self, String> {
        if stored.v != TOTALS_VERSION {
            return Err(format!("目录大小表版本不支持：{}", stored.v));
        }
        if !stored.nodes.contains_key(root) {
            return Err("目录大小表缺少根节点".to_string());
        }
        let mut tree = Self {
            root: root.to_string(),
            nodes: stored.nodes,
            sizes: HashMap::new(),
        };
        tree.ensure_children_nodes();
        tree.recompute_sizes();
        Ok(tree)
    }

    fn to_stored(&self) -> StoredTotals {
        StoredTotals {
            v: TOTALS_VERSION,
            nodes: self.nodes.clone(),
        }
    }

    pub fn to_bytes(&self, root: &fsc_core::RootKey) -> Result<Vec<u8>, String> {
        let json = serde_json::to_vec(&self.to_stored()).map_err(|e| e.to_string())?;
        Ok(fsc_core::seal_blob(root, TOTALS_AAD, &json))
    }

    pub fn from_bytes(root: &fsc_core::RootKey, work_dir: &str, bytes: &[u8]) -> Result<Self, String> {
        let plain = open_blob(root, TOTALS_AAD, bytes).map_err(|e| format!("目录大小表解密失败：{e}"))?;
        let stored: StoredTotals =
            serde_json::from_slice(&plain).map_err(|e| format!("目录大小表解析失败：{e}"))?;
        Self::from_stored(work_dir, stored)
    }
}

/// 每个已连接网盘空间的目录大小内存状态。
pub struct TotalsState {
    plugin: Arc<Plugin>,
    root: fsc_core::RootKey,
    work_dir: String,
    tree: Option<TotalsTree>,
    /// 内存中是否有尚未写盘的变更。
    dirty: bool,
    /// 变更计数：flush 期间又有新变更时不能误清 dirty。
    rev: u64,
    /// 保存索引时大小表尚未加载（或损坏/重建中）：下次加载时直接按索引重建。
    needs_rebuild: bool,
}

static REGISTRY: OnceLock<Mutex<HashMap<usize, Arc<Mutex<TotalsState>>>>> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<usize, Arc<Mutex<TotalsState>>>> {
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn plugin_key(plugin: &Arc<Plugin>) -> usize {
    Arc::as_ptr(plugin) as usize
}

/// 连接建立后注册该网盘空间的目录大小状态（与 `RemoteCache` 同生命周期）。
pub fn register(plugin: &Arc<Plugin>, root: fsc_core::RootKey, work_dir: &str) -> Arc<Mutex<TotalsState>> {
    let state = Arc::new(Mutex::new(TotalsState {
        plugin: plugin.clone(),
        root,
        work_dir: remote::normalize_remote(work_dir).unwrap_or_else(|_| work_dir.trim().to_string()),
        tree: None,
        dirty: false,
        rev: 0,
        needs_rebuild: false,
    }));
    registry().lock().unwrap().insert(plugin_key(plugin), state.clone());
    state
}

pub fn unregister(plugin: &Arc<Plugin>) {
    registry().lock().unwrap().remove(&plugin_key(plugin));
}

fn state_of(plugin: &Arc<Plugin>) -> Option<Arc<Mutex<TotalsState>>> {
    registry().lock().unwrap().get(&plugin_key(plugin)).cloned()
}

fn sidecar_path(work_dir: &str) -> String {
    remote::join(work_dir, TOTALS_NAME)
}

fn write_sidecar(plugin: &Arc<Plugin>, work_dir: &str, bytes: &[u8]) -> Result<(), String> {
    let path = sidecar_path(work_dir);
    let tmp = remote::join(work_dir, TOTALS_TMP_NAME);
    let write_to = |target: &str| -> Result<(), String> {
        let mut writer = plugin.open_write(target, bytes.len() as u64)?;
        use std::io::Write;
        writer.write_all(bytes).map_err(|e| format!("写入目录大小表失败：{e}"))?;
        writer.finish()
    };
    if let Err(e) = write_to(&tmp) {
        let _ = plugin.remove(&tmp);
        return Err(e);
    }
    if plugin.supports(fsc_plugin::capability::MOVE) && plugin.rename(&tmp, &path).is_ok() {
        return Ok(());
    }
    let result = write_to(&path);
    let _ = plugin.remove(&tmp);
    result
}

fn load_sidecar(plugin: &Arc<Plugin>, root: &fsc_core::RootKey, work_dir: &str) -> Result<Option<TotalsTree>, String> {
    let path = sidecar_path(work_dir);
    match plugin.open_read(&path) {
        Ok(file) => {
            let size = file.size();
            if size == 0 || size > MAX_BYTES {
                return Err("目录大小表文件异常".to_string());
            }
            let mut buf = vec![0u8; size as usize];
            file.read_exact_at(0, &mut buf)
                .map_err(|e| format!("读取目录大小表失败：{e}"))?;
            TotalsTree::from_bytes(root, work_dir, &buf).map(Some)
        }
        Err(e) if index::is_missing_error(&e) => Ok(None),
        Err(e) => Err(format!("读取目录大小表失败：{e}")),
    }
}

/// 从工作目录的真实目录树 + 各目录 `.fscindex` 重建整个大小图（sidecar 缺失/损坏/需要迁移时）。
pub fn rebuild_from_indexes(
    plugin: &Arc<Plugin>,
    root: &fsc_core::RootKey,
    work_dir: &str,
) -> Result<TotalsTree, String> {
    let work_dir = remote::normalize_remote(work_dir)?;
    let mut tree = TotalsTree::new(&work_dir);
    let mut visited: HashSet<String> = HashSet::new();
    let mut stack: Vec<(String, usize)> = vec![(work_dir.clone(), 0)];
    while let Some((real, depth)) = stack.pop() {
        if depth > MAX_DEPTH || !visited.insert(real.clone()) {
            continue;
        }
        let index = index::load_remote(plugin, &real, root)?;
        let _ = tree.sync_node_from_index(&real, &index);
        for entry in &index.entries {
            if entry.is_dir() {
                let child = remote::join(entry.physical_base(&real), &entry.phys);
                if !visited.contains(&child) {
                    stack.push((child, depth + 1));
                }
            }
        }
    }
    Ok(tree)
}

fn ensure_loaded_locked(
    plugin: &Arc<Plugin>,
    state: &Arc<Mutex<TotalsState>>,
) -> Result<(), String> {
    let need_load = {
        let g = state.lock().unwrap();
        g.tree.is_none() || g.needs_rebuild
    };
    if !need_load {
        return Ok(());
    }
    let (root, work_dir, force_rebuild) = {
        let g = state.lock().unwrap();
        (g.root.duplicate(), g.work_dir.clone(), g.needs_rebuild)
    };
    let (tree, dirty) = if force_rebuild {
        (rebuild_from_indexes(plugin, &root, &work_dir)?, true)
    } else {
        match load_sidecar(plugin, &root, &work_dir) {
            Ok(Some(tree)) => (tree, false),
            Ok(None) => (rebuild_from_indexes(plugin, &root, &work_dir)?, true),
            Err(e) => {
                eprintln!("[大小表] {work_dir} 读取失败（{e}），按索引重建");
                (rebuild_from_indexes(plugin, &root, &work_dir)?, true)
            }
        }
    };
    let mut g = state.lock().unwrap();
    if g.tree.is_none() || g.needs_rebuild {
        g.tree = Some(tree);
        if dirty != g.dirty {
            g.dirty = dirty;
            g.rev += 1;
        }
        g.needs_rebuild = false;
    }
    Ok(())
}

/// 确保已注册空间的目录大小表已加载（未注册的插件直接跳过，返回 Ok(false)）。
pub fn ensure_loaded_for(plugin: &Arc<Plugin>) -> Result<bool, String> {
    let Some(state) = state_of(plugin) else {
        return Ok(false);
    };
    ensure_loaded_locked(plugin, &state)?;
    Ok(true)
}

/// `save_remote` 成功后的钩子：按最新索引同步对应物理目录节点（纯内存，不写盘）。
pub fn note_index_saved(plugin: &Arc<Plugin>, parent_real: &str, index_file: &IndexFile) {
    let Some(state) = state_of(plugin) else {
        return;
    };
    let mut g = state.lock().unwrap();
    if g.needs_rebuild || g.tree.is_none() {
        g.needs_rebuild = true;
        return;
    }
    let changed = g
        .tree
        .as_mut()
        .map(|tree| tree.sync_node_from_index(parent_real, index_file))
        .unwrap_or(false);
    if changed {
        g.dirty = true;
        g.rev += 1;
    }
}

/// 查询某物理目录的总大小（需要先 `ensure_loaded_for`）。
pub fn size_of(plugin: &Arc<Plugin>, real: &str) -> Option<u64> {
    let state = state_of(plugin)?;
    let g = state.lock().unwrap();
    g.tree.as_ref().and_then(|t| t.size_of(real))
}

/// 串行化各空间 `.fsctotals` 的写盘（避免并发 flush 写同一个 `.fsctotals.new` 临时名）。
static FLUSH_LOCK: Mutex<()> = Mutex::new(());

/// 把某个空间状态中有变更的大小表写盘一次（任务结束 / 列目录对账后调用）。
fn flush_state(state: &Arc<Mutex<TotalsState>>) -> Result<(), String> {
    let _flush_guard = FLUSH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (bytes, rev, plugin, work_dir) = {
        let g = state.lock().unwrap();
        if !g.dirty || g.tree.is_none() || g.needs_rebuild {
            return Ok(());
        }
        let tree = g.tree.as_ref().unwrap();
        (tree.to_bytes(&g.root)?, g.rev, g.plugin.clone(), g.work_dir.clone())
    };
    write_sidecar(&plugin, &work_dir, &bytes)?;
    let mut g = state.lock().unwrap();
    if g.rev == rev {
        g.dirty = false;
    }
    Ok(())
}

/// 把某个空间内存中有变更的大小表写盘一次。
pub fn flush_for(plugin: &Arc<Plugin>) -> Result<(), String> {
    let Some(state) = state_of(plugin) else {
        return Ok(());
    };
    flush_state(&state)
}

/// 所有已注册空间中把有变更的大小表各写盘一次（队列任务结束 / 同步结束调用）。
pub fn flush_all_dirty() {
    let states: Vec<Arc<Mutex<TotalsState>>> = registry()
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();
    for state in states {
        if let Err(e) = flush_state(&state) {
            eprintln!("[大小表] 写盘失败：{e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::IndexEntry;

    fn entry_dir(name: &str, phys: &str) -> IndexEntry {
        IndexEntry {
            name: name.to_string(),
            kind: fsc_core::EntryKind::Dir,
            phys: phys.to_string(),
            parts: Vec::new(),
            size: 0,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        }
    }
    fn entry_file(name: &str, parts: &[&str], size: u64) -> IndexEntry {
        IndexEntry {
            name: name.to_string(),
            kind: fsc_core::EntryKind::File,
            phys: String::new(),
            parts: parts.iter().map(|s| s.to_string()).collect(),
            size,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        }
    }
    fn idx(entries: Vec<IndexEntry>) -> IndexFile {
        IndexFile {
            version: index::INDEX_VERSION,
            entries,
        }
    }

    #[test]
    fn sizes_handle_nested_and_shared_alias_strictly() {
        let work = "/云上时光";
        let mut tree = TotalsTree::new(work);
        // 根目录：直接文件 100 + 两个目录条目（A 与 B）
        let a = "/云上时光/physA";
        let b = "/云上时光/physB";
        let sub = "/云上时光/physA/subphys";
        tree.sync_node_from_index(work, &idx(vec![
            entry_file("root.bin", &["p0"], 100),
            entry_dir("A", "physA"),
            entry_dir("B", "physB"),
        ]));
        tree.sync_node_from_index(a, &idx(vec![
            entry_file("f1", &["p1"], 40),
            entry_dir("sub", "subphys"),
        ]));
        tree.sync_node_from_index(sub, &idx(vec![entry_file("deep", &["p2"], 60)]));
        tree.sync_node_from_index(b, &idx(Vec::new()));
        // 同账号复制 A 到 B 下的别名目录（共享物理目录 /云上时光/physA，phys_base 指回原物理父目录）
        let mut alias = entry_dir("A-copy", "physA");
        alias.phys_base = Some(work.to_string());
        tree.sync_node_from_index(b, &idx(vec![alias]));
        assert_eq!(tree.size_of(sub), Some(60));
        assert_eq!(tree.size_of(a), Some(100));
        assert_eq!(tree.size_of(b), Some(100));
        assert_eq!(tree.size_of(work), Some(100 + 100 + 100));

        // 修改共享物理目录 A 里的文件（own 变化）：A、B（共享别名）、根都必须同步变化
        tree.sync_node_from_index(a, &idx(vec![
            entry_file("f1", &["p1"], 90),
            entry_dir("sub", "subphys"),
        ]));
        assert_eq!(tree.size_of(a), Some(150));
        assert_eq!(tree.size_of(b), Some(150), "共享目录别名分支必须同步变大");
        assert_eq!(tree.size_of(work), Some(100 + 150 + 150));

        // 移动：把子目录从 A 移到 B（物理目录 sub 不变）
        tree.sync_node_from_index(a, &idx(vec![entry_file("f1", &["p1"], 90)]));
        let mut alias2 = entry_dir("A-copy", "physA");
        alias2.phys_base = Some(work.to_string());
        let mut moved = entry_dir("sub-moved", "subphys");
        moved.phys_base = Some(a.to_string());
        tree.sync_node_from_index(b, &idx(vec![alias2, moved]));
        assert_eq!(tree.size_of(a), Some(90));
        assert_eq!(tree.size_of(b), Some(90 + 60));
        assert_eq!(tree.size_of(work), Some(100 + 90 + 150));

        // 序列化往返
        let root_key = fsc_core::RootKey::from_bytes([5u8; 32]);
        let bytes = tree.to_bytes(&root_key).unwrap();
        let back = TotalsTree::from_bytes(&root_key, work, &bytes).unwrap();
        assert_eq!(back.size_of(work), Some(340));
        assert_eq!(back.size_of(b), Some(150));
    }
}
