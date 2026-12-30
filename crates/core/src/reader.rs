use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::crypto::{chunk_aad, chunk_nonce, open_in_place};
use crate::error::{Error, Result};
use crate::format::{
    Header, DATA_OFFSET, FIXED_LEN, HEADER_LEN, TAG_LEN, WRAPPED_DEK_LEN,
};
use crate::io::{FileSource, ReadAt};
use crate::key::{unwrap_dek, wrap_dek, DataKey, RootKey};
use crate::writer::chunk_count_of;

/// 明文块缓存的字节上限：超过它的块不进缓存（64 MiB 块就属于这种）。
const CACHE_BUDGET: usize = 32 * 1024 * 1024;

/// 最近用到的明文块：队尾最新，队首最久没用。播放器在同一个块里反复读时不必再回源，
/// 网盘上同一块只拉一次。缓存存 `Arc`，命中时只复制调用方实际要的那一小段，不整块克隆。
struct ChunkCache {
    chunks: VecDeque<(u64, Arc<Vec<u8>>)>,
    bytes: usize,
}

impl ChunkCache {
    fn get(&mut self, index: u64) -> Option<Arc<Vec<u8>>> {
        let pos = self.chunks.iter().position(|(i, _)| *i == index)?;
        let entry = self.chunks.remove(pos)?;
        let hit = entry.1.clone();
        self.chunks.push_back(entry);
        Some(hit)
    }

    fn put(&mut self, index: u64, plain: Arc<Vec<u8>>) {
        if plain.len() > CACHE_BUDGET {
            return;
        }
        if let Some(pos) = self.chunks.iter().position(|(i, _)| *i == index) {
            if let Some((_, old)) = self.chunks.remove(pos) {
                self.bytes -= old.len();
            }
        }
        self.bytes += plain.len();
        self.chunks.push_back((index, plain));
        while self.bytes > CACHE_BUDGET {
            let Some((_, old)) = self.chunks.pop_front() else {
                break;
            };
            self.bytes -= old.len();
        }
    }
}

/// 已打开的容器（v2）：只持有头部、文件密钥与明文总长度，不预读数据块。
pub struct Container {
    header: Header,
    fixed: [u8; FIXED_LEN],
    dek: DataKey,
    plain_size: u64,
    cache: Mutex<ChunkCache>,
}

