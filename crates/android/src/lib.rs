//! 安卓端：核心库与网盘模块编译进宿主进程，通过 JNI 给 Kotlin 调用。
//!
//! 已迁到 v2 协议/格式：网盘目录由 `.fscindex` 加密索引描述，逻辑文件由 1..N 个物理密文分片组成；
//! 目录解析与多分片区间读取复用 `fsc-browse`（与桌面同源的 v2 浏览逻辑，共享 `fsc-plugin` 的 Backend 接口）。
//! 明文只在内存里：图片由 Kotlin 直接解码，视频由 Media3 的数据源按区间读取。
#![allow(linker_messages)]

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};

use fsc_browse::{default_work_dir, Browser, BrowseSource, OpenedFile};
use fsc_core::{Error, FileSource, ReadAt};
use fsc_plugin::{Backend, Entry as RemoteEntry, ReadError};
use fsc_webdav::WebdavBackend;
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jint, jlong, jstring};
use jni::JNIEnv;
use serde::Serialize;

/// 列表里的一项：`key` 是传给 open/list 的逻辑 key，`name` 是解密后的原始名。
#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub key: String,
    pub name: String,
    /// `file` 或 `dir`。
    pub kind: &'static str,
    pub size: u64,
    pub mime: Option<String>,
}

#[derive(Serialize)]
struct Info {
    name: String,
    mime: Option<String>,
    size: u64,
}

/// 打开文件的信息快照（JNI/测试用）。
#[derive(Debug, Clone)]
pub struct FileInfo {
    pub name: String,
    pub mime: Option<String>,
    pub size: u64,
}

/// 网盘上的一个文件：按区间向内置的网盘模块要密文。
struct WebdavSource {
    backend: Arc<WebdavBackend>,
    path: String,
    size: u64,
    /// 退化后的本机密文：服务器不支持区间读取时整文件下载到这里。
    local: Mutex<Option<FileSource>>,
}

impl WebdavSource {
    fn new(backend: Arc<WebdavBackend>, path: &str, size: u64) -> Self {
        Self {
            backend,
            path: path.to_string(),
            size,
            local: Mutex::new(None),
        }
    }

    fn download_all(&self) -> Result<FileSource, String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "fsc-remote-{}-{nanos:x}.bin",
            std::process::id()
        ));
        let mut file =
            std::fs::File::create(&path).map_err(|e| format!("创建临时文件失败：{e}"))?;
        let downloaded = self.backend.read_all(&self.path, &mut |piece: &[u8]| {
            file.write_all(piece).map_err(|e| e.to_string())
        });
        drop(file);
        if let Err(e) = downloaded {
            // 中途失败：半截密文不能留。
            let _ = std::fs::remove_file(&path);
            return Err(e.to_string());
        }
        let src = FileSource::open(&path).map_err(|e| format!("打开临时文件失败：{e}"))?;
        // 打开后立刻删：即使进程被杀也不留密文文件。
        let _ = std::fs::remove_file(&path);
        Ok(src)
    }
}

impl ReadAt for WebdavSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> fsc_core::Result<()> {
        let io_error = |e: String| Error::Io(std::io::Error::other(e));
        let mut local = self.local.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(src) = local.as_ref() {
            return src.read_exact_at(offset, buf);
        }
        let mut done = 0usize;
        while done < buf.len() {
            let want = buf.len() - done;
            match self
                .backend
                .read_range(&self.path, offset + done as u64, want as u32)
            {
                Ok(data) => {
                    if data.is_empty() {
                        return Err(Error::UnexpectedEof);
                    }
                    if data.len() > want {
                        return Err(Error::Io(std::io::Error::other("网盘返回的数据超出请求")));
                    }
                    buf[done..done + data.len()].copy_from_slice(&data);
                    done += data.len();
                }
                Err(ReadError::NoRange) => {
                    // 服务器不支持区间读取：整文件下载到本机（密文），之后按本机文件读。
                    let src = self.download_all().map_err(io_error)?;
                    let result = src.read_exact_at(offset, buf);
                    *local = Some(src);
                    return result;
                }
                Err(e) => return Err(io_error(e.to_string())),
            }
        }
        Ok(())
    }
}

