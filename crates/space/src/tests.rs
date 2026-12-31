//! fsc-space 单测：用内存 Backend 覆盖建目录、上传、重命名、删除、引用计数缓存、搜索与维护。

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use fsc_plugin::{Backend, Entry, EntryKind, QuotaResult, ReadError, Upload};

use crate::{ConflictPolicy, RefCache, Space, UploadOutcome};

const WORK: &str = "/云上时光";

#[derive(Default)]
struct MemState {
    files: HashMap<String, Vec<u8>>,
    dirs: HashSet<String>,
}

#[derive(Clone, Default)]
struct MemBackend {
    state: Arc<Mutex<MemState>>,
}

impl MemBackend {
    fn new() -> Self {
        let b = Self::default();
        {
            let mut s = b.state.lock().unwrap();
            s.dirs.insert("/".to_string());
            s.dirs.insert(WORK.to_string());
        }
        b
    }

    fn put_file(&self, path: &str, bytes: Vec<u8>) {
        self.state.lock().unwrap().files.insert(path.to_string(), bytes);
    }

    fn has_file(&self, path: &str) -> bool {
        self.state.lock().unwrap().files.contains_key(path)
    }
}

fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => path[..i].to_string(),
    }
}

fn name_of(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

struct MemUpload {
    backend: MemBackend,
    path: String,
    buf: Vec<u8>,
}

impl Write for MemUpload {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Upload for MemUpload {
    fn finish(self: Box<Self>) -> Result<(), String> {
        self.backend.put_file(&self.path, self.buf);
        Ok(())
    }
}

impl Backend for MemBackend {
    fn name(&self) -> &str {
        "mem"
    }
    fn version(&self) -> &str {
        "0"
    }
    fn capabilities(&self) -> Vec<String> {
        Vec::new()
    }
    fn connect(&mut self, _url: &str, _user: &str, _pass: &str) -> Result<(), String> {
        Ok(())
    }
    fn stat(&self, path: &str) -> Result<Entry, String> {
        let s = self.state.lock().unwrap();
        if let Some(bytes) = s.files.get(path) {
            return Ok(Entry {
                name: name_of(path),
                kind: EntryKind::File,
                size: bytes.len() as u64,
                mtime: 0,
            });
        }
        if s.dirs.contains(path) {
            return Ok(Entry {
                name: name_of(path),
                kind: EntryKind::Dir,
                size: 0,
                mtime: 0,
            });
        }
        Err(format!("找不到：{path}"))
    }
    fn list(&self, dir: &str) -> Result<Vec<Entry>, String> {
        let s = self.state.lock().unwrap();
        let mut out = Vec::new();
        for (path, bytes) in &s.files {
            if parent_of(path) == dir {
                out.push(Entry {
                    name: name_of(path),
                    kind: EntryKind::File,
                    size: bytes.len() as u64,
                    mtime: 0,
                });
            }
        }
        for d in &s.dirs {
            if d != dir && parent_of(d) == dir {
                out.push(Entry {
                    name: name_of(d),
                    kind: EntryKind::Dir,
                    size: 0,
                    mtime: 0,
                });
            }
        }
        Ok(out)
    }
    fn read_range(&self, path: &str, offset: u64, length: u32) -> Result<Vec<u8>, ReadError> {
        let s = self.state.lock().unwrap();
        let Some(bytes) = s.files.get(path) else {
            return Err(ReadError::Other(format!("找不到：{path}")));
        };
        let start = offset as usize;
        if start >= bytes.len() {
            return Ok(Vec::new());
        }
        let end = (start + length as usize).min(bytes.len());
        Ok(bytes[start..end].to_vec())
    }
    fn read_all(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), ReadError> {
        let s = self.state.lock().unwrap();
        let Some(bytes) = s.files.get(path) else {
            return Err(ReadError::Other(format!("找不到：{path}")));
        };
        sink(bytes).map_err(ReadError::Other)
    }
    fn create(&self, path: &str, _size: u64) -> Result<Box<dyn Upload>, String> {
        Ok(Box::new(MemUpload {
            backend: self.clone(),
            path: path.to_string(),
            buf: Vec::new(),
        }))
    }
    fn mkdir(&self, path: &str) -> Result<(), String> {
        self.state.lock().unwrap().dirs.insert(path.to_string());
        Ok(())
    }
    fn remove(&self, path: &str) -> Result<(), String> {
        let mut s = self.state.lock().unwrap();
        s.files.remove(path);
        s.dirs.remove(path);
        Ok(())
    }
    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let mut s = self.state.lock().unwrap();
        if let Some(bytes) = s.files.remove(from) {
            s.files.insert(to.to_string(), bytes);
        }
        Ok(())
    }
    fn quota(&self) -> Result<QuotaResult, String> {
        Ok(QuotaResult {
            used: None,
            total: None,
        })
    }
}

fn make_space() -> (Space, MemBackend) {
    let mem = MemBackend::new();
    let backend: Arc<dyn Backend> = Arc::new(mem.clone());
    let space = Space::new(backend, fsc_core::builtin_root_key(), WORK)
        .unwrap()
        .with_ref_cache(Arc::new(RefCache::new()));
    (space, mem)
}

fn upload(space: &Space, dir: &str, name: &str, data: &[u8], policy: ConflictPolicy) -> UploadOutcome {
    space
        .upload_encrypt_stream(
            dir,
            name,
            data.len() as u64,
            "application/octet-stream",
            &mut &data[..],
            policy,
            &|_, _| {},
            &|| false,
        )
        .unwrap()
}

#[test]
fn create_upload_rename_delete_and_ref_cache() {
    let (space, mem) = make_space();

    // 建目录
    let docs = space.create_dir(WORK, "docs").unwrap();
    let root = space.load_index(WORK).unwrap();
    assert!(root.entries.iter().any(|e| e.name == "docs" && e.is_dir()));
    let docs_key = format!("{WORK}/{}", docs.phys);

    // 上传到子目录（逻辑 key 与 Browser 列表一致：目录用物理目录名 phys）
    let child_real = space.resolve_dir_real(&docs_key).unwrap();
    let outcome = upload(&space, &docs_key, "a.txt", b"hello", ConflictPolicy::Error);
    let UploadOutcome::Uploaded(entry) = outcome else {
        panic!("应上传成功");
    };
    assert_eq!(entry.size, 5);
    assert_eq!(entry.parts.len(), 1);
    assert!(mem.has_file(&format!("{child_real}/{}", entry.parts[0])));

    // 同名冲突：Error 报错、Rename 生成新名、Skip 跳过
    assert!(space
        .upload_encrypt_stream(
            &docs_key,
            "a.txt",
            5,
            "",
            &mut &b"world"[..],
            ConflictPolicy::Error,
            &|_, _| {},
            &|| false,
        )
        .is_err());
    let UploadOutcome::Uploaded(renamed) =
        upload(&space, &docs_key, "a.txt", b"world", ConflictPolicy::Rename)
    else {
        panic!("重命名冲突应上传成功");
    };
    assert_eq!(renamed.name, "a（2）.txt");
    assert!(matches!(
        upload(&space, &docs_key, "a.txt", b"x", ConflictPolicy::Skip),
        UploadOutcome::Skipped
    ));

    // 重命名（key 用文件第一个物理分片名）
    let key = format!("{docs_key}/{}", entry.parts[0]);
    space.rename(&key, "b.txt").unwrap();
    let child = space.load_index(&child_real).unwrap();
    assert!(child.entries.iter().any(|e| e.name == "b.txt"));
    assert!(!child.entries.iter().any(|e| e.name == "a.txt"));

    // 删除：按引用计数清理物理分片，并复用 RefCache
    let removed = space
        .delete(&[
            format!("{docs_key}/{}", entry.parts[0]),
            format!("{docs_key}/{}", renamed.parts[0]),
        ])
        .unwrap();
    assert!(removed.contains("已删除 2 个"));
    assert!(!mem.has_file(&format!("{child_real}/{}", entry.parts[0])));
    let child = space.load_index(&child_real).unwrap();
    assert!(child.entries.is_empty());

    // 再次删除另一个条目（RefCache 已缓存，路径仍然正确）
    let UploadOutcome::Uploaded(c) = upload(&space, &docs_key, "c.txt", b"abc", ConflictPolicy::Error)
    else {
        panic!("应上传成功");
    };
    space
        .delete(&[format!("{docs_key}/{}", c.parts[0])])
        .unwrap();
    assert!(space.load_index(&child_real).unwrap().entries.is_empty());
}

#[test]
fn search_and_maintain_scan_and_rebuild_dir_sizes() {
    let (space, mem) = make_space();
    let docs = space.create_dir(WORK, "docs").unwrap();
    let docs_key = format!("{WORK}/{}", docs.phys);
    let UploadOutcome::Uploaded(photo) =
        upload(&space, &docs_key, "Photo.txt", b"12345", ConflictPolicy::Error)
    else {
        panic!("应上传成功");
    };
    upload(&space, WORK, "readme.md", b"hello world", ConflictPolicy::Error);

    // 全局搜索：不区分大小写，命中子目录与根目录条目
    let hits = space.search("photo", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "Photo.txt");
    assert_eq!(hits[0].key, format!("{docs_key}/{}", photo.parts[0]));
    assert_eq!(hits[0].dir, docs_key);
    assert!(hits[0].mime.contains("text") || !hits[0].mime.is_empty());
    assert_eq!(space.search("  ", 10).unwrap().len(), 0);

    // 上传后自动维护目录大小链：docs 条目 dir_size 已为 5 字节
    let root = space.load_index(WORK).unwrap();
    let docs_entry = root.entries.iter().find(|e| e.name == "docs").unwrap();
    assert_eq!(docs_entry.dir_size, Some(5));

    // 重建目录大小：根目录 5 + 11 = 16 字节（与自动维护结果一致）
    let (_changed, total) = space.maintain_rebuild_dir_sizes().unwrap();
    assert_eq!(total, 16);
    let root = space.load_index(WORK).unwrap();
    let docs = root.entries.iter().find(|e| e.name == "docs").unwrap();
    assert_eq!(docs.dir_size, Some(5));

    // 维护扫描：无异常/无孤儿
    let report = space.maintain_scan(WORK).unwrap();
    assert_eq!(report.files, 2);
    assert!(report.broken.is_empty());
    assert!(report.orphans.is_empty());

    // 放入一个孤儿文件 → 扫描能发现，清理后消失
    let orphan = format!("{WORK}/orphan.bin");
    mem.put_file(&orphan, vec![1, 2, 3]);
    let report = space.maintain_scan(WORK).unwrap();
    assert_eq!(report.orphans, vec![orphan.clone()]);
    let msg = space.maintain_clean_orphans(WORK).unwrap();
    assert!(msg.contains("已清理 1 个"));
    assert!(!mem.has_file(&orphan));

    // 放入一个可恢复的候选索引（复制正式索引并改名）→ 扫描识别为候选且不算孤儿
    let real_index = mem
        .state
        .lock()
        .unwrap()
        .files
        .get(&format!("{WORK}/.fscindex"))
        .cloned()
        .unwrap();
    mem.put_file(&format!("{WORK}/(20260101).fscindex"), real_index);
    let report = space.maintain_scan(WORK).unwrap();
    assert_eq!(report.index_candidates.len(), 1);
    assert_eq!(report.index_candidates[0].entries, 2);
    assert!(report.orphans.is_empty());
}
