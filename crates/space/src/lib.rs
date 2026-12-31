//! 与平台无关的网盘空间写操作（桌面/安卓共用候选）：
//! 远端 `.fscindex` 读写（MOVE 原子替换/直写回退）、新建目录、重命名、删除（物理引用计数）、
//! 加密分片上传、失效 `.fsctotals`（由 PC 端按索引自动重建）。
//! 仅依赖 `fsc_plugin::Backend`，不使用插件进程/命名管道。

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use fsc_core::{
    encrypt_stream, guess_mime, random_name, sealed_len, EncryptOptions, EntryKind, RootKey,
    DEFAULT_CHUNK_SIZE,
};
use fsc_index::{
    dec_ref, decode_index, dir_total, encode_index, is_missing_error, join_path, name_taken,
    normalize_path, purge_dir, split_key, validate_name, IndexEntry, IndexFile, IndexSource,
    PhysicalStore, INDEX_BAK_NAME, INDEX_NAME, INDEX_TMP_NAME, INDEX_VERSION, MAX_INDEX_BYTES,
    TOTALS_NAME,
};
use fsc_plugin::Backend;

mod maintain;
mod search;
#[cfg(test)]
mod tests;
pub use maintain::{BrokenItem, IndexCandidate, MaintainReport};
pub use search::SearchHit;

/// 写操作全局串行（单进程内一次只做一个索引修改/上传/删除）。
static OPS_LOCK: Mutex<()> = Mutex::new(());

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 一组物理分片大小（按明文上限切分；0 字节文件生成单个 0 明文分片容器；limit=0 表示不拆分）。
fn split_part_sizes(size: u64, limit: u64) -> Vec<u64> {
    if size == 0 {
        return vec![0];
    }
    if limit == 0 {
        return vec![size];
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

/// 同名冲突处理策略（上传时目标目录已有同名条目）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// 直接报错（默认）
    Error,
    /// 自动追加「（2）」「（3）」… 重命名
    Rename,
    /// 先删除旧条目再上传（旧物理内容按引用计数清理）
    Overwrite,
    /// 跳过同名条目，不上传
    Skip,
}

/// 上传结果：成功上传，或因冲突策略跳过。
#[derive(Clone, Debug)]
pub enum UploadOutcome {
    Uploaded(IndexEntry),
    Skipped,
}

/// 统计已读明文字节并转发进度/取消的读取包装（按 `encrypt_stream` 的读取粒度回调，频率适中）。
struct CountingReader<'a, R: Read> {
    inner: R,
    /// 本分片之前已处理的明文字节数
    base: u64,
    total: u64,
    progress: &'a dyn Fn(u64, u64),
    cancelled: &'a dyn Fn() -> bool,
}

impl<R: Read> Read for CountingReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if (self.cancelled)() {
            return Err(std::io::Error::other("已取消"));
        }
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.base += n as u64;
            (self.progress)(self.base.min(self.total), self.total);
        }
        Ok(n)
    }
}

/// 为同名条目生成不冲突的新名称：`a.txt` → `a（2）.txt`。
fn unique_name(entries: &[IndexEntry], name: &str) -> String {
    if !name_taken(entries, name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let mut i = 2u64;
    loop {
        let candidate = format!("{stem}（{i}）{ext}");
        if !name_taken(entries, &candidate) {
            return candidate;
        }
        i += 1;
    }
}

/// 物理引用计数缓存：同一空间连续删除时复用上一次的结果，避免每次删除都全树重扫索引。
/// 删除成功后写入更新后的计数；有失败时清空，下次删除重新扫描。
#[derive(Default)]
pub struct RefCache {
    refs: Mutex<Option<HashMap<String, usize>>>,
}

impl RefCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn get(&self) -> Option<HashMap<String, usize>> {
        self.refs.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set(&self, refs: HashMap<String, usize>) {
        *self.refs.lock().unwrap_or_else(|e| e.into_inner()) = Some(refs);
    }

    fn clear(&self) {
        *self.refs.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// 把 `Space` 的索引读取适配成共享索引层的数据源（解析路径 / 统计引用计数共用）。
struct BackendIndexSource<'a>(&'a Space);

impl IndexSource for BackendIndexSource<'_> {
    fn load_index(&mut self, real_dir: &str) -> Result<IndexFile, String> {
        self.0.load_index(real_dir)
    }
}

/// 删除路径用：在索引读取之上提供物理删除与列目录。
struct BackendStore<'a>(&'a Space);