/// 安卓侧的数据源：编译进来的 WebDAV 模块，不起插件进程、不走命名管道。
struct BackendSource {
    backend: Arc<WebdavBackend>,
}

impl BrowseSource for BackendSource {
    fn list(&self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        self.backend.list(path)
    }

    fn stat(&self, path: &str) -> Result<RemoteEntry, String> {
        self.backend.stat(path)
    }

    fn open_read(&self, path: &str) -> Result<Box<dyn ReadAt>, String> {
        let size = self.backend.stat(path).map_err(|e| e.to_string())?.size;
        Ok(Box::new(WebdavSource::new(self.backend.clone(), path, size)))
    }
}

/// 一次网盘连接：v2 浏览引擎、已打开的逻辑文件与根密钥。
pub struct Session {
    browser: Browser,
    files: HashMap<i64, OpenedFile>,
    next_handle: i64,
}

impl Session {
    pub fn connect(url: &str, user: &str, pass: &str) -> Result<Self, String> {
        let mut backend = WebdavBackend::default();
        backend.connect(url, user, pass)?;
        let source: Arc<dyn BrowseSource> = Arc::new(BackendSource {
            backend: Arc::new(backend),
        });
        let browser = Browser::new(source, fsc_core::builtin_root_key(), &default_work_dir())?;
        // 只读端要求网盘上已有「云上时光」工作目录（由电脑端创建/上传）。
        browser.check_work_dir()?;
        Ok(Self {
            browser,
            files: HashMap::new(),
            next_handle: 1,
        })
    }

    /// 列目录：逻辑 key（`"/"` 表示工作目录根），返回解密后的原名与条目 key。
    pub fn list(&mut self, path: &str) -> Result<Vec<Item>, String> {
        let entries = self.browser.list(path)?;
        Ok(entries
            .into_iter()
            .map(|e| Item {
                key: e.key,
                name: e.name,
                kind: if e.is_dir { "dir" } else { "file" },
                size: e.size,
                mime: e.mime,
            })
            .collect())
    }

    /// 打开一个逻辑文件（支持多物理分片），返回句柄。
    pub fn open(&mut self, path: &str) -> Result<i64, String> {
        let file = self.browser.open(path)?;
        let handle = self.next_handle;
        self.next_handle += 1;
        self.files.insert(handle, file);
        Ok(handle)
    }

    /// 读明文区间：跨物理分片/容器块时按需解密，同一块第二次读起直接取缓存。
    pub fn read(&self, handle: i64, offset: u64, buf: &mut [u8]) -> Result<usize, String> {
        let file = self.files.get(&handle).ok_or("文件已关闭")?;
        file.read_plain_at(offset, buf)
    }

    pub fn close(&mut self, handle: i64) {
        self.files.remove(&handle);
    }

    pub fn info(&self, handle: i64) -> Option<FileInfo> {
        self.files.get(&handle).map(|f| FileInfo {
            name: f.name.clone(),
            mime: f.mime.clone(),
            size: f.size,
        })
    }
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

/// JNI 边界：Rust 的 panic 不能穿过 C 的调用栈，拦下来变成错误返回。
fn guarded<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err("内部错误".to_string()))
}

fn with_session<T>(f: impl FnOnce(&mut Session) -> Result<T, String>) -> Result<T, String> {
    let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_mut() {
        Some(session) => f(session),
        None => Err("还没有连接网盘".to_string()),
    }
}

