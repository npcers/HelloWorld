mod common;

use common::*;
use fsc_core::*;

fn opts() -> EncryptOptions {
    EncryptOptions {
        chunk_size: CHUNK,
    }
}

fn roundtrip(data: &[u8], opts: &EncryptOptions) {
    let blob = seal_with(data, "样本.dat", opts);
    // 格式 v2：无元数据块、不填充，密文总长 = 头 + 明文 + 每块 16B 认证标签。
    assert_eq!(
        blob.len() as u64,
        sealed_len(data.len() as u64, opts.chunk_size)
    );
    let (c, src) = open(blob);
    assert_eq!(c.plaintext_size(), data.len() as u64);
    let mut out = Vec::new();
    assert_eq!(c.decrypt_to(&src, &mut out).unwrap(), data.len() as u64);
    assert_eq!(out, data);
}

#[test]
fn empty_file() {
    roundtrip(b"", &opts());
}

#[test]
fn single_byte() {
    roundtrip(b"x", &opts());
}

#[test]
fn chunk_boundary_minus_one() {
    roundtrip(&vec![7u8; CHUNK as usize - 1], &opts());
}

#[test]
fn chunk_boundary_exact() {
    roundtrip(&vec![7u8; CHUNK as usize], &opts());
}

#[test]
fn chunk_boundary_plus_one() {
    roundtrip(&vec![7u8; CHUNK as usize + 1], &opts());
}

#[test]
fn multi_chunk_random() {
    roundtrip(&random_bytes(300_000), &opts());
}

#[test]
fn default_chunk_size() {
    roundtrip(&random_bytes(3 * 1024 * 1024 + 17), &EncryptOptions::default());
}

#[test]
fn empty_file_has_header_only() {
    let (c, _) = open(seal_with(b"", "empty.bin", &opts()));
    assert_eq!(c.chunk_count(), 0);
    assert_eq!(c.total_len(), DATA_OFFSET);
}

#[test]
fn read_plain_at_matches_original() {
    let data = random_bytes(50_000);
    let (c, src) = open(seal(&data, "r.bin"));
    let cases = [
        (0u64, 9_000usize),
        (4_095, 2),
        (4_096, 1),
        (4_097, 8_000),
        (49_990, 10),
        (50_000, 5),
        (12_345, 30_000),
    ];
    for (offset, len) in cases {
        let mut buf = vec![0u8; len];
        let n = c.read_plain_at(&src, offset, &mut buf).unwrap();
        let expect = if offset >= data.len() as u64 {
            0
        } else {
            len.min(data.len() - offset as usize)
        };
        assert_eq!(n, expect, "offset={offset} len={len}");
        assert_eq!(&buf[..n], &data[offset as usize..offset as usize + n]);
    }
}

#[test]
fn chunk_lengths() {
    let data = random_bytes(3 * CHUNK as usize + 100);
    let (c, src) = open(seal(&data, "c.bin"));
    assert_eq!(c.chunk_count(), 4);
    let mut buf = Vec::new();
    for i in 0..c.chunk_count() {
        let n = c.read_chunk(&src, i, &mut buf).unwrap();
        let expect = if i < 3 { CHUNK as usize } else { 100 };
        assert_eq!(n, expect);
        let start = i as usize * CHUNK as usize;
        assert_eq!(&buf[..], &data[start..start + n]);
    }
}

/// 记回源次数的数据源：用来确认同一个块只读一次。
struct CountingSource {
    data: Vec<u8>,
    reads: std::sync::atomic::AtomicUsize,
}

impl ReadAt for CountingSource {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> fsc_core::Result<()> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let start = offset as usize;
        buf.copy_from_slice(&self.data[start..start + buf.len()]);
        Ok(())
    }
}

#[test]
fn repeated_reads_in_one_chunk_hit_cache() {
    use std::sync::atomic::Ordering::Relaxed;
    let data = random_bytes(3 * CHUNK as usize);
    let src = CountingSource {
        data: seal(&data, "cache.bin"),
        reads: std::sync::atomic::AtomicUsize::new(0),
    };
    let c = Container::open(&src, &test_root()).unwrap();
    let after_open = src.reads.load(Relaxed);

    // 同一块里反复读：只回源一次。
    let mut buf = vec![0u8; 500];
    for offset in [0u64, 10, 1_000, CHUNK as u64 - 500] {
        c.read_plain_at(&src, offset, &mut buf).unwrap();
        assert_eq!(buf, data[offset as usize..offset as usize + 500]);
    }
    assert_eq!(src.reads.load(Relaxed), after_open + 1);

    // 换一块：再回源一次；回到第一块：不再回源。
    c.read_plain_at(&src, CHUNK as u64 + 5, &mut buf).unwrap();
    assert_eq!(buf, data[CHUNK as usize + 5..CHUNK as usize + 505]);
    assert_eq!(src.reads.load(Relaxed), after_open + 2);
    c.read_plain_at(&src, 0, &mut buf).unwrap();
    assert_eq!(src.reads.load(Relaxed), after_open + 2);
}

#[test]
fn total_len_matches_blob() {
    let data = random_bytes(10_000);
    let blob = seal(&data, "t.bin");
    let (c, _) = open(blob.clone());
    assert_eq!(c.total_len(), blob.len() as u64);
    assert_eq!(
        c.total_len(),
        DATA_OFFSET + data.len() as u64 + c.chunk_count() * TAG_LEN as u64
    );
}
