//! 缩略图与预览图：按“文件 + 大小 + 修改时间”生成不透明 id；内存 LRU 缓存，
//! 通过自定义协议 thumb:// 按需把 JPEG 字节交给 WebView。

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::SystemTime;

use fsc_core::{open_blob, seal_blob, RootKey};
use image::imageops::FilterType;
use image::DynamicImage;

use crate::file::FileLoc;
use crate::ops::IMAGE_MAX_FILE;
use crate::settings;

/// 缩略图来源：逻辑文件的分片信息（本机/网盘统一由 FileLoc 描述）。
pub type ThumbSource = FileLoc;

pub const THUMB_W: u32 = 480;
pub const THUMB_H: u32 = 360;
pub const PREVIEW_MAX_EDGE: u32 = 4096;
const THUMB_CAP: usize = 384;
const PREVIEW_CAP: usize = 8;
/// 磁盘二级缓存（加密后的 JPEG/预览图）：上限 256 MiB，超限时按修改时间淘汰最旧的到 75%。
const DISK_CACHE_CAP: u64 = 256 * 1024 * 1024;
const DISK_PRUNE_EVERY: u64 = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ThumbMode {
    Thumb,
    Preview,
}

impl ThumbMode {
    fn key_prefix(self) -> &'static str {
        match self {
            ThumbMode::Thumb => "t",
            ThumbMode::Preview => "p",
        }
    }
}

pub fn id_for(path: &Path, size: u64, mtime: i64) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.to_string_lossy().hash(&mut hasher);
    size.hash(&mut hasher);
    mtime.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

struct Lru {
    map: HashMap<String, Arc<Vec<u8>>>,
    order: VecDeque<String>,
    cap: usize,
}

impl Lru {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            cap,
        }
    }

    fn get(&mut self, key: &str) -> Option<Arc<Vec<u8>>> {
        let value = self.map.get(key).cloned()?;
        if let Some(pos) = self.order.iter().position(|item| item == key) {
            if let Some(moved) = self.order.remove(pos) {
                self.order.push_back(moved);
            }
        }
        Some(value)
    }

    fn insert(&mut self, key: String, bytes: Arc<Vec<u8>>) {
        if self.map.contains_key(&key) {
            self.map.insert(key, bytes);
            return;
        }
        self.map.insert(key.clone(), bytes);
        self.order.push_back(key);
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }
}

struct Inner {
    /// 当前目录的媒体文件：id → 来源。
    registry: HashMap<String, ThumbSource>,
    thumbs: Lru,
    previews: Lru,
    /// 正在生成中的 key：避免同一张图被并发请求解码多次（后来者轮询等结果）。
    pending: HashSet<String>,
}

pub struct ThumbStore {
    inner: Mutex<Inner>,
    /// 磁盘二级缓存目录（存的是用根密钥加密后的图片字节，磁盘上不落明文缩略图）。
    cache_dir: Option<PathBuf>,
    disk_puts: AtomicU64,
}

impl Default for ThumbStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ThumbStore {
    pub fn new() -> Self {
        let dir = settings::data_dir().map(|d| d.join("thumb-cache"));
        Self::with_cache_dir(dir)
    }

    /// 指定磁盘缓存目录；None 表示只用内存缓存（测试可传临时目录）。
    pub fn with_cache_dir(cache_dir: Option<PathBuf>) -> Self {
        if let Some(dir) = &cache_dir {
            let _ = std::fs::create_dir_all(dir);
            prune_disk_cache(dir, DISK_CACHE_CAP);
        }
        Self {
            inner: Mutex::new(Inner {
                registry: HashMap::new(),
                thumbs: Lru::new(THUMB_CAP),
                previews: Lru::new(PREVIEW_CAP),
                pending: HashSet::new(),
            }),
            cache_dir,
            disk_puts: AtomicU64::new(0),
        }
    }

    /// 切换目录时换掉注册表（缓存按内容 id 命中，不丢）。
    pub fn reset_registry(&self) {
        self.inner.lock().unwrap().registry.clear();
    }

    pub fn register(&self, id: String, source: FileLoc) {
        self.inner.lock().unwrap().registry.insert(id, source);
    }

    fn lookup(&self, id: &str) -> Option<ThumbSource> {
        self.inner.lock().unwrap().registry.get(id).cloned()
    }

    /// 取图：命中缓存直接回；没有就解密解码生成，再放进 LRU。
    pub fn get_or_build(
        &self,
        id: &str,
        mode: ThumbMode,
        root: &RootKey,
    ) -> Result<Arc<Vec<u8>>, String> {
        let cache_key = format!("{}:{id}", mode.key_prefix());
        if let Some(hit) = self.cache_get(mode, &cache_key, root) {
            return Ok(hit);
        }
        let source = self.lookup(id).ok_or_else(|| "文件不在当前目录".to_string())?;
        // 同一张图正在生成：等它进缓存（最多 10 秒），避免并发解码。
        if !self.mark_pending(&cache_key) {
            for _ in 0..200 {
                std::thread::sleep(std::time::Duration::from_millis(50));
                if let Some(hit) = self.cache_get(mode, &cache_key, root) {
                    return Ok(hit);
                }
                if !self.is_pending(&cache_key) {
                    break;
                }
            }
        }
        let result = build_bytes(&source, mode, root);
        self.clear_pending(&cache_key);
        match result {
            Ok(bytes) => {
                let bytes = Arc::new(bytes);
                self.cache_put(mode, cache_key, bytes.clone(), root);
                Ok(bytes)
            }
            Err(e) => Err(e),
        }
    }

