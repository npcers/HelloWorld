//! 与平台无关的网盘空间写操作（桌面/安卓共用候选）：
//! 远端 `.fscindex` 读写（MOVE 原子替换/直写回退）、新建目录、重命名、删除（物理引用计数）、
//! 加密分片上传、失效 `.fsctotals`（由 PC 端按索引自动重建）。
//! 仅依赖 `fsc_plugin::Backend`，不使用插件进程/命名管道。

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use fsc_browse::{decode_index, encode_index, join_path, IndexEntry, IndexFile};
use fsc_core::{
    encrypt_stream, guess_mime, random_name, sealed_len, EncryptOptions, EntryKind, RootKey,
    DEFAULT_CHUNK_SIZE,
};
use fsc_plugin::Backend;

/// 写操作全局串行（单进程内一次只做一个索引修改/上传/删除）。
static OPS_LOCK: Mutex<()> = Mutex::new(());
const INDEX_NAME: &str = ".fscindex";
const INDEX_TMP_NAME: &str = ".fscindex.new";
const TOTALS_NAME: &str = ".fsctotals";
const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;

fn is_missing(e: &str) -> bool {
    let low = e.to_ascii_lowercase();
    e.contains("找不到")
        || e.contains("不存在")
        || e.contains("没有返回该路径")
        || low.contains("not found")
        || low.contains("404")
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn normalize(path: &str) -> String {
    let mut out = String::new();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        out.push('/');
        out.push_str(seg);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

fn split_key(key: &str) -> Result<(String, String), String> {
    let norm = normalize(key);
    if norm == "/" {
        return Err("不能对根目录执行此操作".to_string());
    }
    let pos = norm.rfind('/').unwrap_or(0);
    let parent = if pos == 0 { "/".to_string() } else { norm[..pos].to_string() };
    let name = norm[pos + 1..].to_string();
    if name.is_empty() {
        return Err("路径为空".to_string());
    }
    Ok((parent, name))
}

fn name_taken(entries: &[IndexEntry], name: &str) -> bool {
    let target = name.trim().to_lowercase();
    entries.iter().any(|e| e.name.trim().to_lowercase() == target)
}

/// 一组物理分片大小（按明文上限切分；0 字节文件生成单个 0 明文分片容器）。
fn split_part_sizes(size: u64, limit: u64) -> Vec<u64> {
    let limit = limit.max(1);
    if size == 0 {
        return vec![0];
    }
    let mut out = Vec::new();
    let mut left = size;
    while left > 0 {
        let n = left.min(limit);
        out.push(n);
        left -= n;
    }
    out
}

pub struct Space {
    backend: Arc<dyn Backend>,
    root: RootKey,
    work_dir: String,
}

impl Space {
    pub fn new(backend: Arc<dyn Backend>, root: RootKey, work_dir: &str) -> Self {
        Self {
            backend,
            root,
            work_dir: normalize(work_dir),
        }
    }

    fn supports_move(&self) -> bool {
        self.backend
            .capabilities()
            .iter()
            .any(|c| c == fsc_plugin::capability::MOVE)
    }

    fn read_file_bytes(&self, path: &str) -> Result<Vec<u8>, String> {
        let entry = self.backend.stat(path)?;
        let size = entry.size;
        if size > MAX_INDEX_BYTES {
            return Err("目录索引异常过大".to_string());
        }
        let mut out = vec![0u8; size as usize];
        let mut off = 0u64;
        while off < size {
            let want = ((size - off).min(1024 * 1024)) as u32;
            let data = self
                .backend
                .read_range(path, off, want)
                .map_err(|e| e.to_string())?;
            if data.is_empty() {
                return Err(format!("读取 {path} 提前结束"));
            }
            let n = data.len().min((size - off) as usize);
            out[off as usize..off as usize + n].copy_from_slice(&data[..n]);
            off += n as u64;
        }
        Ok(out)
    }

    fn write_file(&self, path: &str, bytes: &[u8]) -> Result<(), String> {
        let mut upload = self.backend.create(path, bytes.len() as u64)?;
        upload
            .write_all(bytes)
            .map_err(|e| format!("写入失败：{e}"))?;
        upload.finish()
    }

    fn load_index(&self, real_dir: &str) -> Result<IndexFile, String> {
        let path = join_path(real_dir, INDEX_NAME);
        match self.read_file_bytes(&path) {
            Ok(bytes) => decode_index(&bytes, &self.root),
            Err(e) if is_missing(&e) => Ok(IndexFile {
                version: fsc_browse::INDEX_VERSION,
                entries: Vec::new(),
            }),
            Err(e) => Err(format!("读取目录索引失败：{e}")),
        }
    }

    fn invalidate_totals(&self) {
        // 不在此处维护 .fsctotals 图（Android 只需保证正确性）：删除它，
        // 桌面端下次加载会按全部 .fscindex 自动重建，避免大小表过期。
        let _ = self.backend.remove(&join_path(&self.work_dir, TOTALS_NAME));
    }

    fn save_index(&self, real_dir: &str, index: &IndexFile) -> Result<(), String> {
        let bytes = encode_index(index, &self.root)?;
        let path = join_path(real_dir, INDEX_NAME);
        if self.supports_move() {
            let tmp = join_path(real_dir, INDEX_TMP_NAME);
            if let Err(e) = self.write_file(&tmp, &bytes) {
                let _ = self.backend.remove(&tmp);
                return Err(e);
            }
            if let Err(e) = self.backend.rename(&tmp, &path) {
                let _ = self.backend.remove(&tmp);
                // 回退直写
                self.write_file(&path, &bytes)
                    .map_err(|e2| format!("保存索引失败：{e} / 直写失败：{e2}"))?;
            }
        } else {
            self.write_file(&path, &bytes)?;
        }
        self.invalidate_totals();
        Ok(())
    }

    /// 逻辑目录 key → 真实物理目录路径（支持 `phys_base` 移动别名）。
    pub fn resolve_dir_real(&self, key: &str) -> Result<String, String> {
        let key = normalize(key);
        if key == "/" {
            return Ok("/".to_string());
        }
        let (parent_key, token) = split_key(&key)?;
        if parent_key == "/" {
            return Ok(key);
        }
        let parent_real = self.resolve_dir_real(&parent_key)?;
        let index = self.load_index(&parent_real)?;
        if let Some(e) = index
            .entries
            .iter()
            .find(|e| e.kind == EntryKind::Dir && e.phys == token)
        {
            return Ok(join_path(e.physical_base(&parent_real), &e.phys));
        }
        if !index.entries.is_empty() {
            return Err(format!("目录索引里找不到目录：{token}"));
        }
        Ok(key)
    }

    fn find_entry(&self, key: &str) -> Result<(String, String, IndexFile, usize), String> {
        let key = normalize(key);
        let (parent_key, name) = split_key(&key)?;
        let parent_real = self.resolve_dir_real(&parent_key)?;
        let index = self.load_index(&parent_real)?;
        let pos = index
            .entries
            .iter()
            .position(|e| e.matches_key_name(&name))
            .ok_or_else(|| format!("目录索引里找不到条目：{name}"))?;
        Ok((parent_key, parent_real, index, pos))
    }

    /// 新建目录（懒创建空子索引：缺失索引按空处理）。
    pub fn create_dir(&self, parent_key: &str, name: &str) -> Result<IndexEntry, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("目录名不能为空".to_string());
        }
        if name.contains('/') || name.contains('\\') {
            return Err("目录名不能包含斜杠".to_string());
        }
        let _guard = OPS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let parent_key = normalize(parent_key);
        let parent_real = self.resolve_dir_real(&parent_key)?;
        let mut index = self.load_index(&parent_real)?;
        if name_taken(&index.entries, name) {
            return Err(format!("已存在同名条目：{name}"));
        }
        let phys = random_name();
        let dir_real = join_path(&parent_real, &phys);
        self.backend.mkdir(&dir_real)?;
        let entry = IndexEntry {
            name: name.to_string(),
            kind: EntryKind::Dir,
            phys,
            parts: Vec::new(),
            size: 0,
            mtime: now_secs(),
            mime: None,
            phys_base: None,
            dir_size: None,
        };
        index.entries.push(entry.clone());
        if let Err(e) = self.save_index(&parent_real, &index) {
            let _ = self.backend.remove(&dir_real);
            return Err(e);
        }
        Ok(entry)
    }

    pub fn rename(&self, key: &str, new_name: &str) -> Result<String, String> {
        let new_name = new_name.trim();
        if new_name.is_empty() {
            return Err("名称不能为空".to_string());
        }
        if new_name.contains('/') || new_name.contains('\\') {
            return Err("名称不能包含斜杠".to_string());
        }
        let _guard = OPS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (_pk, parent_real, mut index, pos) = self.find_entry(key)?;
        if index
            .entries
            .iter()
            .enumerate()
            .any(|(i, e)| i != pos && name_taken(std::slice::from_ref(e), new_name))
        {
            return Err(format!("已存在同名条目：{new_name}"));
        }
        index.entries[pos].name = new_name.to_string();
        self.save_index(&parent_real, &index)?;
        Ok(format!("已重命名为 {new_name}"))
    }

    /// 扫描整个工作目录统计物理分片/物理目录引用次数。
    fn collect_refs(&self) -> HashMap<String, usize> {
        fn walk(
            space: &Space,
            real: &str,
            refs: &mut HashMap<String, usize>,
            visited: &mut HashSet<String>,
            depth: usize,
        ) {
            if depth > 64 || !visited.insert(real.to_string()) {
                return;
            }
            if let Ok(index) = space.load_index(real) {
                for e in &index.entries {
                    let base = e.physical_base(real);
                    if e.is_dir() {
                        *refs.entry(join_path(base, &e.phys)).or_insert(0) += 1;
                    } else {
                        for p in &e.parts {
                            *refs.entry(join_path(base, p)).or_insert(0) += 1;
                        }
                    }
                }
            }
            if let Ok(items) = space.backend.list(real) {
                for it in items {
                    if it.kind == fsc_plugin::EntryKind::Dir && !it.name.starts_with('.') {
                        walk(space, &join_path(real, &it.name), refs, visited, depth + 1);
                    }
                }
            }
        }
        let mut refs = HashMap::new();
        let mut visited = HashSet::new();
        walk(self, &self.work_dir, &mut refs, &mut visited, 0);
        refs
    }

    fn dec(map: &mut HashMap<String, usize>, key: &str) -> usize {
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

    fn purge_dir(&self, real: &str, refs: &mut HashMap<String, usize>, depth: usize) -> Result<(), String> {
        if depth > 64 {
            return Err("目录层级过深".to_string());
        }
        if refs.get(real).copied().unwrap_or(0) > 0 {
            return Ok(());
        }
        let index = self.load_index(real)?;
        for e in &index.entries {
            if e.is_dir() {
                let child_real = join_path(e.physical_base(real), &e.phys);
                if Self::dec(refs, &child_real) == 0 {
                    let _ = self.purge_dir(&child_real, refs, depth + 1);
                }
            } else {
                let base = e.physical_base(real);
                for p in &e.parts {
                    let key = join_path(base, p);
                    if Self::dec(refs, &key) == 0 {
                        let _ = self.backend.remove(&key);
                    }
                }
            }
        }
        let _ = self.backend.remove(&join_path(real, INDEX_NAME));
        let _ = self.backend.remove(&join_path(real, INDEX_TMP_NAME));
        if let Ok(left) = self.backend.list(real) {
            if left.is_empty() {
                let _ = self.backend.remove(real);
            }
        }
        Ok(())
    }

    /// 删除多个逻辑条目（父目录相同的逐个保存；物理对象按引用计数延迟清理）。
    pub fn delete(&self, keys: &[String]) -> Result<String, String> {
        if keys.is_empty() {
            return Ok("未选择条目".to_string());
        }
        let _guard = OPS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut refs = self.collect_refs();
        let mut done = 0usize;
        let mut first_err: Option<String> = None;
        for key in keys {
            let result = (|| -> Result<(), String> {
                let (_pk, parent_real, mut index, pos) = self.find_entry(key)?;
                let entry = index.entries[pos].clone();
                let base = entry.physical_base(&parent_real).to_string();
                if entry.is_dir() {
                    let real = join_path(&base, &entry.phys);
                    if Self::dec(&mut refs, &real) == 0 {
                        self.purge_dir(&real, &mut refs, 0)?;
                    }
                } else {
                    for p in &entry.parts {
                        let pkey = join_path(&base, p);
                        if Self::dec(&mut refs, &pkey) == 0 {
                            if let Err(e) = self.backend.remove(&pkey) {
                                if !is_missing(&e) {
                                    return Err(format!("{}：{e}", entry.name));
                                }
                            }
                        }
                    }
                }
                index.entries.remove(pos);
                self.save_index(&parent_real, &index)?;
                Ok(())
            })();
            match result {
                Ok(()) => done += 1,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        match first_err {
            Some(e) => Err(format!("已删除 {done} 个，失败：{e}")),
            None => Ok(format!("已删除 {done} 个条目")),
        }
    }

    /// 加密上传本地明文文件：按物理分片上限拆分 → 每个分片独立加密容器上传 → 更新父目录索引。
    pub fn upload_encrypt(
        &self,
        parent_key: &str,
        local_path: &str,
        name: &str,
        mime: &str,
    ) -> Result<IndexEntry, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("文件名不能为空".to_string());
        }
        if name.contains('/') || name.contains('\\') {
            return Err("文件名不能包含斜杠".to_string());
        }
        let meta = std::fs::metadata(local_path).map_err(|e| format!("读取本地文件失败：{e}"))?;
        let size = meta.len();
        let _guard = OPS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let parent_key = normalize(parent_key);
        let parent_real = self.resolve_dir_real(&parent_key)?;
        let mut index = self.load_index(&parent_real)?;
        if name_taken(&index.entries, name) {
            return Err(format!("目标目录已存在同名条目：{name}"));
        }
        let part_limit = self
            .backend
            .max_part_mb()
            .map(|mb| mb as u64 * 1024 * 1024)
            .unwrap_or(300 * 1024 * 1024)
            .max(1024 * 1024);
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        let mut file = File::open(local_path).map_err(|e| format!("打开本地文件失败：{e}"))?;
        let mut parts: Vec<String> = Vec::new();
        let mut created_paths: Vec<String> = Vec::new();
        let write_result = (|| -> Result<(), String> {
            for part_len in split_part_sizes(size, part_limit) {
                let part_name = random_name();
                let part_path = join_path(&parent_real, &part_name);
                let total = sealed_len(part_len, opts.chunk_size);
                let mut upload = self.backend.create(&part_path, total)?;
                created_paths.push(part_path.clone());
                let mut limited = (&mut file).take(part_len);
                encrypt_stream(&mut limited, part_len, &self.root, &opts, &mut upload)
                    .map_err(|e| format!("加密失败：{e}"))?;
                upload.finish()?;
                parts.push(part_name);
            }
            Ok(())
        })();
        if let Err(e) = write_result {
            for p in &created_paths {
                let _ = self.backend.remove(p);
            }
            return Err(e);
        }
        let entry = IndexEntry {
            name: name.to_string(),
            kind: EntryKind::File,
            phys: String::new(),
            parts,
            size,
            mtime: now_secs(),
            mime: if mime.trim().is_empty() {
                guess_mime(name)
            } else {
                Some(mime.trim().to_string())
            },
            phys_base: None,
            dir_size: None,
        };
        index.entries.push(entry.clone());
        if let Err(e) = self.save_index(&parent_real, &index) {
            for p in &created_paths {
                let _ = self.backend.remove(p);
            }
            return Err(e);
        }
        Ok(entry)
    }
}