impl Container {
    /// 读取头部并解出文件密钥；明文大小由文件总长度与块数推出（格式 v2 不填充、无元数据块）。
    pub fn open<S: ReadAt + ?Sized>(src: &S, root: &RootKey) -> Result<Self> {
        let mut head = [0u8; HEADER_LEN];
        src.read_exact_at(0, &mut head).map_err(|e| match e {
            Error::UnexpectedEof => Error::Auth("truncated header"),
            other => other,
        })?;
        let fixed: [u8; FIXED_LEN] = head[..FIXED_LEN].try_into().expect("固定长度");
        let header = Header::decode(&fixed)?;
        let dek = unwrap_dek(root, &fixed, &head[FIXED_LEN..HEADER_LEN])?;

        let total = src.size();
        if total < DATA_OFFSET {
            return Err(Error::Auth("truncated"));
        }
        let cipher_data = total - DATA_OFFSET;
        let tags = header
            .chunk_count
            .checked_mul(TAG_LEN as u64)
            .ok_or(Error::Format("chunk count"))?;
        let plain_size = cipher_data
            .checked_sub(tags)
            .ok_or(Error::Auth("truncated chunks"))?;
        if header.chunk_count != chunk_count_of(plain_size, header.chunk_size) {
            return Err(Error::Auth("chunk count"));
        }
        Ok(Self {
            header,
            fixed,
            dek,
            plain_size,
            cache: Mutex::new(ChunkCache {
                chunks: VecDeque::new(),
                bytes: 0,
            }),
        })
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn chunk_size(&self) -> u32 {
        self.header.chunk_size
    }

    pub fn chunk_count(&self) -> u64 {
        self.header.chunk_count
    }

    pub fn plaintext_size(&self) -> u64 {
        self.plain_size
    }

    pub fn total_len(&self) -> u64 {
        DATA_OFFSET + self.plain_size + self.header.chunk_count * TAG_LEN as u64
    }

    pub fn chunk_offset(&self, index: u64) -> u64 {
        DATA_OFFSET + index * (self.header.chunk_size as u64 + TAG_LEN as u64)
    }

    pub fn chunk_plain_len(&self, index: u64) -> usize {
        if index + 1 < self.header.chunk_count {
            self.header.chunk_size as usize
        } else {
            (self.plain_size - index * self.header.chunk_size as u64) as usize
        }
    }

    /// 从数据源读取并解密第 index 块（不经缓存），返回明文。
    fn read_chunk_plain<S: ReadAt + ?Sized>(&self, src: &S, index: u64) -> Result<Vec<u8>> {
        if index >= self.header.chunk_count {
            return Err(Error::Format("chunk index"));
        }
        let plain_len = self.chunk_plain_len(index);
        let mut buf = vec![0u8; plain_len + TAG_LEN];
        src.read_exact_at(self.chunk_offset(index), &mut buf)
            .map_err(|e| match e {
                Error::UnexpectedEof => Error::Auth("truncated chunk"),
                other => other,
            })?;
        let is_last = index + 1 == self.header.chunk_count;
        open_in_place(
            &self.dek.cipher(),
            &chunk_nonce(&self.header.salt, index),
            &chunk_aad(index, is_last),
            &mut buf,
        )?;
        buf.truncate(plain_len);
        Ok(buf)
    }

    /// 取第 index 块的明文：命中缓存直接返回共享引用，未命中才回源解密并放入缓存。
    fn chunk_plain<S: ReadAt + ?Sized>(&self, src: &S, index: u64) -> Result<Arc<Vec<u8>>> {
        if index >= self.header.chunk_count {
            return Err(Error::Format("chunk index"));
        }
        if let Some(hit) = self.cache.lock().unwrap().get(index) {
            return Ok(hit);
        }
        let plain = Arc::new(self.read_chunk_plain(src, index)?);
        self.cache.lock().unwrap().put(index, plain.clone());
        Ok(plain)
    }

    /// 解密第 index 块到 out，返回明文长度。同一个块第二次读起直接取缓存。
    pub fn read_chunk<S: ReadAt + ?Sized>(&self, src: &S, index: u64, out: &mut Vec<u8>) -> Result<usize> {
        let plain = self.chunk_plain(src, index)?;
        out.clear();
        out.extend_from_slice(&plain);
        Ok(plain.len())
    }

    /// 读取明文区间，跨块时按需解密；只复制请求范围内的字节；返回实际读到的字节数。
    pub fn read_plain_at<S: ReadAt + ?Sized>(&self, src: &S, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let size = self.plain_size;
        if offset >= size {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(size - offset) as usize;
        let chunk = self.header.chunk_size as u64;
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let index = pos / chunk;
            let within = (pos % chunk) as usize;
            let plain = self.chunk_plain(src, index)?;
            let take = plain.len().saturating_sub(within).min(want - done);
            if take == 0 {
                break;
            }
            buf[done..done + take].copy_from_slice(&plain[within..within + take]);
            done += take;
        }
        Ok(done)
    }

    /// 全量解密到 sink。顺序读不需要保留明文块，直接逐块解密不进缓存（省内存也省一次整块拷贝）。
    pub fn decrypt_to<S: ReadAt + ?Sized, W: Write>(&self, src: &S, sink: &mut W) -> Result<u64> {
        let mut left = self.plain_size;
        for i in 0..self.header.chunk_count {
            if left == 0 {
                break;
            }
            let plain = self.read_chunk_plain(src, i)?;
            let take = (plain.len() as u64).min(left) as usize;
            sink.write_all(&plain[..take])?;
            left -= take as u64;
        }
        if left != 0 {
            return Err(Error::Format("size mismatch"));
        }
        sink.flush()?;
        Ok(self.plain_size)
    }

    /// 换根密钥后的新头部：只有包裹密钥这一段变化，数据块原样保留。
    pub fn rewrapped_header(&self, new_root: &RootKey) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[..FIXED_LEN].copy_from_slice(&self.fixed);
        out[FIXED_LEN..].copy_from_slice(&wrap_dek(new_root, &self.dek, &self.fixed));
        out
    }
}

/// 本地文件原地换根密钥：只改写头部里包裹密钥的 60 字节。
pub fn rewrap_file_in_place(path: &Path, old_root: &RootKey, new_root: &RootKey) -> Result<()> {
    let src = FileSource::open(path)?;
    let container = Container::open(&src, old_root)?;
    let head = container.rewrapped_header(new_root);
    let old = {
        let mut buf = [0u8; WRAPPED_DEK_LEN];
        src.read_exact_at(FIXED_LEN as u64, &mut buf)?;
        buf
    };
    let mut file = OpenOptions::new().write(true).open(path)?;
    file.seek(SeekFrom::Start(FIXED_LEN as u64))?;
    file.write_all(&head[FIXED_LEN..])?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    match FileSource::open(path).and_then(|check| Container::open(&check, new_root).map(|_| ())) {
        Ok(()) => Ok(()),
        Err(e) => {
            if let Ok(mut file) = OpenOptions::new().write(true).open(path) {
                let _ = file.seek(SeekFrom::Start(FIXED_LEN as u64));
                let _ = file.write_all(&old);
                let _ = file.sync_all();
            }
            Err(Error::Auth(match e {
                Error::Auth(reason) => reason,
                _ => "rewrap verify",
            }))
        }
    }
}
