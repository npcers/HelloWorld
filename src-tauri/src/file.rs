//! 逻辑文件读取：一个逻辑文件可以由多个物理分片（各自是独立的 v2 加密容器）组成，
//! 这里把分片串成一个可按区间读取的明文流，供预览、缩略图、视频流和导出共用。

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};

use fsc_core::{Container, EncryptOptions, FileSource, ReadAt, RootKey};
use fsc_plugin::Plugin;

use crate::index::IndexEntry;

#[derive(Clone)]
pub enum FileLoc {
    Local { parent: PathBuf, entry: IndexEntry },
    Remote { plugin: Arc<Plugin>, parent: String, entry: IndexEntry },
}

struct PartReader {
    src: Arc<dyn ReadAt>,
    container: Container,
    /// 这一分片在逻辑明文里的起始偏移
    offset: u64,
    /// 这一分片的明文长度
    size: u64,
}

pub struct OpenedFile {
    parts: Vec<PartReader>,
    size: u64,
}

impl FileLoc {
    pub fn entry(&self) -> &IndexEntry {
        match self {
            FileLoc::Local { entry, .. } | FileLoc::Remote { entry, .. } => entry,
        }
    }

    /// 打开逻辑文件的所有物理分片，校验分片明文大小之和与索引记录一致。
    pub fn open(&self, root: &RootKey) -> Result<OpenedFile, String> {
        let entry = self.entry();
        if entry.parts.is_empty() {
            return Err("条目没有物理分片".to_string());
        }
        // 远端多分片文件：打开前批量预热全部分片的直链（支持的渠道一次请求取多个直链，
        // 避免每个分片各发一次元数据请求；不支持的渠道/单片文件为空实现/无额外开销）。
        if let FileLoc::Remote { plugin, parent, .. } = self {
            let base = entry.physical_base(parent);
            let paths: Vec<String> = entry
                .parts
                .iter()
                .map(|part| crate::remote::join(base, part))
                .collect();
            let _ = plugin.prefetch_links(&paths);
        }
        let mut parts = Vec::with_capacity(entry.parts.len());
        let mut offset = 0u64;
        for part in &entry.parts {
            let src: Arc<dyn ReadAt> = match self {
                FileLoc::Local { parent, .. } => Arc::new(
                    FileSource::open(&parent.join(part))
                        .map_err(|e| format!("打开分片失败（{part}）：{e}"))?,
                ),
                FileLoc::Remote { plugin, parent, .. } => {
                    // 移动过的条目物理分片留在 phys_base 指向的原物理目录里。
                    let base = entry.physical_base(parent);
                    let path = crate::remote::join(base, part);
                    Arc::new(plugin.open_read(&path)?)
                }
            };
            let container = Container::open(&*src, root)
                .map_err(|e| format!("打开分片失败（{part}）：{e}"))?;
            let size = container.plaintext_size();
            parts.push(PartReader {
                src,
                container,
                offset,
                size,
            });
            offset += size;
        }
        if offset != entry.size {
            return Err(format!(
                "分片总大小（{offset}）与索引记录（{}）不一致",
                entry.size
            ));
        }
        Ok(OpenedFile { parts, size: offset })
    }
}

