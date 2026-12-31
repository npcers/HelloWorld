//! 跨网盘/本机↔网盘的条目搬运，以及同账号内的索引级移动。
//!
//! - 同账号剪切（移动）：只改两份目录索引（条目带 `phys_base` 指回原物理目录），不读不写密文，零流量。
//! - 复制 / 跨账号搬运 / 本机→网盘：密文分片经中转目录下载再上传（程序根密钥全局唯一，密文可直接搬运，
//!   不经过明文也不重新加密）；每个顶层条目原子提交：整份成功才写目标索引，失败则清理目标本轮产物、
//!   来源保持原样；跨账号剪切在全部成功落盘后再删来源条目。

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fsc_core::{guess_mime, random_name, EntryKind, ReadAt, RootKey};
use fsc_plugin::{Plugin, RemoteWriter};

use crate::index::{self, IndexEntry, IndexFile, RemoteCache};
use crate::ops;
use crate::remote;
use crate::transfer::{Checkpoint, Progress};

const CANCELLED: &str = "已取消";
const MAX_DEPTH: usize = 64;
const COPY_BUF: usize = 256 * 1024;

/// 剪贴板条目（后端收到的最小信息）。
#[derive(Clone, Debug)]
pub struct RelayItem {
    pub key: String,
    pub name: String,
    #[allow(dead_code)]
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyMode {
    Copy,
    Cut,
}

/// 搬运来源：本机空间或某个已连接的网盘空间。
#[derive(Clone)]
pub enum RelaySource {
    Local,
    Remote {
        /// 来源网盘空间 url（账号唯一键）：任务持久化与重启续传按它找回连接。
        url: String,
        plugin: Arc<Plugin>,
        indices: Arc<Mutex<RemoteCache>>,
    },
}

/// 搬运目标：本机目录或当前活跃网盘空间的某个目录（逻辑 key）。
#[derive(Clone)]
pub enum RelayDest {
    Local { dir: PathBuf },
    Remote {
        /// 目标网盘空间 url：任务持久化与重启续传按它找回连接。
        url: String,
        plugin: Arc<Plugin>,
        dir_key: String,
        indices: Arc<Mutex<RemoteCache>>,
    },
}

impl RelayDest {
    /// 目标根目录的真实物理路径（本机目录或网盘真实目录）。
    fn resolve_root(&self, root: &RootKey) -> Result<String, String> {
        match self {
            RelayDest::Local { dir } => {
                fs::create_dir_all(dir).map_err(|e| format!("无法创建目标目录：{e}"))?;
                Ok(dir.to_string_lossy().into_owned())
            }
            RelayDest::Remote {
                plugin, dir_key, indices, ..
            } => {
                remote::resolve_dir_real(plugin, indices, root, dir_key)
            }
        }
    }

    fn load_index(&self, real: &str, root: &RootKey) -> Result<IndexFile, String> {
        match self {
            RelayDest::Local { .. } => index::load_local(Path::new(real), root),
            RelayDest::Remote { plugin, .. } => index::load_remote(plugin, real, root),
        }
    }

    fn join_child(&self, parent_real: &str, name: &str) -> String {
        match self {
            RelayDest::Local { .. } => Path::new(parent_real)
                .join(name)
                .to_string_lossy()
                .into_owned(),
            RelayDest::Remote { .. } => remote::join(parent_real, name),
        }
    }

    fn create_dir(&self, real: &str) -> Result<(), String> {
        match self {
            RelayDest::Local { .. } => fs::create_dir(Path::new(real)).map_err(|e| e.to_string()),
            RelayDest::Remote { plugin, .. } => plugin.mkdir(real),
        }
    }

    fn save_index(&self, real: &str, root: &RootKey, idx: &IndexFile) -> Result<(), String> {
        match self {
            RelayDest::Local { .. } => index::save_local(Path::new(real), root, idx),
            RelayDest::Remote { plugin, indices, .. } => {
                index::save_remote(plugin, real, root, idx)?;
                indices
                    .lock()
                    .unwrap()
                    .indices
                    .insert(real.to_string(), Arc::new(idx.clone()));
                Ok(())
            }
        }
    }

    /// 把一个已下载到中转文件的分片落到目标：网盘上传；本机直接移动（跨盘时复制再删）。
    fn commit_part(
        &self,
        dest_key: &str,
        temp: &Path,
        size: u64,
        progress: &Arc<Progress>,
    ) -> Result<(), String> {
        match self {
            RelayDest::Local { .. } => {
                let dest = Path::new(dest_key);
                if fs::rename(temp, dest).is_err() {
                    fs::copy(temp, dest).map_err(|e| format!("写入目标文件失败：{e}"))?;
                    let _ = fs::remove_file(temp);
                }
                progress.add(size);
                Ok(())
            }
            RelayDest::Remote { plugin, .. } => upload_part(plugin, dest_key, temp, size, progress),
        }
    }