impl IndexSource for BackendStore<'_> {
    fn load_index(&mut self, real_dir: &str) -> Result<IndexFile, String> {
        self.0.load_index(real_dir)
    }
}

impl PhysicalStore for BackendStore<'_> {
    fn remove(&mut self, path: &str) -> Result<(), String> {
        self.0.backend.remove(path)
    }

    fn list_names(&mut self, dir: &str) -> Result<Vec<String>, String> {
        Ok(self.0.backend.list(dir)?.into_iter().map(|e| e.name).collect())
    }
}

pub struct Space {
    backend: Arc<dyn Backend>,
    root: RootKey,
    work_dir: String,
    ref_cache: Option<Arc<RefCache>>,
    /// 加密分块大小（字节），默认 `DEFAULT_CHUNK_SIZE`。
    chunk_size: u32,
    /// 物理分片大小上限（字节，0 表示不拆分），默认 300 MiB；渠道声明更小上限时取较小值。
    part_size: u64,
}

impl Space {
    pub fn new(backend: Arc<dyn Backend>, root: RootKey, work_dir: &str) -> Result<Self, String> {
        Ok(Self {
            backend,
            root,
            work_dir: normalize_path(work_dir)?,
            ref_cache: None,
            chunk_size: DEFAULT_CHUNK_SIZE,
            part_size: 300 * 1024 * 1024,
        })
    }

    /// 挂上跨调用复用的引用计数缓存（同一网盘会话内共享同一个 `RefCache`）。
    pub fn with_ref_cache(mut self, cache: Arc<RefCache>) -> Self {
        self.ref_cache = Some(cache);
        self
    }

    /// 指定加密分块大小（字节）；越界值由加密层校验，调用方应先按设置范围钳制。
    pub fn with_chunk_size(mut self, chunk_size: u32) -> Self {
        self.chunk_size = chunk_size;
        self
    }

    /// 指定物理分片大小上限（字节，0 表示不拆分，渠道上限仍会生效）。
    pub fn with_part_size(mut self, part_size: u64) -> Self {
        self.part_size = part_size;
        self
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
            Ok(bytes) => match decode_index(&bytes, &self.root) {
                Ok(index) => Ok(index),
                Err(e) => {
                    // 主索引损坏时回退到上一次保存留下的备份索引（INDEX_BAK_NAME）。
                    let bak = join_path(real_dir, INDEX_BAK_NAME);
                    match self
                        .read_file_bytes(&bak)
                        .and_then(|b| decode_index(&b, &self.root))
                    {
                        Ok(index) => Ok(index),
                        Err(_) => Err(format!("读取目录索引失败：{e}")),
                    }
                }
            },
            Err(e) if is_missing_error(&e) => Ok(IndexFile {
                version: INDEX_VERSION,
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

    /// 读回正式索引并与刚写入的内容逐字段比对（个别服务端同名冲突会静默改名或保留旧内容）。
    fn verify_index(&self, path: &str, want: &IndexFile) -> Result<(), String> {
        let bytes = self.read_file_bytes(path)?;
        let got = decode_index(&bytes, &self.root)?;
        let mut want = want.clone();
        want.version = INDEX_VERSION;
        if got.version == want.version && got.entries == want.entries {
            Ok(())
        } else {
            Err("回读内容与写入不一致".to_string())
        }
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
                // MOVE 失败回退直写
                self.write_file(&path, &bytes)
                    .map_err(|e2| format!("保存索引失败：{e} / 直写失败：{e2}"))?;
            } else if self.verify_index(&path, index).is_err() {
                // 改名成功但回读不一致：退回直写正式索引后再统一校验。
                self.write_file(&path, &bytes)
                    .map_err(|e| format!("保存索引失败：{e}"))?;
            }
        } else {
            self.write_file(&path, &bytes)?;
        }
        if let Err(e) = self.verify_index(&path, index) {
            return Err(format!("目录索引保存后校验失败：{e}"));
        }
        // 校验通过后写一份备份索引（最近一次确认可用的版本），主索引损坏时读取自动回退。
        let _ = self.write_file(&join_path(real_dir, INDEX_BAK_NAME), &bytes);
        self.invalidate_totals();
        Ok(())
    }

    /// 逻辑目录 key → 真实物理目录路径（支持 `phys_base` 移动别名）。
    pub fn resolve_dir_real(&self, key: &str) -> Result<String, String> {
        let mut source = BackendIndexSource(self);
        fsc_index::resolve_dir_real(key, &mut source)
    }

    /// 自动维护目录大小链：重算 `dir_key` 自身索引总大小，写回父索引中该目录条目的 `dir_size`，
    /// 再继续向祖父目录传播；某级大小未变化时提前停止。调用方需持有 `OPS_LOCK`。
    fn refresh_dir_size_chain(&self, dir_key: &str) -> Result<(), String> {
        let mut key = normalize_path(dir_key)?;
        for _ in 0..64 {
            let Ok((parent_key, token)) = split_key(&key) else {
                break;
            };
            if parent_key == "/" {
                break;
            }
            let real = self.resolve_dir_real(&key)?;
            let index = self.load_index(&real)?;
            let total = dir_total(&index.entries);
            let parent_real = self.resolve_dir_real(&parent_key)?;
            let mut parent_index = self.load_index(&parent_real)?;
            let Some(e) = parent_index
                .entries
                .iter_mut()
                .find(|e| e.is_dir() && e.phys == token)
            else {
                break;
            };
            if e.dir_size == Some(total) {
                break;
            }
            e.dir_size = Some(total);
            self.save_index(&parent_real, &parent_index)?;
            key = parent_key;
        }
        Ok(())
    }

    fn find_entry(&self, key: &str) -> Result<(String, String, IndexFile, usize), String> {
        let key = normalize_path(key)?;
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
        validate_name(name, "目录名")?;
        let _guard = OPS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let parent_key = normalize_path(parent_key)?;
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
            dir_size: Some(0),
        };
        index.entries.push(entry.clone());
        if let Err(e) = self.save_index(&parent_real, &index) {
            let _ = self.backend.remove(&dir_real);
            return Err(e);
        }
        let _ = self.refresh_dir_size_chain(&parent_key);
        Ok(entry)
    }

