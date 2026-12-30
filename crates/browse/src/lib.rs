//! 共享浏览服务（v2）：加密空间的目录索引解析、逻辑路径解析与多分片只读文件读取。
//!
//! 数据源（安卓编译进来的 Backend / 桌面的插件宿主）由调用方提供，这里只负责：
//! - `.fscindex` 解密解析（与桌面 `index.rs` 同一格式：`seal_blob` + `INDEX_AAD` + JSON）
//! - 逻辑 key → 真实物理路径解析（含 `phys_base` 指回原物理目录的共享条目）
//! - 列目录得到「解密后原名」与稳定的条目 key
//! - 打开逻辑文件（一个或多个物理密文分片）并按明文偏移区间读取

use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;

use fsc_core::{guess_mime, open_blob, seal_blob, Container, EntryKind, ReadAt, RootKey};
use fsc_plugin::{Entry as RemoteEntry, EntryKind as RemoteKind};
use serde::{Deserialize, Serialize};

/// 网盘工作目录名（根目录下的明文目录）：逻辑命名空间以它为根。
pub const WORK_DIR_NAME: &str = "云上时光";
/// 每个物理目录里的加密索引文件名。
pub const INDEX_NAME: &str = ".fscindex";
/// 索引格式版本（与桌面端一致）。
pub const INDEX_VERSION: u32 = 1;
const INDEX_AAD: &[u8] = b"fsc-index-v2";
const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;

fn default_version() -> u32 {
    INDEX_VERSION
}

/// 加密索引里的一项（与桌面 `.fscindex` 字段完全兼容）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexEntry {
    /// 解密后的原名（文件或目录）。
    pub name: String,
    pub kind: EntryKind,
    /// 目录：物理目录名（随机十六进制）。
    #[serde(default)]
    pub phys: String,
    /// 文件：按顺序排列的物理分片文件名（随机十六进制）。
    #[serde(default)]
    pub parts: Vec<String>,
    /// 逻辑文件明文总大小（目录为 0）。
    pub size: u64,
    pub mtime: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// 物理内容实际所在目录（网盘物理路径，仅同账号移动后使用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phys_base: Option<String>,
    /// 目录的子树明文总大小（文件条目为 None；旧索引/未计算时 None 视为 0）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir_size: Option<u64>,
}

impl IndexEntry {
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }

    /// 网盘逻辑 key：目录 = 父 key + 物理目录名；文件 = 父 key + 首分片名。
    pub fn remote_key(&self, parent: &str) -> String {
        if self.is_dir() {
            join_path(parent, &self.phys)
        } else {
            join_path(
                parent,
                self.parts.first().map(String::as_str).unwrap_or(""),
            )
        }
    }

    /// 条目物理内容所在的父目录：优先 `phys_base`，否则就是索引所在目录。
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

/// 解密解析一份 `.fscindex` 字节（版本不符/损坏返回错误）。
pub fn decode_index(bytes: &[u8], root: &RootKey) -> Result<IndexFile, String> {
    let plain = open_blob(root, INDEX_AAD, bytes).map_err(|e| format!("目录索引解密失败：{e}"))?;
    let index: IndexFile =
        serde_json::from_slice(&plain).map_err(|e| format!("目录索引解析失败：{e}"))?;
    if index.version != INDEX_VERSION {
        return Err(format!("目录索引版本不支持：{}", index.version));
    }
    Ok(index)
}

/// 把索引编码加密成 `.fscindex` 字节（测试/工具用）。
pub fn encode_index(index: &IndexFile, root: &RootKey) -> Result<Vec<u8>, String> {
    let mut copy = index.clone();
    copy.version = INDEX_VERSION;
    let json = serde_json::to_vec(&copy).map_err(|e| format!("序列化目录索引失败：{e}"))?;
    Ok(seal_blob(root, INDEX_AAD, &json))
}

/// 默认的工作目录绝对路径：`/云上时光`。
pub fn default_work_dir() -> String {
    format!("/{WORK_DIR_NAME}")
}

/// 拼接网盘绝对路径。
pub fn join_path(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// 规范化网盘路径：去重复斜杠与结尾斜杠，拒绝 `..` 路径段。
pub fn normalize_path(path: &str) -> Result<String, String> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        if seg == ".." {
            return Err("路径不能包含 ..".to_string());
        }
        if seg != "." {
            parts.push(seg);
        }
    }
    if parts.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

fn is_missing_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    error.contains("找不到")
        || error.contains("不存在")
        || error.contains("没有返回该路径")
        || lower.contains("not found")
        || lower.contains("404")
}