    fn cleanup_created(&self, created: &[Created]) {
        for obj in created.iter().rev() {
            match (self, obj) {
                (RelayDest::Local { .. }, Created::File(path)) => {
                    let _ = fs::remove_file(path);
                }
                (RelayDest::Local { .. }, Created::Dir(path)) => {
                    let _ = fs::remove_dir_all(path);
                }
                (RelayDest::Remote { plugin, .. }, Created::File(path)) => {
                    let _ = plugin.remove(path);
                }
                (RelayDest::Remote { plugin, .. }, Created::Dir(path)) => {
                    let _ = plugin.remove(&remote::join(path, index::INDEX_NAME));
                    let _ = plugin.remove(path);
                }
            }
        }
    }
}

/// 一次复制/剪切任务的全部参数。
pub struct RelaySpec {
    pub source: RelaySource,
    pub dest: RelayDest,
    pub items: Vec<RelayItem>,
    pub mode: CopyMode,
    pub relay_dir: PathBuf,
    pub root: RootKey,
}

// ───────── 同账号剪切：纯索引移动，零流量 ─────────

/// 生成目标目录里不冲突的名字：重名自动在扩展名前加「（n）」，目录缀在末尾。
fn unique_dest_name(used: &mut HashSet<String>, name: &str, is_dir: bool) -> String {
    let key = |n: &str| n.trim().to_lowercase();
    if used.insert(key(name)) {
        return name.to_string();
    }
    let (stem, ext) = if is_dir {
        (name, "")
    } else {
        match name.rfind('.') {
            Some(pos) if pos > 0 => (&name[..pos], &name[pos..]),
            _ => (name, ""),
        }
    };
    for n in 2..10_000u32 {
        let candidate = format!("{stem}（{n}）{ext}");
        if used.insert(key(&candidate)) {
            return candidate;
        }
    }
    name.to_string()
}

/// 同账号内把条目剪切到另一个目录：只改源目录与目标目录的 `.fscindex`，不搬运任何密文。
pub fn move_remote_items(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    items: &[RelayItem],
    dest_key: &str,
) -> Result<String, String> {
    let dest_key = remote::normalize_remote(dest_key)?;
    let _guard = index::lock_mutations();
    let dest_real = remote::resolve_dir_real(plugin, indices, root, &dest_key)?;
    let mut dest_index = index::load_remote(plugin, &dest_real, root)?;
    let mut used: HashSet<String> = dest_index
        .entries
        .iter()
        .map(|e| e.name.trim().to_lowercase())
        .collect();
    let mut moved = 0usize;
    let mut first_error: Option<String> = None;
    for item in items {
        let outcome = (|| -> Result<(), String> {
            let (src_key, src_real, mut src_index, pos) =
                remote::find_entry(plugin, indices, root, &item.key)?;
            let mut entry = src_index.entries[pos].clone();
            if src_real == dest_real {
                return Err("目标就是当前所在目录".to_string());
            }
            let src_logical = entry.remote_key(&src_key);
            if entry.is_dir()
                && (dest_key == src_logical
                    || dest_key.starts_with(&format!("{src_logical}/")))
            {
                return Err("不能把文件夹移动到它自己里面".to_string());
            }
            let new_name = unique_dest_name(&mut used, &entry.name, entry.is_dir());
            entry.name = new_name;
            // 物理文件不搬动：记下它真实所在的物理目录，让目标索引能找回去。
            let base = entry.physical_base(&src_real).to_string();
            entry.phys_base = if base == dest_real {
                None
            } else {
                Some(base)
            };
            src_index.entries.remove(pos);

            let mut next_dest = dest_index.clone();
            next_dest.entries.push(entry);
            // 先落盘目标索引（加条目），再落盘源索引（删条目）；后者失败则回滚目标。
            index::save_remote(plugin, &dest_real, root, &next_dest)?;
            if let Err(e) = index::save_remote(plugin, &src_real, root, &src_index) {
                let _ = index::save_remote(plugin, &dest_real, root, &dest_index);
                return Err(format!("更新来源目录索引失败：{e}"));
            }
            dest_index = next_dest;
            remote::put_cache(indices, &dest_real, &dest_index);
            remote::put_cache(indices, &src_real, &src_index);
            Ok(())
        })();
        match outcome {
            Ok(()) => moved += 1,
            Err(e) => {
                eprintln!("[移动] {}：{e}", item.name);
                if first_error.is_none() {
                    first_error = Some(format!("{}：{e}", item.name));
                }
            }
        }
    }
    match first_error {
        Some(e) if moved == 0 => Err(e),
        Some(e) => Err(format!("已移动 {moved} 项，失败：{e}")),
        None => Ok(format!("已移动 {moved} 项")),
    }
}

/// 同账号内把条目复制到另一个目录：只向目标索引追加条目，物理内容按 `phys_base` 指回源物理位置，
/// 不搬运任何密文字节（零流量）；物理分片/目录可被多个条目共享，删除时由引用计数决定是否清理。
pub fn copy_remote_items(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    items: &[RelayItem],
    dest_key: &str,
) -> Result<String, String> {
    let dest_key = remote::normalize_remote(dest_key)?;
    let _guard = index::lock_mutations();
    let dest_real = remote::resolve_dir_real(plugin, indices, root, &dest_key)?;
    let mut dest_index = index::load_remote(plugin, &dest_real, root)?;
    let mut used: HashSet<String> = dest_index
        .entries
        .iter()
        .map(|e| e.name.trim().to_lowercase())
        .collect();
    let mut copied = 0usize;
    let mut first_error: Option<String> = None;
    for item in items {
        let outcome = (|| -> Result<(), String> {
            let (src_key, src_real, src_index, pos) =
                remote::find_entry(plugin, indices, root, &item.key)?;
            let entry = src_index.entries[pos].clone();
            let src_logical = entry.remote_key(&src_key);
            if entry.is_dir()
                && (dest_key == src_logical || dest_key.starts_with(&format!("{src_logical}/")))
            {
                return Err("不能把文件夹复制到它自己里面".to_string());
            }
            let new_name = unique_dest_name(&mut used, &entry.name, entry.is_dir());
            let mut copy = entry.clone();
            copy.name = new_name;
            let base = entry.physical_base(&src_real).to_string();
            copy.phys_base = if base == dest_real { None } else { Some(base) };
            let mut next_dest = dest_index.clone();
            next_dest.entries.push(copy);
            index::save_remote(plugin, &dest_real, root, &next_dest)?;
            dest_index = next_dest;
            remote::put_cache(indices, &dest_real, &dest_index);
            copied += 1;
            Ok(())
        })();
        if let Err(e) = outcome {
            eprintln!("[复制] {}：{e}", item.name);
            if first_error.is_none() {
                first_error = Some(format!("{}：{e}", item.name));
            }
        }
    }
    match first_error {
        Some(e) if copied == 0 => Err(e),
        Some(e) => Err(format!("已复制 {copied} 项，失败：{e}")),
        None => Ok(format!("已复制 {copied} 项（索引级，未搬运密文）")),
    }
}

// ───────── 中转搬运（复制 / 跨账号剪切 / 本机→网盘） ─────────

#[derive(Clone)]
enum PartSrc {
    /// 本机密文分片路径 + 密文大小
    Local(PathBuf, u64),
    /// 网盘上密文分片的物理路径 + 密文大小（用来源插件读取）
    Remote(String, u64),
}

impl PartSrc {
    fn len(&self) -> u64 {
        match self {
            PartSrc::Local(_, n) | PartSrc::Remote(_, n) => *n,
        }
    }
}

struct PlanFile {
    /// 相对目标根目录的父目录（空串 = 目标根目录）
    parent_rel: String,
    name: String,
    size: u64,
    mtime: i64,
    mime: Option<String>,
    parts: Vec<PartSrc>,
}

struct PlanDir {
    parent_rel: String,
    name: String,
    mtime: i64,
}

fn rel_join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn plan_local_entry(
    key: &str,
    final_name: &str,
    parent_rel: &str,
    root: &RootKey,
    dirs: &mut Vec<PlanDir>,
    files: &mut Vec<PlanFile>,
) -> Result<(), String> {
    let (parent, idx, pos) = index::find_local(Path::new(key), root)?;
    let e = idx.entries[pos].clone();
    let child_rel = rel_join(parent_rel, final_name);
    if e.is_dir() {
        dirs.push(PlanDir {
            parent_rel: parent_rel.to_string(),
            name: final_name.to_string(),
            mtime: e.mtime,
        });
        plan_local_dir(&parent.join(&e.phys), &child_rel, dirs, files, root, 1)
    } else {
        let mut parts = Vec::with_capacity(e.parts.len());
        for p in &e.parts {
            let path = parent.join(p);
            let len = fs::metadata(&path)
                .map_err(|err| format!("{}：{err}", e.name))?
                .len();
            parts.push(PartSrc::Local(path, len));
        }
        files.push(PlanFile {
            parent_rel: parent_rel.to_string(),
            name: final_name.to_string(),
            size: e.size,
            mtime: e.mtime,
            mime: e.mime.clone(),
            parts,
        });
        Ok(())
    }
}

fn plan_local_dir(
    dir: &Path,
    parent_rel: &str,
    dirs: &mut Vec<PlanDir>,
    files: &mut Vec<PlanFile>,
    root: &RootKey,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("目录层级过深".to_string());
    }
    let idx = index::load_local(dir, root)?;
    for e in idx.entries {
        let child_rel = rel_join(parent_rel, &e.name);
        if e.is_dir() {
            dirs.push(PlanDir {
                parent_rel: parent_rel.to_string(),
                name: e.name.clone(),
                mtime: e.mtime,
            });
            plan_local_dir(&dir.join(&e.phys), &child_rel, dirs, files, root, depth + 1)?;
        } else {
            let mut parts = Vec::with_capacity(e.parts.len());
            for p in &e.parts {
                let path = dir.join(p);
                let len = fs::metadata(&path)
                    .map_err(|err| format!("{}：{err}", e.name))?
                    .len();
                parts.push(PartSrc::Local(path, len));
            }
            files.push(PlanFile {
                parent_rel: parent_rel.to_string(),
                name: e.name.clone(),
                size: e.size,
                mtime: e.mtime,
                mime: e.mime.clone(),
                parts,
            });
        }
    }
    Ok(())
}

fn plan_remote_entry(
    plugin: &Arc<Plugin>,
    cache: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    key: &str,
    final_name: &str,
    parent_rel: &str,
    dirs: &mut Vec<PlanDir>,
    files: &mut Vec<PlanFile>,
) -> Result<(), String> {
    let (parent_key, parent_real, idx, pos) = remote::find_entry(plugin, cache, root, key)?;
    let e = idx.entries[pos].clone();
    let child_rel = rel_join(parent_rel, final_name);
    if e.is_dir() {
        dirs.push(PlanDir {
            parent_rel: parent_rel.to_string(),
            name: final_name.to_string(),
            mtime: e.mtime,
        });
        let real = remote::join(e.physical_base(&parent_real), &e.phys);
        let logical = remote::join(&parent_key, &e.phys);
        plan_remote_dir(
            plugin,
            cache,
            root,
            &real,
            &logical,
            &child_rel,
            dirs,
            files,
            1,
        )
    } else {
        let base = e.physical_base(&parent_real).to_string();
        let mut parts = Vec::with_capacity(e.parts.len());
        for p in &e.parts {
            let part_key = remote::join(&base, p);
            let len = plugin
                .stat(&part_key)
                .map_err(|err| format!("{}：{err}", e.name))?
                .size;
            parts.push(PartSrc::Remote(part_key, len));
        }
        files.push(PlanFile {
            parent_rel: parent_rel.to_string(),
            name: final_name.to_string(),
            size: e.size,
            mtime: e.mtime,
            mime: e.mime.clone(),
            parts,
        });
        Ok(())
    }
}

fn plan_remote_dir(
    plugin: &Arc<Plugin>,
    cache: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    real: &str,
    logical: &str,
    parent_rel: &str,
    dirs: &mut Vec<PlanDir>,
    files: &mut Vec<PlanFile>,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("目录层级过深".to_string());
    }
    let idx = index::load_remote_forced(plugin, cache, real, root)?;
    for e in idx.entries {
        let child_rel = rel_join(parent_rel, &e.name);
        if e.is_dir() {
            dirs.push(PlanDir {
                parent_rel: parent_rel.to_string(),
                name: e.name.clone(),
                mtime: e.mtime,
            });
            let child_real = remote::join(e.physical_base(real), &e.phys);
            let child_logical = remote::join(logical, &e.phys);
            plan_remote_dir(
                plugin,
                cache,
                root,
                &child_real,
                &child_logical,
                &child_rel,
                dirs,
                files,
                depth + 1,
            )?;
        } else {
            let base = e.physical_base(real).to_string();
            let mut parts = Vec::with_capacity(e.parts.len());
            for p in &e.parts {
                let part_key = remote::join(&base, p);
                let len = plugin
                    .stat(&part_key)
                    .map_err(|err| format!("{}：{err}", e.name))?
                    .size;
                parts.push(PartSrc::Remote(part_key, len));
            }
            files.push(PlanFile {
                parent_rel: parent_rel.to_string(),
                name: e.name.clone(),
                size: e.size,
                mtime: e.mtime,
                mime: e.mime.clone(),
                parts,
            });
        }
    }
    Ok(())
}

/// 包一层写入器：数写出的字节，取消时停下。
struct CopyProgressWriter {
    inner: RemoteWriter,
    progress: Arc<Progress>,
}