    fn mem_get(&self, mode: ThumbMode, key: &str) -> Option<Arc<Vec<u8>>> {
        let mut inner = self.inner.lock().unwrap();
        match mode {
            ThumbMode::Thumb => inner.thumbs.get(key),
            ThumbMode::Preview => inner.previews.get(key),
        }
    }

    fn mem_put(&self, mode: ThumbMode, key: String, bytes: Arc<Vec<u8>>) {
        let mut inner = self.inner.lock().unwrap();
        match mode {
            ThumbMode::Thumb => inner.thumbs.insert(key, bytes),
            ThumbMode::Preview => inner.previews.insert(key, bytes),
        }
    }

    fn disk_path(&self, key: &str) -> Option<PathBuf> {
        let dir = self.cache_dir.as_ref()?;
        let name = key.replace(':', "-");
        Some(dir.join(format!("{name}.fsc")))
    }

    /// 先查内存 LRU；未命中再查磁盘二级缓存（文件用根密钥加密存盘，读回时解密）。
    fn cache_get(&self, mode: ThumbMode, key: &str, root: &RootKey) -> Option<Arc<Vec<u8>>> {
        if let Some(hit) = self.mem_get(mode, key) {
            return Some(hit);
        }
        let path = self.disk_path(key)?;
        let raw = std::fs::read(&path).ok()?;
        let aad = format!("thumb-cache:{key}");
        let plain = match open_blob(root, aad.as_bytes(), &raw) {
            Ok(v) => v,
            Err(_) => {
                // 损坏或与当前根密钥不匹配的缓存文件直接清掉。
                let _ = std::fs::remove_file(&path);
                return None;
            }
        };
        let bytes = Arc::new(plain);
        self.mem_put(mode, key.to_string(), bytes.clone());
        Some(bytes)
    }

    fn cache_put(&self, mode: ThumbMode, key: String, bytes: Arc<Vec<u8>>, root: &RootKey) {
        self.mem_put(mode, key.clone(), bytes.clone());
        let Some(path) = self.disk_path(&key) else { return };
        let aad = format!("thumb-cache:{key}");
        let blob = seal_blob(root, aad.as_bytes(), &bytes);
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        if std::fs::write(&tmp, &blob).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::rename(&tmp, &path);
        }
        let n = self.disk_puts.fetch_add(1, Ordering::Relaxed) + 1;
        if n % DISK_PRUNE_EVERY == 0 {
            if let Some(dir) = &self.cache_dir {
                prune_disk_cache(dir, DISK_CACHE_CAP);
            }
        }
    }

    fn mark_pending(&self, key: &str) -> bool {
        self.inner.lock().unwrap().pending.insert(key.to_string())
    }

    fn is_pending(&self, key: &str) -> bool {
        self.inner.lock().unwrap().pending.contains(key)
    }

    fn clear_pending(&self, key: &str) {
        self.inner.lock().unwrap().pending.remove(key);
    }
}

/// 图片解码并发上限：每张图都要整张解密进内存再整图解码（上限 512MiB），
/// 不同 id 的大图若同时开工内存会线性叠加；这里最多同时解 2 张，其余排队等空位。
const DECODE_PARALLEL: usize = 2;

static DECODE_GATE: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();

struct DecodePermit;