/// 浏览数据源：安卓是编译进来的 Backend，桌面是插件宿主。
pub trait BrowseSource: Send + Sync {
    fn list(&self, path: &str) -> Result<Vec<RemoteEntry>, String>;
    fn stat(&self, path: &str) -> Result<RemoteEntry, String>;
    fn open_read(&self, path: &str) -> Result<Box<dyn ReadAt>, String>;
}

/// 列表里的一项：`key` 是传给打开/继续列目录的逻辑 key，`name` 是解密后的原名。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ListEntry {
    pub key: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub mime: Option<String>,
}

struct PartReader {
    src: Box<dyn ReadAt>,
    container: Container,
    /// 该分片在逻辑明文里的起始偏移。
    offset: u64,
}

/// 已打开的逻辑文件（可由多个物理密文分片组成），支持按明文偏移区间读取。
pub struct OpenedFile {
    pub name: String,
    pub size: u64,
    pub mtime: i64,
    pub mime: Option<String>,
    parts: Vec<PartReader>,
}

impl OpenedFile {
    /// 读取明文区间，跨物理分片自动切分；返回实际读到的字节数。
    pub fn read_plain_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, String> {
        if offset >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(self.size - offset) as usize;
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let Some(part) = self
                .parts
                .iter()
                .find(|p| pos >= p.offset && pos < p.offset + p.container.plaintext_size())
            else {
                break;
            };
            let local = pos - part.offset;
            let remain = (part.offset + part.container.plaintext_size() - pos) as usize;
            let take = remain.min(want - done);
            let n = part
                .container
                .read_plain_at(part.src.as_ref(), local, &mut buf[done..done + take])
                .map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("分片读取异常（返回 0 字节）".to_string());
            }
            done += n;
        }
        Ok(done)
    }

    /// 全量解密写到 sink，返回明文总字节数。
    pub fn decrypt_to<W: Write>(&self, sink: &mut W) -> Result<u64, String> {
        let mut written = 0u64;
        for part in &self.parts {
            written += part
                .container
                .decrypt_to(part.src.as_ref(), sink)
                .map_err(|e| e.to_string())?;
        }
        sink.flush().map_err(|e| e.to_string())?;
        Ok(written)
    }
}

/// v2 加密空间浏览器：持有数据源、根密钥与索引缓存（物理目录 → 解密后的索引）。
pub struct Browser {
    source: Arc<dyn BrowseSource>,
    root: RootKey,
    work_dir: String,
    cache: HashMap<String, IndexFile>,
}

impl Browser {
    pub fn new(source: Arc<dyn BrowseSource>, root: RootKey, work_dir: &str) -> Result<Self, String> {
        let work_dir = normalize_path(work_dir)?;
        Ok(Self {
            source,
            root,
            work_dir,
            cache: HashMap::new(),
        })
    }

    pub fn work_dir(&self) -> &str {
        &self.work_dir
    }

    /// 校验工作目录存在且是目录（只读端要求先在电脑端创建/上传过）。
    pub fn check_work_dir(&self) -> Result<(), String> {
        match self.source.stat(&self.work_dir) {
            Ok(entry) if entry.kind == RemoteKind::Dir => Ok(()),
            Ok(_) => Err(format!("网盘上的 {} 不是目录", self.work_dir)),
            Err(e) if is_missing_error(&e) => Err(format!(
                "网盘上还没有「{}」工作目录（请先在电脑端使用或上传后再浏览）",
                self.work_dir
            )),
            Err(e) => Err(format!("检查工作目录失败：{e}")),
        }
    }

    /// 清空索引缓存（外部刷新/重新扫描前可调用）。
    pub fn clear_cache(&mut self) {
        self.cache.clear();
    }

    fn normalize_key(&self, key: &str) -> Result<String, String> {
        let key = normalize_path(key.trim())?;
        if key == "/" {
            Ok(self.work_dir.clone())
        } else {
            Ok(key)
        }
    }

    fn split_key(key: &str) -> Result<(&str, &str), String> {
        let Some((parent, name)) = key.rsplit_once('/') else {
            return Err(format!("无效的路径：{key}"));
        };
        if name.is_empty() {
            return Err(format!("无效的路径：{key}"));
        }
        let parent = if parent.is_empty() { "/" } else { parent };
        Ok((parent, name))
    }