fn to_jstring(env: &JNIEnv, text: &str) -> jstring {
    env.new_string(text)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn read_string(env: &mut JNIEnv, text: &JString) -> Result<String, String> {
    env.get_string(text)
        .map(|s| s.into())
        .map_err(|e| e.to_string())
}

/// 连接网盘。成功返回空串，失败返回错误文字。
#[no_mangle]
pub extern "system" fn Java_com_fsc_android_Native_connect<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    url: JString<'local>,
    user: JString<'local>,
    pass: JString<'local>,
) -> jstring {
    let mut env = env;
    let result = guarded(|| {
        let url = read_string(&mut env, &url)?;
        let user = read_string(&mut env, &user)?;
        let pass = read_string(&mut env, &pass)?;
        let session = Session::connect(&url, &user, &pass)?;
        *SESSION.lock().unwrap_or_else(|e| e.into_inner()) = Some(session);
        Ok(String::new())
    });
    to_jstring(&env, &result.unwrap_or_else(|e| e))
}

/// 列目录，返回 JSON 数组；出错时返回错误文字（不是 JSON）。
#[no_mangle]
pub extern "system" fn Java_com_fsc_android_Native_list<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    path: JString<'local>,
) -> jstring {
    let mut env = env;
    let result = guarded(|| {
        let path = read_string(&mut env, &path)?;
        let items = with_session(|s| s.list(&path))?;
        serde_json::to_string(&items).map_err(|e| e.to_string())
    });
    to_jstring(&env, &result.unwrap_or_else(|e| e))
}

/// 打开一个文件，返回句柄；失败返回 -1。
#[no_mangle]
pub extern "system" fn Java_com_fsc_android_Native_open<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    path: JString<'local>,
) -> jlong {
    guarded(|| {
        let mut env = env;
        let path = read_string(&mut env, &path)?;
        with_session(|s| s.open(&path))
    })
    .unwrap_or(-1)
}

/// 句柄对应的原始信息（JSON：name、mime、size）；句柄无效返回空串。
#[no_mangle]
pub extern "system" fn Java_com_fsc_android_Native_info<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jstring {
    let text = guarded(|| {
        with_session(|s| {
            let meta = s.info(handle).ok_or("文件已关闭")?;
            serde_json::to_string(&Info {
                name: meta.name,
                mime: meta.mime,
                size: meta.size,
            })
            .map_err(|e| e.to_string())
        })
    })
    .unwrap_or_default();
    to_jstring(&env, &text)
}

/// 读明文区间到 `buf[off..off+len]`，返回读到的字节数；出错返回 -1。
#[no_mangle]
pub extern "system" fn Java_com_fsc_android_Native_read<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    offset: jlong,
    buf: JByteArray<'local>,
    off: jint,
    len: jint,
) -> jint {
    if len <= 0 || offset < 0 {
        return 0;
    }
    guarded(|| {
        let mut plain = vec![0u8; len as usize];
        let n = with_session(|s| s.read(handle, offset as u64, &mut plain))?;
        // JNI 的字节数组是 i8。
        let bytes: &[i8] = unsafe { std::slice::from_raw_parts(plain.as_ptr() as *const i8, n) };
        env.set_byte_array_region(&buf, off, bytes)
            .map_err(|e| e.to_string())?;
        Ok(n as jint)
    })
    .unwrap_or(-1)
}