impl Write for CopyProgressWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.progress.cancelled() {
            return Err(std::io::Error::other(CANCELLED));
        }
        let n = self.inner.write(buf)?;
        self.progress.add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn download_part(
    source: &RelaySource,
    part: &PartSrc,
    temp: &Path,
    progress: &Arc<Progress>,
) -> Result<(), String> {
    let mut out = File::create(temp).map_err(|e| format!("创建中转文件失败：{e}"))?;
    let mut buf = vec![0u8; COPY_BUF];
    match (source, part) {
        (RelaySource::Local, PartSrc::Local(path, _)) => {
            let mut src = File::open(path).map_err(|e| format!("打开本机密文分片失败：{e}"))?;
            loop {
                if progress.cancelled() {
                    return Err(CANCELLED.to_string());
                }
                let n = src.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                progress.add(n as u64);
            }
        }
        (RelaySource::Remote { plugin, .. }, PartSrc::Remote(key, len)) => {
            let reader = plugin.open_read(key)?;
            let mut offset = 0u64;
            while offset < *len {
                if progress.cancelled() {
                    return Err(CANCELLED.to_string());
                }
                let want = ((*len - offset) as usize).min(buf.len());
                reader
                    .read_exact_at(offset, &mut buf[..want])
                    .map_err(|e| format!("读取网盘密文失败：{e}"))?;
                out.write_all(&buf[..want]).map_err(|e| e.to_string())?;
                progress.add(want as u64);
                offset += want as u64;
            }
        }
        _ => return Err("来源与分片类型不匹配".to_string()),
    }
    out.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn upload_part(
    plugin: &Arc<Plugin>,
    dest_key: &str,
    temp: &Path,
    size: u64,
    progress: &Arc<Progress>,
) -> Result<(), String> {
    let writer = plugin.open_write(dest_key, size)?;
    let mut writer = CopyProgressWriter {
        inner: writer,
        progress: progress.clone(),
    };
    let mut file = File::open(temp).map_err(|e| format!("打开中转文件失败：{e}"))?;
    let mut buf = vec![0u8; COPY_BUF];
    loop {
        if progress.cancelled() {
            return Err(CANCELLED.to_string());
        }
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).map_err(|e| e.to_string())?;
    }
    writer.flush().map_err(|e| e.to_string())?;
    let base = progress.done().saturating_sub(size);
    writer
        .inner
        .finish_with(progress.cancel_flag(), progress.done_counter(), base)
        .map_err(|e| e.to_string())
}

/// 目标端本轮创建过的物理对象，失败时按相反顺序清理。
enum Created {
    Dir(String),
    File(String),
}

/// 把本条目改动过的目录索引落盘：锁内「重读最新索引 → 合并 → 原子保存」，目录先子后父。
/// 每个顶层条目（或其当前一轮）单独提交，条目提交成功后才记入 finished，
/// 这样任务被杀/中断后重启只需重做未完成的顶层条目。
fn commit_touched_indices(
    dest: &RelayDest,
    root: &RootKey,
    indices: &mut HashMap<String, IndexFile>,
    keys: &HashMap<String, String>,
    touched: &HashSet<String>,
) -> Result<(), String> {
    let mut rels: Vec<&String> = touched.iter().collect();
    rels.sort_by(|a, b| {
        let da = if a.is_empty() { 0 } else { a.matches('/').count() + 1 };
        let db = if b.is_empty() { 0 } else { b.matches('/').count() + 1 };
        db.cmp(&da)
    });
    let _guard = index::lock_mutations();
    for rel in rels {
        let Some(key) = keys.get(rel) else { continue };
        let add = indices
            .get(rel)
            .map(|i| i.entries.clone())
            .unwrap_or_default();
        let merged = match dest {
            RelayDest::Local { .. } => {
                let mut current = index::load_local(Path::new(key), root)?;
                index::merge_entries(&mut current.entries, &add)?;
                index::save_local(Path::new(key), root, &current)?;
                current
            }
            RelayDest::Remote {
                plugin,
                indices: cache,
                ..
            } => {
                let mut current = index::load_remote_forced(plugin, cache, key, root)?;
                index::merge_entries(&mut current.entries, &add)?;
                index::save_remote(plugin, key, root, &current)?;
                cache.lock().unwrap().indices.insert(key.clone(), Arc::new(current.clone()));
                current
            }
        };
        indices.insert(rel.clone(), merged);
    }
    Ok(())
}

/// 剪切模式：目标索引已提交后清理来源条目。对「之前已完成（finished）但来源仍在」的条目也补删，
/// 覆盖「目标已提交但还没来得及删源就被中断」的重启续传场景。
fn cleanup_cut_sources(spec: &RelaySpec, ckpt: &Checkpoint, failed: &mut Vec<String>) {
    if spec.mode != CopyMode::Cut {
        return;
    }
    let mut pairs: Vec<(String, bool)> = Vec::new();
    for item in &spec.items {
        if !ckpt.has_finished(&item.key) {
            continue;
        }
        let exists = match &spec.source {
            RelaySource::Local => index::find_local(Path::new(&item.key), &spec.root).is_ok(),
            RelaySource::Remote {
                plugin, indices, ..
            } => remote::find_entry(plugin, indices, &spec.root, &item.key).is_ok(),
        };
        if exists {
            pairs.push((item.key.clone(), item.is_dir));
        }
    }
    if pairs.is_empty() {
        return;
    }
    let outcome = match &spec.source {
        RelaySource::Local => ops::delete_paths(&pairs, &spec.root),
        RelaySource::Remote {
            plugin, indices, ..
        } => remote::delete_remote(plugin, indices, &spec.root, &pairs),
    };
    if let Err(e) = outcome {
        failed.push(format!("清理来源失败：{e}"));
    }
}