impl OpenedFile {
    /// 直接按本机物理分片打开（测试用）。
    #[cfg(test)]
    pub fn open_local_parts(parts: &[std::path::PathBuf], root: &RootKey) -> Result<Self, String> {
        let mut readers = Vec::with_capacity(parts.len());
        let mut offset = 0u64;
        for path in parts {
            let src: Arc<dyn ReadAt> =
                Arc::new(FileSource::open(path).map_err(|e| format!("打开分片失败：{e}"))?);
            let container = Container::open(&*src, root).map_err(|e| e.to_string())?;
            let size = container.plaintext_size();
            readers.push(PartReader {
                src,
                container,
                offset,
                size,
            });
            offset += size;
        }
        Ok(Self {
            parts: readers,
            size: offset,
        })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// 读取逻辑明文区间，跨物理分片时自动切分。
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
                .find(|p| pos >= p.offset && pos < p.offset + p.size)
            else {
                break;
            };
            let local = pos - part.offset;
            let remain = (part.offset + part.size - pos) as usize;
            let take = remain.min(want - done);
            let n = part
                .container
                .read_plain_at(&*part.src, local, &mut buf[done..done + take])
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
                .decrypt_to(&*part.src, sink)
                .map_err(|e| e.to_string())?;
        }
        sink.flush().map_err(|e| e.to_string())?;
        Ok(written)
    }

    /// 多分片大文件并行解密：固定 2 个预取工作线程并行解密/拉取分片，按分片顺序写入 sink。
    /// 在途最多约 3 个分片的明文缓冲（默认 100MiB 分片时峰值约 300MiB），
    /// 用于单文件导出时把「重分片远端串行拉取」变成双路并行；单片文件直接走顺序路径。
    pub fn decrypt_to_parallel<W: Write>(&self, sink: &mut W) -> Result<u64, String> {
        let count = self.parts.len();
        if count <= 1 {
            return self.decrypt_to(sink);
        }
        const PREFETCH_WORKERS: usize = 2;
        let (tx, rx) = mpsc::sync_channel::<(usize, Result<Vec<u8>, String>)>(1);
        let next_index = AtomicUsize::new(0);
        let mut written = 0u64;
        let mut next_write = 0usize;
        let mut ready: BTreeMap<usize, Result<Vec<u8>, String>> = BTreeMap::new();
        let mut first_error: Option<String> = None;
        std::thread::scope(|scope| {
            for _ in 0..PREFETCH_WORKERS.min(count) {
                let tx = tx.clone();
                let next_index = &next_index;
                let parts = &self.parts;
                scope.spawn(move || loop {
                    let i = next_index.fetch_add(1, Ordering::Relaxed);
                    if i >= parts.len() {
                        break;
                    }
                    let part = &parts[i];
                    let mut buf = Vec::new();
                    let result = part
                        .container
                        .decrypt_to(&*part.src, &mut buf)
                        .map(|_| buf)
                        .map_err(|e| e.to_string());
                    if tx.send((i, result)).is_err() {
                        break;
                    }
                });
            }
            drop(tx);
            // 必须收完所有分片消息（即使已经有错误），否则工作线程会阻塞在 send 上无法结束。
            for _ in 0..count {
                let Ok((idx, result)) = rx.recv() else { break };
                ready.insert(idx, result);
                while let Some(result) = ready.remove(&next_write) {
                    if first_error.is_none() {
                        match result {
                            Ok(buf) => {
                                if let Err(e) = sink.write_all(&buf) {
                                    first_error = Some(format!("写入导出文件失败：{e}"));
                                } else {
                                    written += buf.len() as u64;
                                }
                            }
                            Err(e) => first_error = Some(e),
                        }
                    }
                    next_write += 1;
                }
            }
        });
        if let Some(e) = first_error {
            return Err(e);
        }
        if next_write != count {
            return Err("分片并行解密未收齐全部分片".to_string());
        }
        sink.flush().map_err(|e| e.to_string())?;
        Ok(written)
    }

    /// 读取开头最多 max 字节（文本预览用）；第二个布尔值表示是否被截断。
    pub fn read_prefix(&self, max: usize) -> Result<(Vec<u8>, bool), String> {
        let want = (self.size.min(max as u64)) as usize;
        let mut buf = vec![0u8; want];
        if want > 0 {
            self.read_plain_at(0, &mut buf)?;
        }
        Ok((buf, self.size > max as u64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsc_core::{encrypt_stream, EncryptOptions, DEFAULT_CHUNK_SIZE};

    fn temp_file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fsc-file-{tag}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    /// 多分片文件：顺序解密与分片级并行解密结果一致（乱序完成也按分片顺序写入）。
    #[test]
    fn parallel_part_decrypt_matches_sequential_order() {
        let dir = temp_file("parallel");
        let root = RootKey::from_bytes([77u8; 32]);
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        let sizes = [180_000usize, 40_000, 260_000, 12_345, 95_000];
        let mut paths = Vec::new();
        let mut expected = Vec::new();
        for (i, &size) in sizes.iter().enumerate() {
            let data: Vec<u8> = (0..size).map(|x| ((x * 7 + i * 13) % 251) as u8).collect();
            let path = dir.join(format!("part-{i}.bin"));
            let mut sink = std::fs::File::create(&path).unwrap();
            encrypt_stream(&mut &data[..], data.len() as u64, &root, &opts, &mut sink).unwrap();
            drop(sink);
            expected.extend_from_slice(&data);
            paths.push(path);
        }
        let file = OpenedFile::open_local_parts(&paths, &root).expect("打开多分片");
        assert_eq!(file.size(), expected.len() as u64);
        let mut seq_out = Vec::new();
        let seq_len = file.decrypt_to(&mut seq_out).unwrap();
        assert_eq!(seq_len, expected.len() as u64);
        assert_eq!(seq_out, expected);
        let mut par_out = Vec::new();
        let par_len = file.decrypt_to_parallel(&mut par_out).unwrap();
        assert_eq!(par_len, expected.len() as u64);
        assert_eq!(par_out, expected, "分片并行解密输出顺序/内容应与顺序一致");

        // 单片文件走顺序路径
        let single = OpenedFile::open_local_parts(&paths[..1], &root).unwrap();
        let mut one = Vec::new();
        assert_eq!(single.decrypt_to_parallel(&mut one).unwrap() as usize, sizes[0]);
        assert_eq!(one, &expected[..sizes[0]]);

        // 分片密文损坏（保留容器头，破坏数据区）：并行解密应返回错误而不是输出残缺成功
        let mut bad = std::fs::read(&paths[2]).unwrap();
        let pos = bad.len().saturating_sub(4);
        bad[pos] ^= 0xFF;
        std::fs::write(&paths[2], &bad).unwrap();
        let broken = OpenedFile::open_local_parts(&paths, &root).expect("容器头仍有效");
        let mut sink = Vec::new();
        assert!(broken.decrypt_to_parallel(&mut sink).is_err(), "分片损坏应报错");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ───────────────────────── 跨渠道搬运：按目标分片上限重新切分 ─────────────────────────

/// 打开源密文分片（读取头部得到明文长度与分块大小）。
pub(crate) fn open_part_container(src: &Arc<dyn ReadAt>, root: &RootKey) -> Result<Container, String> {
    Container::open(&**src, root).map_err(|e| format!("打开源密文分片失败：{e}"))
}

/// 把明文流按 `[pos, end)` 切片顺序读出，供 `encrypt_stream` 复用（不落盘明文）。
struct PartSliceReader<'a> {
    container: &'a Container,
    src: &'a dyn ReadAt,
    pos: u64,
    end: u64,
}
impl Read for PartSliceReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.end || buf.is_empty() {
            return Ok(0);
        }
        let want = ((self.end - self.pos) as usize).min(buf.len());
        let n = self
            .container
            .read_plain_at(self.src, self.pos, &mut buf[..want])
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        if n == 0 {
            return Err(std::io::Error::other("分片读取异常（返回 0 字节）"));
        }
        self.pos += n as u64;
        Ok(n)
    }
}

/// 源分片明文超过目标渠道分片上限时，流式解密并按 `limit_bytes` 明文切片重新加密成多个新容器，
/// 写到 `out_dir` 下的临时文件（返回 `(临时文件路径, 密文字节数)`）。
/// 新容器沿用源分片的 `chunk_size`，不改变逻辑文件大小/内容，只是把物理分片改小以适配目标渠道。
pub(crate) fn rechunk_container_to_files(
    src: Arc<dyn ReadAt>,
    container: &Container,
    out_dir: &Path,
    limit_bytes: u64,
    root: &RootKey,
) -> Result<Vec<(PathBuf, u64)>, String> {
    if limit_bytes == 0 {
        return Err("目标分片上限无效（0）".to_string());
    }
    let total = container.plaintext_size();
    if total == 0 {
        return Err("源分片为空，无法重分片".to_string());
    }
    let chunk_size = container.chunk_size();
    let opts = EncryptOptions { chunk_size };
    let mut created: Vec<(PathBuf, u64)> = Vec::new();
    let mut pos = 0u64;
    let mut seq = 0usize;
    while pos < total {
        let len = (total - pos).min(limit_bytes);
        let path = out_dir.join(format!(
            "rechunk-{}-{}-{}.part",
            std::process::id(),
            seq,
            fsc_core::random_name()
        ));
        let outcome = (|| -> Result<u64, String> {
            let mut file = std::fs::File::create(&path)
                .map_err(|e| format!("创建重分片临时文件失败：{e}"))?;
            let mut reader = PartSliceReader {
                container,
                src: &*src,
                pos,
                end: pos + len,
            };
            let stats = fsc_core::encrypt_stream(&mut reader, len, root, &opts, &mut file)
                .map_err(|e| format!("重分片加密失败：{e}"))?;
            file.flush().map_err(|e| format!("写入重分片失败：{e}"))?;
            let written = file.metadata().map(|m| m.len()).unwrap_or(0);
            if written != stats.total_len {
                return Err(format!(
                    "重分片大小校验失败：期望 {} 实际 {written}",
                    stats.total_len
                ));
            }
            Ok(written)
        })();
        match outcome {
            Ok(size) => created.push((path, size)),
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                for (p, _) in &created {
                    let _ = std::fs::remove_file(p);
                }
                return Err(e);
            }
        }
        pos += len;
        seq += 1;
    }
    Ok(created)
}

/// 打开一个本机密文分片文件为 `Arc<dyn ReadAt>`（供重分片/测试使用）。
pub(crate) fn open_local_part_source(path: &Path) -> Result<Arc<dyn ReadAt>, String> {
    let src = FileSource::open(path).map_err(|e| format!("打开本机分片失败：{e}"))?;
    Ok(Arc::new(src))
}