impl DecodePermit {
    fn acquire() -> Self {
        let (lock, cv) = DECODE_GATE.get_or_init(|| (Mutex::new(0), Condvar::new()));
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= DECODE_PARALLEL {
            active = cv.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        DecodePermit
    }
}

impl Drop for DecodePermit {
    fn drop(&mut self) {
        if let Some((lock, cv)) = DECODE_GATE.get() {
            let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
            *active = active.saturating_sub(1);
            cv.notify_one();
        }
    }
}

/// 解密整张图片并解码；超过 512 MiB 不处理。支持多物理分片组成的逻辑文件。
fn load_image(source: &ThumbSource, root: &RootKey) -> Result<DynamicImage, String> {
    if source.entry().size > IMAGE_MAX_FILE {
        return Err(format!("图片太大（{} 字节）", source.entry().size));
    }
    let _permit = DecodePermit::acquire();
    let file = source.open(root)?;
    let mut plain = Vec::new();
    file.decrypt_to(&mut plain)?;
    image::load_from_memory(&plain).map_err(|e| format!("无法解码图片：{e}"))
}

/// 磁盘缓存超限时按修改时间从旧到新删除，直到占用降到上限的 75% 以下。
fn prune_disk_cache(dir: &Path, max_bytes: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total: u64 = 0;
    for ent in rd.flatten() {
        let path = ent.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if !name.ends_with(".fsc") && !name.contains(".tmp-") {
            continue;
        }
        let Ok(md) = ent.metadata() else { continue };
        if !md.is_file() {
            continue;
        }
        let modified = md.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        total = total.saturating_add(md.len());
        files.push((modified, md.len(), path));
    }
    if total <= max_bytes {
        return;
    }
    files.sort_by_key(|(t, _, _)| *t);
    let target = max_bytes / 4 * 3;
    for (_, len, path) in files {
        if total <= target {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

fn build_bytes(source: &ThumbSource, mode: ThumbMode, root: &RootKey) -> Result<Vec<u8>, String> {
    let img = load_image(source, root)?;
    let resized = match mode {
        ThumbMode::Thumb => img.resize(THUMB_W, THUMB_H, FilterType::CatmullRom),
        ThumbMode::Preview => {
            if img.width().max(img.height()) > PREVIEW_MAX_EDGE {
                img.resize(
                    PREVIEW_MAX_EDGE,
                    PREVIEW_MAX_EDGE,
                    FilterType::Triangle,
                )
            } else {
                img
            }
        }
    };
    let rgb = DynamicImage::ImageRgb8(resized.to_rgb8());
    let quality = match mode {
        ThumbMode::Thumb => 82u8,
        ThumbMode::Preview => 90u8,
    };
    let mut out = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut out);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, quality)
        .encode_image(&rgb)
        .map_err(|e| format!("编码预览失败：{e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::IndexEntry;
    use fsc_core::{encrypt_stream, EncryptOptions, EntryKind, DEFAULT_CHUNK_SIZE};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fsc-thumb-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 磁盘二级缓存：新会话（新 ThumbStore、源文件已不在）仍能命中磁盘缓存；
    /// 缓存文件在磁盘上是加密的（不是明文 JPEG 字节），且与内存返回字节一致。
    #[test]
    fn disk_cache_hit_survives_new_store_and_is_encrypted() {
        let base = temp_dir("disk");
        let cache_dir = base.join("cache");
        let src_path = base.join("secret.bin");
        // 构造一张真实 PNG 明文并加密成容器文件。
        let img = image::RgbImage::from_fn(96, 64, |x, y| {
            image::Rgb([(x * 2) as u8, (y * 3) as u8, 128])
        });
        let mut png = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let key = RootKey::from_bytes([55u8; 32]);
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        let mut sink = std::fs::File::create(&src_path).unwrap();
        encrypt_stream(&mut &png[..], png.len() as u64, &key, &opts, &mut sink).unwrap();
        drop(sink);

        let entry = IndexEntry {
            name: "photo.png".to_string(),
            kind: EntryKind::File,
            phys: String::new(),
            parts: vec!["secret.bin".to_string()],
            size: png.len() as u64,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        };
        let source = FileLoc::Local {
            parent: base.clone(),
            entry,
        };
        let id = id_for(Path::new("photo.png"), png.len() as u64, 1);

        let store = ThumbStore::with_cache_dir(Some(cache_dir.clone()));
        store.register(id.clone(), source.clone());
        let thumb = store.get_or_build(&id, ThumbMode::Thumb, &key).expect("生成缩略图");
        assert!(thumb.starts_with(&[0xFF, 0xD8]), "缩略图应是 JPEG");
        // 磁盘上应有一个加密缓存文件，内容不是明文 JPEG
        let files: Vec<PathBuf> = std::fs::read_dir(&cache_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(files.len(), 1, "应写出一个磁盘缓存文件：{files:?}");
        assert!(files[0].extension().and_then(|e| e.to_str()) == Some("fsc"));
        let raw = std::fs::read(&files[0]).unwrap();
        assert!(!raw.starts_with(&[0xFF, 0xD8]), "磁盘缓存不应是明文 JPEG");
        assert_ne!(raw, *thumb);
        drop(store);

        // 模拟重启/换会话：新 ThumbStore，同一缓存目录；源文件删除（强制只能走磁盘缓存）。
        std::fs::remove_file(&src_path).unwrap();
        let store2 = ThumbStore::with_cache_dir(Some(cache_dir.clone()));
        store2.register(id.clone(), source);
        let hit = store2
            .get_or_build(&id, ThumbMode::Thumb, &key)
            .expect("应从磁盘二级缓存命中");
        assert_eq!(*hit, *thumb, "磁盘缓存内容应与首次生成一致");
        // 用不同根密钥读同一缓存：解不开则视为未命中（不返回错数据）
        let wrong_key = RootKey::from_bytes([56u8; 32]);
        let store3 = ThumbStore::with_cache_dir(Some(cache_dir.clone()));
        store3.register(id, FileLoc::Local {
            parent: base.clone(),
            entry: IndexEntry {
                name: "photo.png".to_string(),
                kind: EntryKind::File,
                phys: String::new(),
                parts: vec!["secret.bin".to_string()],
                size: png.len() as u64,
                mtime: 1,
                mime: None,
                phys_base: None,
                dir_size: None,
            },
        });
        assert!(store3.get_or_build(&id_for(Path::new("photo.png"), png.len() as u64, 1), ThumbMode::Thumb, &wrong_key).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