    /// 逻辑目录 key → 真实物理目录路径（`phys_base` 指向的共享目录也能解析）。
    pub fn resolve_dir_real(&mut self, key: &str) -> Result<String, String> {
        let key = self.normalize_key(key)?;
        if key == self.work_dir {
            return Ok(self.work_dir.clone());
        }
        let (parent_key, token) = Self::split_key(&key)?;
        if parent_key == "/" {
            return Ok(key);
        }
        let parent_real = self.resolve_dir_real(parent_key)?;
        let index = self.load_index_cached(&parent_real)?;
        if let Some(entry) = index
            .entries
            .iter()
            .find(|e| e.is_dir() && e.phys == token)
        {
            return Ok(join_path(entry.physical_base(&parent_real), &entry.phys));
        }
        if !index.entries.is_empty() {
            return Err(format!("目录索引里找不到目录：{token}"));
        }
        Ok(key)
    }

    fn load_index_cached(&mut self, real: &str) -> Result<IndexFile, String> {
        if let Some(hit) = self.cache.get(real) {
            return Ok(hit.clone());
        }
        self.load_index_forced(real)
    }

    /// 从网盘强制读取并解密某个真实物理目录的 `.fscindex` 并写入缓存。
    pub fn load_index_forced(&mut self, real: &str) -> Result<IndexFile, String> {
        let path = join_path(real, INDEX_NAME);
        let index = match self.source.open_read(&path) {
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
                decode_index(&buf, &self.root)?
            }
            Err(e) if is_missing_error(&e) => IndexFile::default(),
            Err(e) => return Err(format!("读取目录索引失败：{e}")),
        };
        self.cache.insert(real.to_string(), index.clone());
        Ok(index)
    }

    /// 列目录（逻辑 key，`"/"` 表示工作目录根）：强制重读目标目录索引，返回解密后的条目。
    pub fn list(&mut self, path: &str) -> Result<Vec<ListEntry>, String> {
        let key = self.normalize_key(path)?;
        let real = self.resolve_dir_real(&key)?;
        let index = self.load_index_forced(&real)?;
        let mut out: Vec<ListEntry> = index
            .entries
            .iter()
            .map(|entry| ListEntry {
                key: entry.remote_key(&key),
                name: entry.name.clone(),
                is_dir: entry.is_dir(),
                size: if entry.is_dir() {
                    entry.dir_size.unwrap_or(0)
                } else {
                    entry.size
                },
                mtime: entry.mtime,
                mime: entry.mime.clone().filter(|m| !m.is_empty()).or_else(|| {
                    if entry.is_dir() {
                        None
                    } else {
                        guess_mime(&entry.name)
                    }
                }),
            })
            .collect();
        // 目录在前，同级按名称（与桌面一致）
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(out)
    }

    /// 按逻辑 key 找到条目：返回（父 key，父目录真实路径，条目）。
    fn find_entry(&mut self, key: &str) -> Result<(String, String, IndexEntry), String> {
        let (parent_key, name) = {
            let key = self.normalize_key(key)?;
            let (p, n) = Self::split_key(&key)?;
            (p.to_string(), n.to_string())
        };
        let parent_real = self.resolve_dir_real(&parent_key)?;
        let index = self.load_index_forced(&parent_real)?;
        let entry = index
            .entries
            .into_iter()
            .find(|e| e.matches_key_name(&name))
            .ok_or_else(|| format!("目录索引里找不到条目：{name}"))?;
        Ok((parent_key, parent_real, entry))
    }

    /// 打开一个逻辑文件：按其全部物理分片建立按区间解密的读取器。
    pub fn open(&mut self, key: &str) -> Result<OpenedFile, String> {
        let (_parent_key, parent_real, entry) = self.find_entry(key)?;
        if entry.is_dir() {
            return Err("这是目录，不能按文件打开".to_string());
        }
        if entry.parts.is_empty() {
            return Err("条目没有物理分片".to_string());
        }
        let base = entry.physical_base(&parent_real).to_string();
        let mut parts = Vec::with_capacity(entry.parts.len());
        let mut offset = 0u64;
        for part in &entry.parts {
            let phys_path = join_path(&base, part);
            let src = self.source.open_read(&phys_path)?;
            let container = Container::open(src.as_ref(), &self.root)
                .map_err(|e| format!("打开分片失败（{part}）：{e}"))?;
            let size = container.plaintext_size();
            parts.push(PartReader {
                src,
                container,
                offset,
            });
            offset += size;
        }
        if offset != entry.size {
            return Err(format!(
                "分片总大小（{offset}）与索引记录（{}）不一致",
                entry.size
            ));
        }
        let mime = entry
            .mime
            .clone()
            .filter(|m| !m.is_empty())
            .or_else(|| guess_mime(&entry.name));
        Ok(OpenedFile {
            name: entry.name,
            size: entry.size,
            mtime: entry.mtime,
            mime,
            parts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsc_core::{encrypt_stream, EncryptOptions, MemSource, DEFAULT_CHUNK_SIZE};
    use fsc_plugin::{Entry, EntryKind as PluginKind};
    use std::sync::Mutex;

    /// 内存数据源：路径 → 网盘上的「物理文件」字节（已加密的索引与密文分片）。
    struct MemRemote {
        files: Mutex<HashMap<String, Vec<u8>>>,
        dirs: Mutex<std::collections::HashSet<String>>,
    }

    impl MemRemote {
        fn new() -> Self {
            let mut dirs = std::collections::HashSet::new();
            dirs.insert("/".to_string());
            Self {
                files: Mutex::new(HashMap::new()),
                dirs: Mutex::new(dirs),
            }
        }
        fn mkdir(&self, path: &str) {
            self.dirs.lock().unwrap().insert(normalize_path(path).unwrap());
        }
        fn put(&self, path: &str, data: Vec<u8>) {
            let path = normalize_path(path).unwrap();
            if let Some((parent, _)) = path.rsplit_once('/') {
                let parent = if parent.is_empty() { "/" } else { parent };
                self.mkdir(parent);
            }
            self.files.lock().unwrap().insert(path, data);
        }
    }

    impl BrowseSource for MemRemote {
        fn list(&self, path: &str) -> Result<Vec<Entry>, String> {
            let path = normalize_path(path)?;
            if !self.dirs.lock().unwrap().contains(&path) {
                return Err(format!("找不到目录：{path}"));
            }
            let prefix = if path == "/" { "/".to_string() } else { format!("{path}/") };
            let mut out = Vec::new();
            for (p, data) in self.files.lock().unwrap().iter() {
                if let Some(rest) = p.strip_prefix(&prefix) {
                    if !rest.contains('/') {
                        out.push(Entry {
                            name: rest.to_string(),
                            kind: PluginKind::File,
                            size: data.len() as u64,
                            mtime: 0,
                        });
                    }
                }
            }
            for d in self.dirs.lock().unwrap().iter() {
                if let Some(rest) = d.strip_prefix(&prefix) {
                    if !rest.is_empty() && !rest.contains('/') {
                        out.push(Entry {
                            name: rest.to_string(),
                            kind: PluginKind::Dir,
                            size: 0,
                            mtime: 0,
                        });
                    }
                }
            }
            Ok(out)
        }

        fn stat(&self, path: &str) -> Result<Entry, String> {
            let path = normalize_path(path)?;
            if self.dirs.lock().unwrap().contains(&path) {
                return Ok(Entry {
                    name: path.rsplit('/').next().unwrap_or("").to_string(),
                    kind: PluginKind::Dir,
                    size: 0,
                    mtime: 0,
                });
            }
            if let Some(data) = self.files.lock().unwrap().get(&path) {
                return Ok(Entry {
                    name: path.rsplit('/').next().unwrap_or("").to_string(),
                    kind: PluginKind::File,
                    size: data.len() as u64,
                    mtime: 0,
                });
            }
            Err(format!("路径不存在：{path}"))
        }

        fn open_read(&self, path: &str) -> Result<Box<dyn ReadAt>, String> {
            let path = normalize_path(path)?;
            let data = self
                .files
                .lock()
                .unwrap()
                .get(&path)
                .cloned()
                .ok_or_else(|| format!("路径不存在：{path}"))?;
            Ok(Box::new(MemSource::new(data)))
        }
    }

    fn encrypt_part(root: &RootKey, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        encrypt_stream(
            &mut &data[..],
            data.len() as u64,
            root,
            &EncryptOptions {
                chunk_size: DEFAULT_CHUNK_SIZE,
            },
            &mut out,
        )
        .unwrap();
        out
    }

    fn temp_work() -> (MemRemote, RootKey, String) {
        let remote = MemRemote::new();
        let root = RootKey::from_bytes([33u8; 32]);
        let work = default_work_dir();
        remote.mkdir(&work);
        (remote, root, work)
    }

    #[test]
    fn lists_v2_index_and_reads_multipart_with_phys_base() {
        let (remote, root, work) = temp_work();
        // 根目录索引：目录「照片」+ 文件「小说.bin」（两片）
        let p1 = vec![1u8; 1_000_000];
        let p2 = vec![2u8; 700_000];
        let mut all = p1.clone();
        all.extend_from_slice(&p2);
        remote.put(&format!("{work}/dirphys/.fscindex"), Vec::new()); // 先占位目录
        remote.put(&format!("{work}/partA"), encrypt_part(&root, &p1));
        remote.put(&format!("{work}/partB"), encrypt_part(&root, &p2));
        // 子目录物理目录与索引：文件 a.txt
        remote.put(&format!("{work}/dirphys/partC"), encrypt_part(&root, b"hello-v2"));
        let root_idx = IndexFile {
            version: INDEX_VERSION,
            entries: vec![
                IndexEntry {
                    name: "小说.bin".into(),
                    kind: EntryKind::File,
                    phys: String::new(),
                    parts: vec!["partA".into(), "partB".into()],
                    size: all.len() as u64,
                    mtime: 10,
                    mime: None,
                    phys_base: None,
                    dir_size: None,
                },
                IndexEntry {
                    name: "照片".into(),
                    kind: EntryKind::Dir,
                    phys: "dirphys".into(),
                    parts: Vec::new(),
                    size: 0,
                    mtime: 1,
                    mime: None,
                    phys_base: None,
                    dir_size: Some(8),
                },
            ],
        };
        let dir_idx = IndexFile {
            version: INDEX_VERSION,
            entries: vec![IndexEntry {
                name: "a.txt".into(),
                kind: EntryKind::File,
                phys: String::new(),
                parts: vec!["partC".into()],
                size: 8,
                mtime: 2,
                mime: Some("text/plain".into()),
                // 模拟同账号移动：物理分片实际在另一物理目录
                phys_base: Some(work.clone()),
                dir_size: None,
            }],
        };
        remote.put(
            &format!("{work}/.fscindex"),
            encode_index(&root_idx, &root).unwrap(),
        );
        // 把 dir_idx 放物理目录 dirphys 下；partC 通过 phys_base=work 指向 work/partC
        remote.put(&format!("{work}/partC"), encrypt_part(&root, b"hello-v2"));
        remote.put(
            &format!("{work}/dirphys/.fscindex"),
            encode_index(&dir_idx, &root).unwrap(),
        );

        let source: Arc<dyn BrowseSource> = Arc::new(remote);
        let mut browser = Browser::new(source, root, &work).unwrap();
        browser.check_work_dir().unwrap();

        // 根目录：目录在前，文件名解密；key 为物理路径
        let root_list = browser.list("/").unwrap();
        assert_eq!(root_list.len(), 2);
        assert!(root_list[0].is_dir);
        assert_eq!(root_list[0].name, "照片");
        assert_eq!(root_list[0].key, format!("{work}/dirphys"));
        assert_eq!(root_list[0].size, 8, "目录条目大小来自索引记录的子目录总大小");
        assert_eq!(root_list[1].name, "小说.bin");
        assert_eq!(root_list[1].size, all.len() as u64);
        assert_eq!(root_list[1].key, format!("{work}/partA"));

        // 多分片读取：跨分片偏移
        let file = browser.open(&root_list[1].key).unwrap();
        assert_eq!(file.name, "小说.bin");
        let mut buf = vec![0u8; 100];
        assert_eq!(file.read_plain_at(999_950, &mut buf).unwrap(), 100);
        assert_eq!(buf, vec![1u8; 50].into_iter().chain(vec![2u8; 50]).collect::<Vec<_>>());
        let mut tail = vec![0u8; 10];
        file.read_plain_at(all.len() as u64 - 10, &mut tail).unwrap();
        assert_eq!(tail, vec![2u8; 10]);

        // 子目录 + phys_base 重定位读取
        let child = browser.list(&root_list[0].key).unwrap();
        assert_eq!(child.len(), 1);
        assert_eq!(child[0].name, "a.txt");
        let sub = browser.open(&child[0].key).unwrap();
        assert_eq!(sub.size, 8);
        let mut out = Vec::new();
        sub.decrypt_to(&mut out).unwrap();
        assert_eq!(out, b"hello-v2");
    }

    #[test]
    fn rejects_missing_work_dir_and_path_traversal() {
        let remote = MemRemote::new();
        let root = RootKey::from_bytes([34u8; 32]);
        let source: Arc<dyn BrowseSource> = Arc::new(remote);
        let browser = Browser::new(source, root, &default_work_dir()).unwrap();
        assert!(browser.check_work_dir().unwrap_err().contains("还没有"));
        assert!(normalize_path("/云上时光/../etc").is_err());
        assert_eq!(normalize_path("/云上时光//a/./b/").unwrap(), "/云上时光/a/b");
    }
}