/// 把一个文件的所有源分片写到目标目录，返回目标物理分片名列表。
/// - 未超目标分片上限：源密文原样下载到中转再上传（不重加密）；
/// - 超过目标分片上限（如蓝奏 100MiB）：流式解密源分片，按上限明文切片重新加密成多个新容器再上传。
#[allow(clippy::too_many_arguments)]
fn upload_file_parts(
    source: &RelaySource,
    dest: &RelayDest,
    parent_real: &str,
    relay_dir: &Path,
    parts: &[PartSrc],
    target_limit: Option<u64>,
    root: &RootKey,
    progress: &Arc<Progress>,
    created: &mut Vec<Created>,
) -> Result<Vec<String>, String> {
    let mut new_parts: Vec<String> = Vec::with_capacity(parts.len());
    for part in parts {
        if let Some(limit) = target_limit {
            if part.len() > limit {
                let src: Arc<dyn ReadAt> = match (source, part) {
                    (RelaySource::Local, PartSrc::Local(path, _)) => {
                        crate::file::open_local_part_source(path)?
                    }
                    (RelaySource::Remote { plugin, .. }, PartSrc::Remote(key, _)) => {
                        Arc::new(plugin.open_read(key)?)
                    }
                    _ => return Err("来源与分片类型不匹配".to_string()),
                };
                let container = crate::file::open_part_container(&src, root)?;
                let produced = crate::file::rechunk_container_to_files(
                    src, &container, relay_dir, limit, root,
                )?;
                // 源分片读取没有经过 download_part，按源密文大小近似计入下载进度。
                progress.add(part.len());
                let mut failure: Option<String> = None;
                for i in 0..produced.len() {
                    let (tmp_path, tmp_size) = (&produced[i].0, produced[i].1);
                    let part_name = random_name();
                    let dest_part_key = dest.join_child(parent_real, &part_name);
                    created.push(Created::File(dest_part_key.clone()));
                    let res = dest.commit_part(&dest_part_key, tmp_path, tmp_size, progress);
                    let _ = fs::remove_file(tmp_path);
                    match res {
                        Ok(()) => new_parts.push(part_name),
                        Err(e) => {
                            for (remaining, _) in produced.iter().skip(i + 1) {
                                let _ = fs::remove_file(remaining);
                            }
                            failure = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = failure {
                    return Err(e);
                }
                continue;
            }
        }
        let temp = relay_dir.join(format!("relay-{}-{}.part", std::process::id(), random_name()));
        if let Err(e) = download_part(source, part, &temp, progress) {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        let part_name = random_name();
        let dest_part_key = dest.join_child(parent_real, &part_name);
        created.push(Created::File(dest_part_key.clone()));
        let uploaded = dest.commit_part(&dest_part_key, &temp, part.len(), progress);
        let _ = fs::remove_file(&temp);
        uploaded?;
        new_parts.push(part_name);
    }
    Ok(new_parts)
}

/// 执行一次中转搬运任务（复制 / 剪切）。已完成的顶层条目记在任务检查点 `ckpt.finished` 里：
/// 每个顶层条目的目标索引落盘成功后才记录（并置脏等待队列节拍写盘），重启/重试时跳过；
/// 剪切清理来源在每轮结束时按 finished 补做。
pub fn run_relay_copy(
    spec: &RelaySpec,
    progress: &Arc<Progress>,
    ckpt: &Checkpoint,
) -> Result<String, String> {
    let root = &spec.root;
    progress.set_label("正在扫描…");
    {
        fs::create_dir_all(&spec.relay_dir)
            .map_err(|e| format!("无法创建中转目录 {}：{e}", spec.relay_dir.display()))?;
    }
    let dest_real = spec.dest.resolve_root(root)?;
    let dest_index = spec.dest.load_index(&dest_real, root)?;
    let mut used: HashSet<String> = dest_index
        .entries
        .iter()
        .map(|e| e.name.trim().to_lowercase())
        .collect();

    // 扫描并展开选中的条目（已完成的顶层条目在续传时跳过）。
    let mut plan_dirs: Vec<PlanDir> = Vec::new();
    let mut plan_files: Vec<PlanFile> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    // 每个顶层条目在计划里的起止范围
    struct TopRange {
        item: RelayItem,
        dir_start: usize,
        dir_end: usize,
        file_start: usize,
        file_end: usize,
        /// 计划时分配的目标顶层名称
        _final_name: String,
    }
    let mut tops: Vec<TopRange> = Vec::new();
    for item in &spec.items {
        // 续传时跳过上次已经搬运成功的顶层条目（finished 只在目标索引落盘后记录）。
        if ckpt.has_finished(&item.key) {
            continue;
        }
        let final_name = unique_dest_name(&mut used, &item.name, item.is_dir);
        let dir_start = plan_dirs.len();
        let file_start = plan_files.len();
        let result = match &spec.source {
            RelaySource::Local => {
                plan_local_entry(&item.key, &final_name, "", root, &mut plan_dirs, &mut plan_files)
            }
            RelaySource::Remote {
                plugin, indices, ..
            } => plan_remote_entry(
                plugin,
                indices,
                root,
                &item.key,
                &final_name,
                "",
                &mut plan_dirs,
                &mut plan_files,
            ),
        };
        match result {
            Ok(()) => tops.push(TopRange {
                item: item.clone(),
                dir_start,
                dir_end: plan_dirs.len(),
                file_start,
                file_end: plan_files.len(),
                _final_name: final_name,
            }),
            Err(e) => {
                plan_dirs.truncate(dir_start);
                plan_files.truncate(file_start);
                eprintln!("[搬运] {}：{e}", item.name);
                failed.push(format!("{}：{e}", item.name));
            }
        }
    }

    let verb = if spec.mode == CopyMode::Copy {
        "已复制"
    } else {
        "已移动"
    };
    if tops.is_empty() {
        if failed.is_empty() {
            // 所有条目都已在之前的运行中完成（例如最后一项提交后、删除来源前被中断）：
            // 补做剪切来源清理后按成功结束。
            cleanup_cut_sources(spec, ckpt, &mut failed);
            if failed.is_empty() {
                return Ok(format!("{verb} 0 个文件（此前已全部完成）"));
            }
            return Err(format!("{verb} 0 个文件（{} 项失败，第一个：{}）", failed.len(), failed[0]));
        }
        return Err(format!(
            "没有可搬运的内容{}",
            failed
                .first()
                .map(|f| format!("（{f}）"))
                .unwrap_or_default()
        ));
    }

    let total_files: usize = plan_files.len();
    let total_bytes: u64 = plan_files
        .iter()
        .flat_map(|f| f.parts.iter())
        .map(|p| p.len().saturating_mul(2))
        .sum();
    progress.set_total(total_bytes);

    // 目标目录树：相对路径 → 目标真实物理目录；各目录的内存索引副本。
    let mut keys: HashMap<String, String> = HashMap::new();
    let mut indices: HashMap<String, IndexFile> = HashMap::new();
    keys.insert(String::new(), dest_real.clone());
    indices.insert(String::new(), dest_index.clone());

    let mut moved_files = 0usize;
    let mut done_items = 0usize;
    let mut file_seq = 0usize;
    // 目标渠道声明的单物理分片上限（MiB → 字节）；本机目标不限制。
    let target_part_limit: Option<u64> = match &spec.dest {
        RelayDest::Remote { plugin, .. } => {
            plugin.max_part_mb().map(|mb| mb as u64 * 1024 * 1024)
        }
        RelayDest::Local { .. } => None,
    };

    for top in &tops {
        if progress.cancelled() {
            cleanup_cut_sources(spec, ckpt, &mut failed);
            return Err(CANCELLED.to_string());
        }
        let snap_indices = indices.clone();
        let snap_keys = keys.clone();
        let mut created: Vec<Created> = Vec::new();
        let mut touched: HashSet<String> = HashSet::new();
        let item_result = (|| -> Result<usize, String> {
            // 1) 建目录（新目录先落一份空索引，提交阶段再合并本条目内容）
            for pd in &plan_dirs[top.dir_start..top.dir_end] {
                let parent_real = keys
                    .get(&pd.parent_rel)
                    .cloned()
                    .ok_or_else(|| format!("{}：父目录还没有创建", pd.name))?;
                let phys = random_name();
                let dir_real = spec.dest.join_child(&parent_real, &phys);
                spec.dest.create_dir(&dir_real)?;
                created.push(Created::Dir(dir_real.clone()));
                // 远端空子索引懒创建（缺失按空处理）；本机仍写空索引。
                if matches!(spec.dest, RelayDest::Local { .. }) {
                    spec.dest.save_index(&dir_real, root, &IndexFile::default())?;
                }
                let rel = rel_join(&pd.parent_rel, &pd.name);
                keys.insert(rel.clone(), dir_real);
                indices.insert(rel.clone(), IndexFile::default());
                touched.insert(pd.parent_rel.clone());
                touched.insert(rel);
                if let Some(parent_idx) = indices.get_mut(&pd.parent_rel) {
                    parent_idx.entries.push(IndexEntry {
                        name: pd.name.clone(),
                        kind: EntryKind::Dir,
                        phys,
                        parts: Vec::new(),
                        size: 0,
                        mtime: pd.mtime,
                        mime: None,
                        phys_base: None,
                        dir_size: None,
                    });
                } else {
                    return Err(format!("{}：找不到父目录索引", pd.name));
                }
            }
            // 2) 逐文件搬运分片
            let mut count = 0usize;
            for pf in &plan_files[top.file_start..top.file_end] {
                if progress.cancelled() {
                    return Err(CANCELLED.to_string());
                }
                let parent_real = keys
                    .get(&pf.parent_rel)
                    .cloned()
                    .ok_or_else(|| format!("{}：父目录还没有创建", pf.name))?;
                file_seq += 1;
                progress.set_label(format!(
                    "{}（{}/{}）",
                    rel_join(&pf.parent_rel, &pf.name),
                    file_seq,
                    total_files
                ));
                let new_parts = upload_file_parts(
                    &spec.source,
                    &spec.dest,
                    &parent_real,
                    &spec.relay_dir,
                    &pf.parts,
                    target_part_limit,
                    root,
                    progress,
                    &mut created,
                )?;
                let entry = IndexEntry {
                    name: pf.name.clone(),
                    kind: EntryKind::File,
                    phys: String::new(),
                    parts: new_parts,
                    size: pf.size,
                    mtime: pf.mtime,
                    mime: pf.mime.clone().or_else(|| guess_mime(&pf.name)),
                    phys_base: None,
                    dir_size: None,
                };
                touched.insert(pf.parent_rel.clone());
                if let Some(parent_idx) = indices.get_mut(&pf.parent_rel) {
                    parent_idx.entries.push(entry);
                } else {
                    return Err(format!("{}：找不到父目录索引", pf.name));
                }
                count += 1;
            }
            Ok(count)
        })();
        match item_result {
            Ok(count) => {
                // 3) 本条目目标索引落盘（失败则回滚本条目产物与内存态）
                match commit_touched_indices(&spec.dest, root, &mut indices, &keys, &touched) {
                    Ok(()) => {
                        moved_files += count;
                        done_items += 1;
                        ckpt.finish(&top.item.key);
                    }
                    Err(e) => {
                        spec.dest.cleanup_created(&created);
                        indices = snap_indices;
                        keys = snap_keys;
                        eprintln!("[搬运] {}：写入目标目录索引失败：{e}", top.item.name);
                        failed.push(format!("{}：写入目标目录索引失败：{e}", top.item.name));
                    }
                }
            }
            Err(e) => {
                // 整个顶层条目回滚：清掉本轮已建的物理目录/分片，恢复目标索引快照。
                spec.dest.cleanup_created(&created);
                indices = snap_indices;
                keys = snap_keys;
                if e == CANCELLED {
                    cleanup_cut_sources(spec, ckpt, &mut failed);
                    return Err(CANCELLED.to_string());
                }
                eprintln!("[搬运] {}：{e}", top.item.name);
                failed.push(format!("{}：{e}", top.item.name));
            }
        }
    }

    if done_items == 0 {
        return Err(format!(
            "没有搬运成功{}",
            failed
                .first()
                .map(|f| format!("（{f}）"))
                .unwrap_or_default()
        ));
    }

    // 4) 剪切：目标索引已全部落盘后，才删除成功搬运的来源条目（含此前已完成但来源仍在的）。
    cleanup_cut_sources(spec, ckpt, &mut failed);

    if failed.is_empty() {
        Ok(format!("{verb} {moved_files} 个文件"))
    } else {
        Err(format!(
            "{verb} {moved_files} 个文件（{} 项失败，第一个：{}）",
            failed.len(),
            failed.first().cloned().unwrap_or_default()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{IndexEntry, IndexFile, RemoteCache};
    use crate::test_support::{spawn_webdav_plugin, WebdavTestServer};
    use fsc_plugin::Plugin;

    fn write_remote(plugin: &Arc<Plugin>, path: &str, data: &[u8]) {
        let mut writer = plugin.open_write(path, data.len() as u64).expect("open_write");
        writer.write_all(data).expect("write");
        writer.flush().unwrap();
        writer.finish().expect("finish");
    }

    fn file_entry(name: &str, parts: &[&str], size: u64) -> IndexEntry {
        IndexEntry {
            name: name.to_string(),
            kind: EntryKind::File,
            phys: String::new(),
            parts: parts.iter().map(|p| p.to_string()).collect(),
            size,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        }
    }

    fn dir_entry(name: &str, phys: &str) -> IndexEntry {
        IndexEntry {
            name: name.to_string(),
            kind: EntryKind::Dir,
            phys: phys.to_string(),
            parts: Vec::new(),
            size: 0,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        }
    }

    fn save_idx(
        plugin: &Arc<Plugin>,
        cache: &Arc<Mutex<RemoteCache>>,
        root: &RootKey,
        real: &str,
        index: &IndexFile,
    ) {
        index::save_remote(plugin, real, root, index).expect("save_remote index");
        remote::put_cache(cache, real, index);
    }

    /// 共享物理分片的删除边界：同账号复制只加索引（零流量），删除副本时物理分片保留，
    /// 直到最后一个引用被删才真正删除物理分片。
    #[test]
    fn remote_shared_part_delete_boundary() {
        let server = WebdavTestServer::start("refs-part");
        let plugin = spawn_webdav_plugin(&server, "refs-part");
        let root = RootKey::from_bytes([7u8; 32]);
        let cache = Arc::new(Mutex::new(RemoteCache::default()));
        let work = remote::ensure_work_dir(&plugin).expect("work dir");
        let dir_a = format!("{work}/dirA");
        let dir_b = format!("{work}/dirB");
        let sub = format!("{dir_a}/subphys");
        plugin.mkdir(&dir_a).unwrap();
        plugin.mkdir(&dir_b).unwrap();
        plugin.mkdir(&sub).unwrap();

        // 物理内容：A/f.bin 两个分片放在 A 的物理目录里；subphys 里放 g.bin 的分片。
        write_remote(&plugin, &format!("{dir_a}/part1"), b"AAAA");
        write_remote(&plugin, &format!("{dir_a}/part2"), b"BBBB");
        write_remote(&plugin, &format!("{sub}/part3"), b"CCCCC");

        let root_idx = IndexFile {
            version: index::INDEX_VERSION,
            entries: vec![dir_entry("A", "dirA"), dir_entry("B", "dirB")],
        };
        let a_idx = IndexFile {
            version: index::INDEX_VERSION,
            entries: vec![
                file_entry("f.bin", &["part1", "part2"], 8),
                dir_entry("sub", "subphys"),
            ],
        };
        let sub_idx = IndexFile {
            version: index::INDEX_VERSION,
            entries: vec![file_entry("g.bin", &["part3"], 5)],
        };
        let empty = IndexFile::default();
        save_idx(&plugin, &cache, &root, &work, &root_idx);
        save_idx(&plugin, &cache, &root, &dir_a, &a_idx);
        save_idx(&plugin, &cache, &root, &sub, &sub_idx);
        save_idx(&plugin, &cache, &root, &dir_b, &empty);

        // 同账号复制 A/f.bin → B（索引级，不搬密文）
        let src_key = format!("{dir_a}/part1");
        let msg = copy_remote_items(
            &plugin,
            &cache,
            &root,
            &[RelayItem {
                key: src_key.clone(),
                name: "f.bin".to_string(),
                size: 8,
                is_dir: false,
            }],
            &dir_b,
        )
        .expect("copy_remote_items");
        assert!(msg.contains("索引级"), "{msg}");
        assert!(plugin.stat(&format!("{dir_a}/part1")).is_ok(), "复制不应搬动物理分片");
        assert!(plugin.stat(&format!("{dir_a}/part2")).is_ok());
        let b_entries = remote::list_remote(&plugin, &cache, &root, &dir_b).unwrap();
        assert_eq!(b_entries.len(), 1);
        assert_eq!(b_entries[0].name, "f.bin");
        assert!(b_entries[0].phys_base.is_some(), "副本条目应指回源物理目录");
        let b_key = b_entries[0].remote_key(&dir_b);

        // 删除 B 里的副本：物理分片仍被 A 引用，必须保留
        remote::delete_remote(&plugin, &cache, &root, &[(b_key, false)]).expect("delete B copy");
        assert!(plugin.stat(&format!("{dir_a}/part1")).is_ok(), "还有 A 引用时 part1 不应被删");
        assert!(plugin.stat(&format!("{dir_a}/part2")).is_ok(), "还有 A 引用时 part2 不应被删");
        assert!(remote::list_remote(&plugin, &cache, &root, &dir_b).unwrap().is_empty());
        let a_entries = remote::list_remote(&plugin, &cache, &root, &dir_a).unwrap();
        assert!(a_entries.iter().any(|e| e.name == "f.bin"), "A 原条目应完好");

        // 删除 A 原条目：最后一个引用归零，物理分片才真正删除
        remote::delete_remote(&plugin, &cache, &root, &[(src_key, false)]).expect("delete A original");
        assert!(plugin.stat(&format!("{dir_a}/part1")).is_err(), "最后引用删除后 part1 应清理");
        assert!(plugin.stat(&format!("{dir_a}/part2")).is_err(), "最后引用删除后 part2 应清理");
        let a_entries = remote::list_remote(&plugin, &cache, &root, &dir_a).unwrap();
        assert!(!a_entries.iter().any(|e| e.name == "f.bin"));
        assert!(a_entries.iter().any(|e| e.name == "sub"), "同目录其他条目不受影响");
    }

    /// 共享物理目录的删除边界：复制目录后删除任意一侧，另一侧仍可读取；
    /// 两侧都删除后才递归清理物理目录与其中的密文分片。
    #[test]
    fn remote_shared_dir_delete_boundary() {
        let server = WebdavTestServer::start("refs-dir");
        let plugin = spawn_webdav_plugin(&server, "refs-dir");
        let root = RootKey::from_bytes([8u8; 32]);
        let cache = Arc::new(Mutex::new(RemoteCache::default()));
        let work = remote::ensure_work_dir(&plugin).expect("work dir");
        let dir_a = format!("{work}/dirA");
        let dir_b = format!("{work}/dirB");
        let sub = format!("{dir_a}/subphys");
        plugin.mkdir(&dir_a).unwrap();
        plugin.mkdir(&dir_b).unwrap();
        plugin.mkdir(&sub).unwrap();
        write_remote(&plugin, &format!("{sub}/part3"), b"CCCCC");

        let root_idx = IndexFile {
            version: index::INDEX_VERSION,
            entries: vec![dir_entry("A", "dirA"), dir_entry("B", "dirB")],
        };
        let a_idx = IndexFile {
            version: index::INDEX_VERSION,
            entries: vec![dir_entry("sub", "subphys")],
        };
        let sub_idx = IndexFile {
            version: index::INDEX_VERSION,
            entries: vec![file_entry("g.bin", &["part3"], 5)],
        };
        save_idx(&plugin, &cache, &root, &work, &root_idx);
        save_idx(&plugin, &cache, &root, &dir_a, &a_idx);
        save_idx(&plugin, &cache, &root, &sub, &sub_idx);
        save_idx(&plugin, &cache, &root, &dir_b, &IndexFile::default());

        // 同账号复制目录 A/sub → B
        let msg = copy_remote_items(
            &plugin,
            &cache,
            &root,
            &[RelayItem {
                key: sub.clone(),
                name: "sub".to_string(),
                size: 0,
                is_dir: true,
            }],
            &dir_b,
        )
        .expect("copy dir");
        assert!(msg.contains("索引级"), "{msg}");
        let b_entries = remote::list_remote(&plugin, &cache, &root, &dir_b).unwrap();
        assert_eq!(b_entries.len(), 1);
        assert_eq!(b_entries[0].name, "sub");
        let b_sub_key = b_entries[0].remote_key(&dir_b);

        // 先删 A 原目录：物理目录仍被 B 副本引用，保留；B 副本仍能列出并读到内部文件
        remote::delete_remote(&plugin, &cache, &root, &[(sub.clone(), true)]).expect("delete A sub");
        assert!(remote::list_remote(&plugin, &cache, &root, &dir_a).unwrap().is_empty());
        assert!(plugin.stat(&sub).is_ok(), "B 仍引用时物理目录 subphys 不应被删");
        assert!(plugin.stat(&format!("{sub}/part3")).is_ok(), "B 仍引用时内部密文分片不应被删");
        let copy_list = remote::list_remote(&plugin, &cache, &root, &b_sub_key).expect("列 B 的副本目录");
        assert_eq!(copy_list.len(), 1);
        assert_eq!(copy_list[0].name, "g.bin");

        // 再删 B 副本：最后一个引用归零，递归清理物理目录与其内部分片
        remote::delete_remote(&plugin, &cache, &root, &[(b_sub_key, true)]).expect("delete B copy");
        assert!(plugin.stat(&sub).is_err(), "最后引用删除后物理目录应清理");
        assert!(plugin.stat(&format!("{sub}/part3")).is_err(), "最后引用删除后分片应清理");
        assert!(plugin.stat(&dir_b).is_ok(), "B 目录自身不应被误删");
        assert!(remote::list_remote(&plugin, &cache, &root, &dir_b).unwrap().is_empty());
    }

    /// 目标分片上限 1MiB（模拟蓝奏云上限）：源 2MiB 单分片被重新切分为 2 个分片，明文一致；
    /// 未超限时保持原样搬运（1 个分片、密文字节不变）。
    #[test]
    fn relay_copy_rechunks_2mb_part_for_1mb_target_limit() {
        use crate::transfer::{run_encrypt, Checkpoint, Destination, Progress};
        use fsc_core::{EncryptOptions, DEFAULT_CHUNK_SIZE};
        let server = WebdavTestServer::start("rechunk");
        let plugin = spawn_webdav_plugin(&server, "rechunk");
        let root = RootKey::from_bytes([9u8; 32]);
        let work = remote::ensure_work_dir(&plugin).expect("work dir");
        let cache = Arc::new(Mutex::new(RemoteCache::default()));
        let base = std::env::temp_dir().join(format!("fsc-copy-rechunk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let data: Vec<u8> = (0..2 * 1024 * 1024u32).map(|i| ((i * 31 + 7) % 251) as u8).collect();
        // 源加密目录：2MiB 单分片（part_size=0 不拆）
        let input = base.join("input");
        std::fs::create_dir_all(&input).unwrap();
        std::fs::write(input.join("photo.bin"), &data).unwrap();
        let src_dir = base.join("src");
        run_encrypt(
            &[input.join("photo.bin")],
            &Destination::Local(src_dir.clone()),
            &root,
            &EncryptOptions { chunk_size: DEFAULT_CHUNK_SIZE },
            0,
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();
        let src_idx = index::load_local(&src_dir, &root).unwrap();
        let e = src_idx.entries[0].clone();
        assert_eq!(e.parts.len(), 1, "源应为单个 2MiB 分片");
        let src_part_path = src_dir.join(&e.parts[0]);
        let src_cipher_len = std::fs::metadata(&src_part_path).unwrap().len();

        let source = RelaySource::Local;
        let dest = RelayDest::Remote {
            url: "webdav://test".to_string(),
            plugin: plugin.clone(),
            dir_key: work.clone(),
            indices: cache.clone(),
        };
        let dest_real = dest.resolve_root(&root).unwrap();
        let relay_dir = base.join("relay");
        std::fs::create_dir_all(&relay_dir).unwrap();
        let part = PartSrc::Local(src_part_path.clone(), src_cipher_len);

        // 上限 1MiB：2MiB 源分片应被重切成 2 个新容器（各 1MiB 明文）
        let mut created = Vec::new();
        let names = upload_file_parts(
            &source,
            &dest,
            &dest_real,
            &relay_dir,
            &[part.clone()],
            Some(1024 * 1024),
            &root,
            &Progress::new(),
            &mut created,
        )
        .expect("rechunk upload");
        assert_eq!(names.len(), 2, "2MiB 源分片在 1MiB 上限下应拆成 2 个目标分片");
        for name in &names {
            let file = plugin.open_read(&remote::join(&dest_real, name)).unwrap();
            let container = fsc_core::Container::open(&file, &root).unwrap();
            assert_eq!(container.plaintext_size(), 1024 * 1024, "每个目标分片明文应为 1MiB");
            let cipher_len = plugin.stat(&remote::join(&dest_real, name)).unwrap().size;
            assert_ne!(cipher_len, src_cipher_len, "重分片后密文大小应与源单片不同");
            assert!(cipher_len < 1024 * 1024 + 4096, "目标分片密文应≈1MiB，实际 {cipher_len}");
        }
        let entry = IndexEntry {
            name: "photo.bin".to_string(),
            kind: EntryKind::File,
            phys: String::new(),
            parts: names.clone(),
            size: data.len() as u64,
            mtime: e.mtime,
            mime: e.mime.clone(),
            phys_base: None,
            dir_size: None,
        };
        let file = crate::file::FileLoc::Remote {
            plugin: plugin.clone(),
            parent: dest_real.clone(),
            entry,
        }
        .open(&root)
        .expect("open target entry");
        let mut out = Vec::new();
        file.decrypt_to(&mut out).unwrap();
        assert_eq!(out, data, "重分片后按分片顺序解密明文应与源一致");

        // 不设上限：原样搬运（1 个分片，密文字节数与源完全一致）
        let mut created2 = Vec::new();
        let names1 = upload_file_parts(
            &source,
            &dest,
            &dest_real,
            &relay_dir,
            &[part],
            None,
            &root,
            &Progress::new(),
            &mut created2,
        )
        .expect("verbatim upload");
        assert_eq!(names1.len(), 1, "未超限应保持原样单分片搬运");
        let copied_len = plugin.stat(&remote::join(&dest_real, &names1[0])).unwrap().size;
        assert_eq!(copied_len, src_cipher_len, "未超限原样搬运密文大小不变");
        let entry1 = IndexEntry {
            name: "photo.bin".to_string(),
            kind: EntryKind::File,
            phys: String::new(),
            parts: names1,
            size: data.len() as u64,
            mtime: e.mtime,
            mime: e.mime,
            phys_base: None,
            dir_size: None,
        };
        let file1 = crate::file::FileLoc::Remote {
            plugin: plugin.clone(),
            parent: dest_real,
            entry: entry1,
        }
        .open(&root)
        .unwrap();
        let mut out1 = Vec::new();
        file1.decrypt_to(&mut out1).unwrap();
        assert_eq!(out1, data);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 真实蓝奏云小流量联调：临时把蓝奏上限压到 1MiB（默认仍 100MiB），源 2MiB 单分片 →
    /// 中转复制自动重分片为 2 个 ≈1MiB 分片上传到蓝奏，校验分片数与明文一致后清理。
    #[test]
    #[ignore = "真实蓝奏云账号 + 小流量重分片联调（FSC_LANZOU_MAX_PART_MB=1 触发，2MiB 上传/回读）"]
    fn lanzou_rechunk_real_e2e() {
        use crate::transfer::{run_encrypt, Checkpoint, Destination, Progress};
        use fsc_core::{EncryptOptions, DEFAULT_CHUNK_SIZE};
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let root = fsc_core::builtin_root_key();
        let text = std::fs::read_to_string(manifest.join("../bin/data/accounts.json"))
            .expect("读取 bin/data/accounts.json");
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let accounts = v["accounts"].as_array().cloned().unwrap_or_default();
        let acc = accounts
            .iter()
            .find(|a| a["channel"].as_str() == Some("lanzou"))
            .expect("没有已保存的蓝奏云账号");
        let url = acc["url"].as_str().unwrap().to_string();
        let username = acc["username"].as_str().unwrap().to_string();
        let hex = acc["secret"].as_str().unwrap();
        let blob: Vec<u8> = (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
            .collect();
        let password = String::from_utf8(fsc_core::open_blob(&root, url.as_bytes(), &blob).unwrap()).unwrap();

        // 仅本次插件进程临时把蓝奏分片上限压到 1MiB 触发重分片（避免上传 100MiB 级流量）。
        std::env::set_var("FSC_LANZOU_MAX_PART_MB", "1");
        let exe = manifest.join("../bin/plugins/fsc-lanzou.exe");
        let data_dir = manifest.join("../bin/data/lanzou");
        let plugin = fsc_plugin::Plugin::spawn_with_data_dir(&exe, &data_dir).expect("spawn lanzou");
        std::env::remove_var("FSC_LANZOU_MAX_PART_MB");
        assert_eq!(plugin.max_part_mb(), Some(1), "测试覆盖的蓝奏上限应为 1MiB");
        plugin.connect(&url, &username, &password).expect("连接蓝奏云");
        let work = remote::ensure_work_dir(&plugin).expect("工作目录");
        let indices = Arc::new(Mutex::new(RemoteCache::default()));

        let base = std::env::temp_dir().join(format!("fsc-lz-rechunk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let data: Vec<u8> = (0..2 * 1024 * 1024u32).map(|i| ((i * 13 + 5) % 251) as u8).collect();
        let input = base.join("input");
        std::fs::create_dir_all(&input).unwrap();
        std::fs::write(input.join("photo.bin"), &data).unwrap();
        let src = base.join("src");
        run_encrypt(
            &[input.join("photo.bin")],
            &Destination::Local(src.clone()),
            &root,
            &EncryptOptions { chunk_size: DEFAULT_CHUNK_SIZE },
            0,
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();
        let e = index::load_local(&src, &root).unwrap().entries[0].clone();
        assert_eq!(e.parts.len(), 1, "源应为单个 2MiB 分片");

        let name = format!("fsc-rechunk-{}", std::process::id());
        remote::create_dir_remote(&plugin, &indices, &root, &work, &name).expect("建目标目录");
        let list = remote::list_remote(&plugin, &indices, &root, &work).unwrap();
        let dest_entry = list
            .iter()
            .find(|en| en.is_dir() && en.name == name)
            .expect("目标目录条目")
            .clone();
        let dest_key = dest_entry.remote_key(&work);
        let spec = RelaySpec {
            source: RelaySource::Local,
            dest: RelayDest::Remote {
                url: url.clone(),
                plugin: plugin.clone(),
                dir_key: dest_key.clone(),
                indices: indices.clone(),
            },
            items: vec![RelayItem {
                key: src.join(&e.parts[0]).to_string_lossy().into_owned(),
                name: "photo.bin".to_string(),
                size: e.size,
                is_dir: false,
            }],
            mode: CopyMode::Copy,
            relay_dir: base.join("relay"),
            root: root.duplicate(),
        };
        let ckpt = Checkpoint::new();
        let summary = crate::copy::run_relay_copy(&spec, &Progress::new(), &ckpt)
            .expect("重分片搬运到真实蓝奏");
        println!("[lanzou rechunk] summary={summary}");

        let dst_entries = remote::list_remote(&plugin, &indices, &root, &dest_key).unwrap();
        let target = dst_entries
            .iter()
            .find(|x| x.name == "photo.bin")
            .expect("目标条目")
            .clone();
        assert_eq!(target.parts.len(), 2, "蓝奏目标应得到 2 个 1MiB 分片");
        for p in &target.parts {
            let sz = plugin.stat(&remote::join(&dest_key, p)).unwrap().size;
            println!("[lanzou rechunk] part cipher={sz}");
            assert!(sz < 1024 * 1024 + 4096, "目标分片应≈1MiB，实际 {sz}");
        }
        let loc = crate::file::FileLoc::Remote {
            plugin: plugin.clone(),
            parent: dest_key.clone(),
            entry: target,
        };
        let file = loc.open(&root).expect("打开目标条目");
        let mut out = Vec::new();
        file.decrypt_to(&mut out).unwrap();
        assert_eq!(out, data, "真实蓝奏重分片后明文应与源一致");

        remote::delete_remote(&plugin, &indices, &root, &[(dest_key, true)]).expect("清理目标目录");
        assert!(remote::list_remote(&plugin, &indices, &root, &work)
            .unwrap()
            .iter()
            .all(|x| x.name != name));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 网盘目录总大小持久化：加密/复制/删除后各层目录条目的 dir_size 自动更新（无需选择时展开）。
    #[test]
    fn remote_directory_sizes_track_encrypt_copy_delete() {
        use crate::transfer::{run_encrypt, Checkpoint, Destination, Progress};
        use fsc_core::{EncryptOptions, DEFAULT_CHUNK_SIZE};
        let server = WebdavTestServer::start("dirsize");
        let plugin = spawn_webdav_plugin(&server, "dirsize");
        let root = RootKey::from_bytes([9u8; 32]);
        let cache = Arc::new(Mutex::new(RemoteCache::default()));
        let work = remote::ensure_work_dir(&plugin).expect("work");
        crate::totals::register(&plugin, root.duplicate(), &work);
        let base = std::env::temp_dir().join(format!("fsc-remote-dirsize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("in/相册/2024")).unwrap();
        std::fs::write(base.join("in/相册/a.txt"), b"hello").unwrap();
        let big: Vec<u8> = (0..4000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(base.join("in/相册/2024/b.bin"), &big).unwrap();
        let total = big.len() as u64;

        remote::create_dir_remote(&plugin, &cache, &root, &work, "相册").unwrap();
        let find_dir = |plugin: &Arc<Plugin>, cache: &Arc<Mutex<RemoteCache>>, name: &str| -> IndexEntry {
            let list = remote::list_remote(plugin, cache, &root, &work).unwrap();
            list.iter().find(|e| e.is_dir() && e.name == name).expect("目录条目").clone()
        };
        let album_phys = find_dir(&plugin, &cache, "相册");
        let album_key = album_phys.remote_key(&work);
        run_encrypt(
            &[base.join("in/相册/2024")],
            &Destination::Remote {
                plugin: plugin.clone(),
                url: "webdav://test".to_string(),
                dir: album_key.clone(),
                indices: cache.clone(),
            },
            &root,
            &EncryptOptions { chunk_size: DEFAULT_CHUNK_SIZE },
            0,
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();
        let album_entry = find_dir(&plugin, &cache, "相册");
        assert_eq!(album_entry.dir_size, Some(total), "网盘父目录条目应记录子树总大小");
        let inner = remote::list_remote(&plugin, &cache, &root, &album_key).unwrap();
        let sub = inner.iter().find(|e| e.is_dir() && e.name == "2024").unwrap();
        assert_eq!(sub.dir_size, Some(big.len() as u64), "嵌套目录条目应有自己的总大小");
        let sub_key = sub.remote_key(&album_key);
        let sub_list = remote::list_remote(&plugin, &cache, &root, &sub_key).unwrap();
        let b = sub_list.iter().find(|e| e.name == "b.bin").unwrap();
        let a_key = b.remote_key(&sub_key);

        // 复制文件到另一个目录：目标目录条目总大小随之增加
        remote::create_dir_remote(&plugin, &cache, &root, &work, "目标").unwrap();
        let target_key = find_dir(&plugin, &cache, "目标").remote_key(&work);
        copy_remote_items(
            &plugin,
            &cache,
            &root,
            &[RelayItem { key: a_key.clone(), name: "b.bin".into(), size: total, is_dir: false }],
            &target_key,
        )
        .unwrap();
        assert_eq!(find_dir(&plugin, &cache, "目标").dir_size, Some(total), "复制后目标目录总大小应增加");
        // 删除目标目录里的副本：总大小回到 0
        let target_list = remote::list_remote(&plugin, &cache, &root, &target_key).unwrap();
        let copy_key = target_list[0].remote_key(&target_key);
        remote::delete_remote(&plugin, &cache, &root, &[(copy_key, false)]).unwrap();
        assert_eq!(find_dir(&plugin, &cache, "目标").dir_size, Some(0), "删除后目标目录总大小应减少");
        // 删除原目录里的文件：父目录与祖先目录总大小都减少
        remote::delete_remote(&plugin, &cache, &root, &[(a_key, false)]).unwrap();
        let album_entry = find_dir(&plugin, &cache, "相册");
        assert_eq!(album_entry.dir_size, Some(0), "删除文件后祖先目录总大小应减少");
        crate::totals::flush_for(&plugin).unwrap();
        assert!(plugin.stat(&remote::join(&work, ".fsctotals")).is_ok(), "大小表应已写盘");
        let _ = std::fs::remove_dir_all(&base);
        crate::totals::unregister(&plugin);
    }

    /// ① 单级轻对账：外部（网页端）删除文件/文件夹后，进入对应目录列表会自动从索引剔除失效条目、
    /// 同步修正 .fsctotals 各分支大小并写盘一次，不再显示/统计已删除对象。
    #[test]
    fn remote_list_reconciles_external_deletions() {
        use crate::transfer::{run_encrypt, Checkpoint, Destination, Progress};
        use fsc_core::{EncryptOptions, DEFAULT_CHUNK_SIZE};
        let server = WebdavTestServer::start("reconcile");
        let plugin = spawn_webdav_plugin(&server, "reconcile");
        let root = RootKey::from_bytes([12u8; 32]);
        let cache = Arc::new(Mutex::new(RemoteCache::default()));
        let work = remote::ensure_work_dir(&plugin).expect("work");
        crate::totals::register(&plugin, root.duplicate(), &work);
        let base = std::env::temp_dir().join(format!("fsc-reconcile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("in/相册/2024")).unwrap();
        std::fs::write(base.join("in/相册/a.txt"), b"hello").unwrap();
        let big: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(base.join("in/相册/2024/b.bin"), &big).unwrap();
        let total = (5 + big.len()) as u64;

        // 加密目录树到网盘工作目录根
        run_encrypt(
            &[base.join("in/相册")],
            &Destination::Remote {
                plugin: plugin.clone(),
                url: "webdav://test".to_string(),
                dir: work.clone(),
                indices: cache.clone(),
            },
            &root,
            &EncryptOptions { chunk_size: DEFAULT_CHUNK_SIZE },
            0,
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();
        let root_list = remote::list_remote(&plugin, &cache, &root, &work).unwrap();
        let album = root_list.iter().find(|e| e.is_dir() && e.name == "相册").unwrap().clone();
        assert_eq!(album.dir_size, Some(total), "初始目录总大小");
        let album_key = album.remote_key(&work);
        // 无问题的列表对账不得重写 .fsctotals（先 flush 出 sidecar，再列一次并比对字节完全一致）
        crate::totals::flush_for(&plugin).unwrap();
        let read_totals = || {
            let file = plugin.open_read(&remote::join(&work, ".fsctotals")).unwrap();
            let mut buf = vec![0u8; file.size() as usize];
            file.read_exact_at(0, &mut buf).unwrap();
            buf
        };
        let before_totals = read_totals();
        let _ = remote::list_remote(&plugin, &cache, &root, &work).unwrap();
        crate::totals::flush_for(&plugin).unwrap();
        assert_eq!(read_totals(), before_totals, "对账无问题时不重写 .fsctotals");
        let album_list = remote::list_remote(&plugin, &cache, &root, &album_key).unwrap();
        let sub = album_list.iter().find(|e| e.is_dir() && e.name == "2024").unwrap().clone();
        let sub_key = sub.remote_key(&album_key);
        let a_entry = album_list.iter().find(|e| e.name == "a.txt").unwrap().clone();
        let a_key = a_entry.remote_key(&album_key);
        let (parent_real, entry) = {
            let (_pk, pr, idx, pos) = remote::find_entry(&plugin, &cache, &root, &a_key).unwrap();
            (pr, idx.entries[pos].clone())
        };
        let a_part = remote::join(&entry.physical_base(&parent_real), &entry.parts[0]);
        let real_sub = remote::resolve_dir_real(&plugin, &cache, &root, &sub_key).unwrap();

        // 1) 模拟在网页端删除文件 a.txt 的物理分片（不经过 FSC，索引/大小表都还是旧的）
        plugin.remove(&a_part).unwrap();
        // 对账按物理基目录节流 10 分钟：刚对账过的目录在节流期内直接复用缓存索引（不重新 list），
        // 因此这里立即再列仍然显示 a.txt（零请求）；清空对账时间表（等同 F5 强制对账）后才会剔除。
        let throttled = remote::list_remote(&plugin, &cache, &root, &album_key).unwrap();
        assert!(throttled.iter().any(|e| e.name == "a.txt"), "节流期内不重新对账");
        cache.lock().unwrap().reconcile_at.clear();
        // 对账发现 a.txt 的分片缺失 → 剔除条目并修正大小；之后列表不再有 a.txt
        let after = remote::list_remote(&plugin, &cache, &root, &album_key).unwrap();
        assert!(after.iter().all(|e| e.name != "a.txt"), "外部删除的文件不应再出现");
        assert!(after.iter().any(|e| e.name == "2024"));
        // 祖先目录大小同步减少（相册剩 2024 里的 3000）
        let root_list = remote::list_remote(&plugin, &cache, &root, &work).unwrap();
        let album_after = root_list.iter().find(|e| e.name == "相册").unwrap();
        assert_eq!(album_after.dir_size, Some(big.len() as u64), "祖先目录总大小同步修正");
        crate::totals::flush_for(&plugin).unwrap();
        assert!(plugin.stat(&remote::join(&work, ".fsctotals")).is_ok());

        // 2) 模拟在网页端删除整个文件夹 2024（物理目录直接删，FSC 索引仍指向它）
        plugin.remove(&real_sub).unwrap();
        cache.lock().unwrap().reconcile_at.clear();
        let album_list = remote::list_remote(&plugin, &cache, &root, &album_key).unwrap();
        assert!(album_list.is_empty(), "外部删除的文件夹应从父目录列表消失：{:?}", album_list.iter().map(|e| &e.name).collect::<Vec<_>>());
        let root_list = remote::list_remote(&plugin, &cache, &root, &work).unwrap();
        let album_after = root_list.iter().find(|e| e.name == "相册").unwrap();
        assert_eq!(album_after.dir_size, Some(0), "删除整个文件夹后祖先目录大小归零");
        // 再次列目录（无问题）不应再生变化，结果稳定
        let again = remote::list_remote(&plugin, &cache, &root, &album_key).unwrap();
        assert!(again.is_empty());
        crate::totals::flush_for(&plugin).unwrap();
        crate::totals::unregister(&plugin);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn remote_list_result_cache_hits_and_invalidates_on_writes() {
        use crate::transfer::{run_encrypt, Checkpoint, Destination, Progress};
        use fsc_core::{EncryptOptions, DEFAULT_CHUNK_SIZE};
        let server = WebdavTestServer::start("dircache");
        let plugin = spawn_webdav_plugin(&server, "dircache");
        let root = RootKey::from_bytes([21u8; 32]);
        let cache = Arc::new(Mutex::new(RemoteCache::default()));
        let work = remote::ensure_work_dir(&plugin).expect("work");
        crate::totals::register(&plugin, root.duplicate(), &work);
        let base = std::env::temp_dir().join(format!("fsc-dircache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("in/文档")).unwrap();
        std::fs::write(base.join("in/文档/说明.txt"), b"cached listing").unwrap();
        run_encrypt(
            &[base.join("in/文档")],
            &Destination::Remote {
                plugin: plugin.clone(),
                url: "webdav://test".to_string(),
                dir: work.clone(),
                indices: cache.clone(),
            },
            &root,
            &EncryptOptions {
                chunk_size: DEFAULT_CHUNK_SIZE,
            },
            0,
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();

        // 第一次列目录：未命中，读取索引并做单级轻对账
        let (first, real) = remote::list_remote_cached(&plugin, &cache, &root, &work).unwrap();
        assert_eq!(real, work);
        assert!(first.iter().any(|e| e.name == "文档"));
        // 第二次列同一目录：TTL 内直接命中内存缓存（零网盘请求），结果一致
        let (second, real2) = remote::list_remote_cached(&plugin, &cache, &root, &work).unwrap();
        assert_eq!(real2, real);
        assert_eq!(second.len(), first.len());
        {
            let c = cache.lock().unwrap();
            assert_eq!(c.listing_hits, 1);
            assert_eq!(c.listing_misses, 1);
        }
        // 任何写操作（保存索引推进代次）后旧列表自动失效：新建目录马上能在列表里看到
        remote::create_dir_remote(&plugin, &cache, &root, &work, "新目录").unwrap();
        let (third, _) = remote::list_remote_cached(&plugin, &cache, &root, &work).unwrap();
        assert!(
            third.iter().any(|e| e.name == "新目录"),
            "写操作后列表缓存应失效：{:?}",
            third.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        {
            let c = cache.lock().unwrap();
            assert_eq!(c.listing_misses, 2);
        }
        // 手动刷新（F5）语义：清空宿主缓存后强制重读，结果稳定
        {
            let mut c = cache.lock().unwrap();
            c.listings.clear();
            c.indices.clear();
        }
        let (fourth, _) = remote::list_remote_cached(&plugin, &cache, &root, &work).unwrap();
        assert_eq!(fourth.len(), third.len());
        crate::totals::flush_for(&plugin).unwrap();
        crate::totals::unregister(&plugin);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn lazy_child_index_and_batch_delete_by_parent() {
        use crate::transfer::{run_encrypt, Checkpoint, Destination, Progress};
        use fsc_core::{EncryptOptions, DEFAULT_CHUNK_SIZE};
        let server = WebdavTestServer::start("lazybatch");
        let plugin = spawn_webdav_plugin(&server, "lazybatch");
        let root = RootKey::from_bytes([22u8; 32]);
        let cache = Arc::new(Mutex::new(RemoteCache::default()));
        let work = remote::ensure_work_dir(&plugin).expect("work");
        crate::totals::register(&plugin, root.duplicate(), &work);

        // 新建目录懒创建：不写空子索引，但父索引有条目、列目录可用（缺失索引按空处理）
        remote::create_dir_remote(&plugin, &cache, &root, &work, "空目录").unwrap();
        assert!(plugin.move_verified(), "首次保存回读校验通过后信任 MOVE，后续保存不再回读");
        let root_rows = remote::list_remote(&plugin, &cache, &root, &work).unwrap();
        let empty = root_rows.iter().find(|e| e.is_dir() && e.name == "空目录").unwrap().clone();
        let empty_key = empty.remote_key(&work);
        let empty_real = remote::resolve_dir_real(&plugin, &cache, &root, &empty_key).unwrap();
        assert!(
            plugin.stat(&remote::join(&empty_real, index::INDEX_NAME)).is_err(),
            "空目录不应写空 .fscindex"
        );
        assert!(remote::list_remote(&plugin, &cache, &root, &empty_key).unwrap().is_empty());

        // 准备三个文件，放入同一父目录，然后一次调用批量删除其中两个
        let base = std::env::temp_dir().join(format!("fsc-lazybatch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("in/相册/子目录")).unwrap();
        std::fs::write(base.join("in/相册/a.txt"), b"aaa").unwrap();
        std::fs::write(base.join("in/相册/b.txt"), b"bbb").unwrap();
        std::fs::write(base.join("in/相册/c.txt"), b"ccc").unwrap();
        run_encrypt(
            &[base.join("in/相册")],
            &Destination::Remote {
                plugin: plugin.clone(),
                url: "webdav://test".to_string(),
                dir: work.clone(),
                indices: cache.clone(),
            },
            &root,
            &EncryptOptions {
                chunk_size: DEFAULT_CHUNK_SIZE,
            },
            0,
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();
        let root_rows = remote::list_remote(&plugin, &cache, &root, &work).unwrap();
        let album = root_rows.iter().find(|e| e.is_dir() && e.name == "相册").unwrap().clone();
        let album_key = album.remote_key(&work);
        let album_rows = remote::list_remote(&plugin, &cache, &root, &album_key).unwrap();
        let album_real = remote::resolve_dir_real(&plugin, &cache, &root, &album_key).unwrap();
        let key_of = |name: &str| {
            album_rows
                .iter()
                .find(|e| e.name == name)
                .unwrap()
                .remote_key(&album_key)
        };
        let (a_key, b_key, c_key) = (key_of("a.txt"), key_of("b.txt"), key_of("c.txt"));
        let res = remote::delete_remote(&plugin, &cache, &root, &[(a_key, false), (b_key, false)]);
        assert!(res.unwrap().contains("已删除 2 个"), "同父目录多条目应合并成功删除");
        let left = remote::list_remote_cached(&plugin, &cache, &root, &album_key).unwrap().0;
        assert!(left.iter().all(|e| e.name != "a.txt" && e.name != "b.txt"));
        assert!(left.iter().any(|e| e.name == "c.txt"));
        assert!(left.iter().any(|e| e.name == "子目录"));
        // 删除不存在的条目仍按失败汇报，但不影响同批其它条目
        let bad = remote::delete_remote(&plugin, &cache, &root, &[(c_key, false), ("/云上时光/不存在/xx".to_string(), false)]);
        assert!(bad.is_err());
        let left = remote::list_remote_cached(&plugin, &cache, &root, &album_key).unwrap().0;
        assert!(left.iter().all(|e| e.name != "c.txt"));
        let _ = album_real;
        crate::totals::flush_for(&plugin).unwrap();
        crate::totals::unregister(&plugin);
        let _ = std::fs::remove_dir_all(&base);
    }
}