    pub fn rename(&self, key: &str, new_name: &str) -> Result<String, String> {
        let new_name = new_name.trim();
        validate_name(new_name, "名称")?;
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
        let mut source = BackendIndexSource(self);
        fsc_index::collect_refs(&mut source, &self.work_dir)
    }

    /// 删除多个逻辑条目（物理对象按引用计数延迟清理）。
    pub fn delete(&self, keys: &[String]) -> Result<String, String> {
        self.delete_with_progress(keys, &|_, _| {}, &|| false)
    }

    /// 带进度/取消的删除：`progress(已处理条目数, 总条目数)`；取消后停止处理剩余条目，
    /// 已处理部分仍会保存索引（保持一致），并返回「已取消」。
    pub fn delete_with_progress(
        &self,
        keys: &[String],
        progress: &dyn Fn(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<String, String> {
        if keys.is_empty() {
            return Ok("未选择条目".to_string());
        }
        let _guard = OPS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        self.delete_keys_locked(keys, progress, cancelled)
    }

    /// 删除多个逻辑条目的内部实现（调用方需已持有 `OPS_LOCK`，供上传覆盖冲突复用）。
    /// 按父目录分组：同一目录内删除多个条目只读写一次索引（保存一次）。
    fn delete_keys_locked(
        &self,
        keys: &[String],
        progress: &dyn Fn(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<String, String> {
        let total = keys.len() as u64;
        progress(0, total);
        let mut refs = match self.ref_cache.as_ref().and_then(|c| c.get()) {
            Some(refs) => refs,
            None => self.collect_refs(),
        };
        let mut first_err: Option<String> = None;
        let mut was_cancelled = false;
        let mut groups: Vec<(String, String, Vec<String>)> = Vec::new();
        for key in keys {
            let parsed = (|| -> Result<(String, String, String), String> {
                let key = normalize_path(key)?;
                let (parent_key, name) = split_key(&key)?;
                Ok((self.resolve_dir_real(&parent_key)?, parent_key, name))
            })();
            match parsed {
                Ok((parent_real, parent_key, name)) => {
                    match groups.iter_mut().find(|(d, _, _)| *d == parent_real) {
                        Some((_, _, names)) => names.push(name),
                        None => groups.push((parent_real, parent_key, vec![name])),
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        let mut done = 0usize;
        'groups: for (parent_real, parent_key, names) in groups {
            if cancelled() {
                was_cancelled = true;
                break;
            }
            let mut index = match self.load_index(&parent_real) {
                Ok(i) => i,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                    continue;
                }
            };
            let mut dirty = false;
            for name in names {
                if cancelled() {
                    was_cancelled = true;
                    break;
                }
                let Some(pos) = index
                    .entries
                    .iter()
                    .position(|e| e.matches_key_name(&name))
                else {
                    if first_err.is_none() {
                        first_err = Some(format!("目录索引里找不到条目：{name}"));
                    }
                    continue;
                };
                let entry = index.entries[pos].clone();
                let base = entry.physical_base(&parent_real).to_string();
                if entry.is_dir() {
                    let real = join_path(&base, &entry.phys);
                    if dec_ref(&mut refs, &real) == 0 {
                        let mut store = BackendStore(self);
                        if let Err(e) = purge_dir(&mut store, &real, &mut refs, 0) {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                    }
                } else {
                    let mut failed_part = None;
                    for p in &entry.parts {
                        let pkey = join_path(&base, p);
                        if dec_ref(&mut refs, &pkey) == 0 {
                            if let Err(e) = self.backend.remove(&pkey) {
                                if !is_missing_error(&e) && failed_part.is_none() {
                                    failed_part = Some(format!("{}：{e}", entry.name));
                                }
                            }
                        }
                    }
                    // 某个分片删不掉时仍移除条目：否则索引会继续引用已经删掉的分片。
                    // 残留的物理分片不再被任何索引引用，可稍后用清理功能回收。
                    if let Some(e) = failed_part {
                        if first_err.is_none() {
                            first_err = Some(format!("{e}（分片未删除）"));
                        }
                    }
                }
                index.entries.remove(pos);
                dirty = true;
                done += 1;
                progress(done as u64, total);
            }
            if dirty {
                match self.save_index(&parent_real, &index) {
                    Ok(()) => {
                        // 删除后自动向上维护目录大小链（仅已成功保存的目录）。
                        let _ = self.refresh_dir_size_chain(&parent_key);
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            if was_cancelled {
                break 'groups;
            }
        }
        // 引用计数缓存：全部成功时保存更新后的计数供下次删除复用，有失败则清空等下次重算。
        if let Some(cache) = &self.ref_cache {
            if first_err.is_none() && !was_cancelled {
                cache.set(refs);
            } else {
                cache.clear();
            }
        }
        if was_cancelled {
            return Err("已取消".to_string());
        }
        match first_err {
            Some(e) => Err(format!("已删除 {done} 个，失败：{e}")),
            None => Ok(format!("已删除 {done} 个条目")),
        }
    }

    /// 加密上传本地明文文件（兼容入口：不报进度、不可取消、同名直接报错）。
    pub fn upload_encrypt(
        &self,
        parent_key: &str,
        local_path: &str,
        name: &str,
        mime: &str,
    ) -> Result<IndexEntry, String> {
        let meta = std::fs::metadata(local_path).map_err(|e| format!("读取本地文件失败：{e}"))?;
        let mut file = File::open(local_path).map_err(|e| format!("打开本地文件失败：{e}"))?;
        match self.upload_encrypt_stream(
            parent_key,
            name,
            meta.len(),
            mime,
            &mut file,
            ConflictPolicy::Error,
            &|_, _| {},
            &|| false,
        )? {
            UploadOutcome::Uploaded(entry) => Ok(entry),
            UploadOutcome::Skipped => Err(format!("目标目录已存在同名条目：{}", name.trim())),
        }
    }

    /// 从任意可读流加密上传（明文大小需预先已知）：
    /// 按物理分片上限拆分 → 每个分片独立加密容器上传 → 更新父目录索引。
    /// - `progress(已处理明文, 总明文)`：供平台展示进度；
    /// - `cancelled()` 返回 true 时中止并清理本次已上传的分片（不做断点续传，下次从头开始）；
    /// - `policy`：同名冲突处理策略。
    pub fn upload_encrypt_stream(
        &self,
        parent_key: &str,
        name: &str,
        size: u64,
        mime: &str,
        reader: &mut dyn Read,
        policy: ConflictPolicy,
        progress: &dyn Fn(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<UploadOutcome, String> {
        let name = name.trim().to_string();
        validate_name(&name, "文件名")?;
        let parent_key = normalize_path(parent_key)?;
        let parent_real = self.resolve_dir_real(&parent_key)?;
        let mut target_name = name.clone();

        // ① 预检查同名冲突（短锁）：Overwrite 先删旧条目；分片上传阶段不持锁，允许多文件并行上传。
        {
            let _guard = OPS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let index = self.load_index(&parent_real)?;
            if let Some(pos) = index
                .entries
                .iter()
                .position(|e| e.name.trim().eq_ignore_ascii_case(&name))
            {
                match policy {
                    ConflictPolicy::Error => {
                        return Err(format!("目标目录已存在同名条目：{name}"));
                    }
                    ConflictPolicy::Skip => return Ok(UploadOutcome::Skipped),
                    ConflictPolicy::Rename => {
                        target_name = unique_name(&index.entries, &name);
                    }
                    ConflictPolicy::Overwrite => {
                        let old_key = index.entries[pos].remote_key(&parent_key);
                        self.delete_keys_locked(&[old_key], &|_, _| {}, &|| false)?;
                    }
                }
            }
        }

        progress(0, size);
        // 渠道声明物理分片上限时取较小值；设置 0=不拆分时按渠道上限拆（无上限则不拆分）。
        let part_limit = match (self.part_size, self.backend.max_part_mb()) {
            (0, Some(mb)) => mb as u64 * 1024 * 1024,
            (0, None) => 0,
            (size, Some(mb)) => size.min(mb as u64 * 1024 * 1024).max(1024 * 1024),
            (size, None) => size.max(1024 * 1024),
        };
        let opts = EncryptOptions {
            chunk_size: self.chunk_size,
        };
        let mut parts: Vec<String> = Vec::new();
        let mut created_paths: Vec<String> = Vec::new();
        let mut offset: u64 = 0;
        let write_result = (|| -> Result<(), String> {
            for part_len in split_part_sizes(size, part_limit) {
                if cancelled() {
                    return Err("已取消".to_string());
                }
                let part_name = random_name();
                let part_path = join_path(&parent_real, &part_name);
                let total = sealed_len(part_len, opts.chunk_size);
                let mut upload = self.backend.create(&part_path, total)?;
                created_paths.push(part_path.clone());
                {
                    let limited = (&mut *reader).take(part_len);
                    let mut counting = CountingReader {
                        inner: limited,
                        base: offset,
                        total: size,
                        progress,
                        cancelled,
                    };
                    encrypt_stream(&mut counting, part_len, &self.root, &opts, &mut upload)
                        .map_err(|e| {
                            if cancelled() {
                                "已取消".to_string()
                            } else {
                                format!("加密失败：{e}")
                            }
                        })?;
                }
                upload.finish()?;
                parts.push(part_name);
                offset += part_len;
                progress(offset.min(size), size);
            }
            Ok(())
        })();
        if let Err(e) = write_result {
            for p in &created_paths {
                let _ = self.backend.remove(p);
            }
            return Err(if cancelled() {
                "已取消".to_string()
            } else {
                e
            });
        }
        let mut entry = IndexEntry {
            name: target_name.clone(),
            kind: EntryKind::File,
            phys: String::new(),
            parts,
            size,
            mtime: now_secs(),
            mime: if mime.trim().is_empty() {
                guess_mime(&name)
            } else {
                Some(mime.trim().to_string())
            },
            phys_base: None,
            dir_size: None,
        };

        // ② 收尾（短锁）：重新读取最新索引；并行上传可能撞名，按策略再处理一次后追加并保存。
        let _guard = OPS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut index = self.load_index(&parent_real)?;
        let mut final_name = target_name;
        if let Some(pos) = index
            .entries
            .iter()
            .position(|e| e.name.trim().eq_ignore_ascii_case(&final_name))
        {
            match policy {
                ConflictPolicy::Error => {
                    for p in &created_paths {
                        let _ = self.backend.remove(p);
                    }
                    return Err(format!("目标目录已存在同名条目：{final_name}"));
                }
                ConflictPolicy::Skip => {
                    for p in &created_paths {
                        let _ = self.backend.remove(p);
                    }
                    return Ok(UploadOutcome::Skipped);
                }
                ConflictPolicy::Rename => final_name = unique_name(&index.entries, &final_name),
                ConflictPolicy::Overwrite => {
                    let old_key = index.entries[pos].remote_key(&parent_key);
                    self.delete_keys_locked(&[old_key], &|_, _| {}, &|| false)?;
                    index = self.load_index(&parent_real)?;
                }
            }
        }
        entry.name = final_name;
        index.entries.push(entry.clone());
        if let Err(e) = self.save_index(&parent_real, &index) {
            for p in &created_paths {
                let _ = self.backend.remove(p);
            }
            return Err(e);
        }
        // 上传成功后自动向上维护父目录大小链。
        let _ = self.refresh_dir_size_chain(&parent_key);
        Ok(UploadOutcome::Uploaded(entry))
    }
}