#[no_mangle]
pub extern "system" fn Java_com_fsc_android_Native_close<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    let _ = guarded(|| {
        with_session(|s| {
            s.close(handle);
            Ok(())
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsc_browse::{encode_index, join_path, IndexEntry, IndexFile, INDEX_NAME, INDEX_VERSION};
    use fsc_core::{encrypt_stream, random_name, EntryKind, EncryptOptions, RootKey, DEFAULT_CHUNK_SIZE};

    #[path = "../../../webdav/tests/common/mod.rs"]
    mod common;

    use common::{Server, Store};

    const WORK: &str = "/云上时光";

    /// 把一个明文片段加密成一个 v2 容器字节（不含元数据；名称/分片只在 .fscindex 里）。
    fn container(root: &RootKey, data: &[u8]) -> Vec<u8> {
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

    /// 往虚拟网盘目录写入一个逻辑文件（按 `part_bytes` 拆成多个物理分片），返回索引条目。
    fn store_file(
        store: &mut Store,
        dir: &str,
        name: &str,
        data: &[u8],
        part_bytes: usize,
        root: &RootKey,
    ) -> IndexEntry {
        let mut parts = Vec::new();
        let chunks: Vec<&[u8]> = data.chunks(part_bytes.max(1)).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let pname = format!("{}-{i}", random_name());
            store.put(&join_path(dir, &pname), &container(root, chunk));
            parts.push(pname);
        }
        IndexEntry {
            name: name.to_string(),
            kind: EntryKind::File,
            phys: String::new(),
            parts,
            size: data.len() as u64,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        }
    }

    fn write_index(store: &mut Store, dir: &str, entries: Vec<IndexEntry>, root: &RootKey) {
        store.mkdir(dir);
        let idx = IndexFile {
            version: INDEX_VERSION,
            entries,
        };
        store.put(
            &join_path(dir, INDEX_NAME),
            &encode_index(&idx, root).unwrap(),
        );
    }

    /// 初始化的 v2 假网盘：工作目录 `/云上时光` 下有
    /// - 文件「视频.mp4」（3MiB+123，拆成 2 个物理分片）
    /// - 文件「说明.txt」（hello）
    /// - 目录「照片」（物理名 dirphys，里面有一个文件「风景.jpg」）
    fn seeded(ignore_range: bool) -> (Server, RootKey) {
        let root = fsc_core::builtin_root_key();
        let mut store = Store::new();
        store.mkdir(WORK);
        let dir_phys = "dirphys0001";
        store.mkdir(&join_path(WORK, dir_phys));

        let video: Vec<u8> = vec![7u8; 3 * 1024 * 1024 + 123];
        let txt = b"hello";
        let photo = b"jpeg-bytes";
        let video_entry = store_file(&mut store, WORK, "视频.mp4", &video, 1024 * 1024 + 37, &root);
        let txt_entry = store_file(&mut store, WORK, "说明.txt", txt, 1024 * 1024, &root);
        let dir_entry = IndexEntry {
            name: "照片".to_string(),
            kind: EntryKind::Dir,
            phys: dir_phys.to_string(),
            parts: Vec::new(),
            size: 0,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        };
        let photo_entry = store_file(
            &mut store,
            &join_path(WORK, dir_phys),
            "风景.jpg",
            photo,
            1024 * 1024,
            &root,
        );
        write_index(&mut store, WORK, vec![dir_entry, txt_entry, video_entry], &root);
        write_index(
            &mut store,
            &join_path(WORK, dir_phys),
            vec![photo_entry],
            &root,
        );
        if ignore_range {
            store.ignore_range = true;
        }
        let server = Server::start(store);
        (server, root)
    }

    fn item<'a>(items: &'a [Item], name: &str) -> &'a Item {
        items
            .iter()
            .find(|i| i.name == name)
            .unwrap_or_else(|| panic!("列表里没有 {name}：{:?}", items.iter().map(|i| &i.name).collect::<Vec<_>>()))
    }

    #[test]
    fn lists_v2_index_and_reads_multipart_plaintext() {
        let (server, _root) = seeded(false);
        let mut session = Session::connect(&server.url, "", "").unwrap();
        let items = session.list("/").unwrap();
        assert_eq!(items.len(), 3);
        // 目录在前
        assert_eq!(items[0].name, "照片");
        assert_eq!(items[0].kind, "dir");
        assert_eq!(item(&items, "视频.mp4").kind, "file");
        assert_eq!(item(&items, "视频.mp4").size, (3 * 1024 * 1024 + 123) as u64);
        assert_eq!(item(&items, "说明.txt").key.starts_with(WORK), true);

        // 多物理分片逻辑文件：整文件读取跨分片
        let video_key = item(&items, "视频.mp4").key.clone();
        let handle = session.open(&video_key).unwrap();
        let info = session.info(handle).unwrap();
        assert_eq!(info.name, "视频.mp4");
        assert_eq!(info.size, (3 * 1024 * 1024 + 123) as u64);
        let size = info.size as usize;
        let mut plain = vec![0u8; size];
        let mut done = 0;
        while done < size {
            let n = session.read(handle, done as u64, &mut plain[done..]).unwrap();
            assert!(n > 0);
            done += n;
        }
        assert_eq!(plain, vec![7u8; size]);
        // 读过的块再读：直接取缓存。
        let mut again = vec![0u8; 100];
        assert_eq!(session.read(handle, 0, &mut again).unwrap(), 100);
        assert_eq!(again, vec![7u8; 100]);
        session.close(handle);
        assert!(session.read(handle, 0, &mut again).is_err());

        // 小文件
        let h2 = session.open(&item(&items, "说明.txt").key).unwrap();
        let mut small = vec![0u8; 5];
        assert_eq!(session.read(h2, 0, &mut small).unwrap(), 5);
        assert_eq!(&small, b"hello");
        session.close(h2);
    }

    #[test]
    fn list_always_refreshes_from_latest_index() {
        let (server, root) = seeded(false);
        let mut session = Session::connect(&server.url, "", "").unwrap();
        let first = session.list("/").unwrap();
        assert_eq!(item(&first, "说明.txt").size, 5);

        // 模拟电脑端更新了同一目录的 .fscindex（重命名/替换同名文件）：重新列目录应直接读到新索引。
        let mut store = server.store.lock().unwrap();
        let video: Vec<u8> = vec![7u8; 3 * 1024 * 1024 + 123];
        let video_entry = store_file(&mut store, WORK, "视频.mp4", &video, 1024 * 1024 + 37, &root);
        let dir_entry = IndexEntry {
            name: "照片".to_string(),
            kind: EntryKind::Dir,
            phys: "dirphys0001".to_string(),
            parts: Vec::new(),
            size: 0,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        };
        let txt_entry = store_file(&mut store, WORK, "说明2.txt", b"world", 1024 * 1024, &root);
        write_index(&mut store, WORK, vec![dir_entry, txt_entry, video_entry], &root);
        drop(store);

        let second = session.list("/").unwrap();
        assert!(second.iter().any(|i| i.name == "说明2.txt"));
        assert!(!second.iter().any(|i| i.name == "说明.txt"));
    }

    #[test]
    fn falls_back_to_whole_file_when_range_unsupported() {
        let (server, _root) = seeded(true);
        let mut session = Session::connect(&server.url, "", "").unwrap();
        let items = session.list("/").unwrap();
        let handle = session.open(&item(&items, "视频.mp4").key).unwrap();
        let size = session.info(handle).unwrap().size as usize;
        // 非零偏移：服务器忽略 Range，触发整文件下载。
        let mut middle = vec![0u8; 2 * 1024 * 1024 + 5];
        assert_eq!(
            session.read(handle, 1_000_000, &mut middle).unwrap(),
            middle.len()
        );
        assert_eq!(middle, vec![7u8; middle.len()]);
        let mut tail = vec![0u8; 100];
        session
            .read(handle, size as u64 - 100, &mut tail)
            .unwrap();
        assert_eq!(tail, vec![7u8; 100]);
        session.close(handle);

        let leftovers: Vec<_> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(&format!("fsc-remote-{}-", std::process::id()))
            })
            .collect();
        assert!(leftovers.is_empty(), "临时文件没删干净：{leftovers:?}");
    }

    #[test]
    fn lists_nested_directory_with_original_names() {
        let (server, _root) = seeded(false);
        let mut session = Session::connect(&server.url, "", "").unwrap();
        let items = session.list("/").unwrap();
        let photos = item(&items, "照片");
        assert_eq!(photos.kind, "dir");
        let inner = session.list(&photos.key).unwrap();
        assert_eq!(inner.len(), 1);
        assert_eq!(inner[0].name, "风景.jpg");
        assert_eq!(inner[0].kind, "file");
        assert_eq!(inner[0].size, 10);
        // 目录不能按文件打开
        assert!(session.open(&photos.key).is_err());
    }
}
