//! 全局搜索：按名称子串遍历当前空间索引树（不区分大小写）。
//! 只读 `.fscindex`，遇到缺失/损坏索引跳过对应子树，不阻断其余结果。

use std::collections::HashSet;

use fsc_index::join_path;
use serde::Serialize;

use crate::Space;

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub key: String,
    pub name: String,
    pub kind: &'static str,
    pub size: u64,
    pub mtime: i64,
    pub mime: String,
    /// 所在逻辑目录 key。
    pub dir: String,
}

impl Space {
    /// 在当前空间索引树中搜索名称包含 `query` 的条目，最多返回 `limit` 条（1–500）。
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 500);
        let mut hits = Vec::new();
        let mut seen = HashSet::new();
        let root = self.work_dir.clone();
        self.search_dir(&root, &root, &q, limit, &mut hits, &mut seen, 0);
        Ok(hits)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_dir(
        &self,
        logical_dir: &str,
        real_dir: &str,
        q: &str,
        limit: usize,
        hits: &mut Vec<SearchHit>,
        seen: &mut HashSet<String>,
        depth: usize,
    ) {
        if depth > 64 || hits.len() >= limit || !seen.insert(real_dir.to_string()) {
            return;
        }
        let Ok(index) = self.load_index(real_dir) else {
            return;
        };
        for e in &index.entries {
            if hits.len() >= limit {
                return;
            }
            // 逻辑 key 与 Browser 列表一致：目录用物理目录名（phys），文件用第一个物理分片名。
            let key = e.remote_key(logical_dir);
            if e.name.to_lowercase().contains(q) {
                hits.push(SearchHit {
                    key: key.clone(),
                    name: e.name.clone(),
                    kind: if e.is_dir() { "dir" } else { "file" },
                    size: if e.is_dir() {
                        e.dir_size.unwrap_or(0)
                    } else {
                        e.size
                    },
                    mtime: e.mtime,
                    mime: if e.is_dir() {
                        String::new()
                    } else {
                        e.mime_or_guess()
                    },
                    dir: logical_dir.to_string(),
                });
            }
            if e.is_dir() {
                let child_real = join_path(e.physical_base(real_dir), &e.phys);
                let child_key = join_path(logical_dir, &e.phys);
                self.search_dir(&child_key, &child_real, q, limit, hits, seen, depth + 1);
            }
        }
    }
}
