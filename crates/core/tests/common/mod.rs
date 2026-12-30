#![allow(dead_code)]

use fsc_core::{encrypt_stream, Container, EncryptOptions, MemSource, RootKey};

pub const CHUNK: u32 = 4096;

pub fn test_root() -> RootKey {
    RootKey::from_bytes([0x42; 32])
}

/// 格式 v2：容器不再带文件元数据块（名字等由目录级 `.fscindex` 维护），只加密明文字节流。
pub fn seal_with(data: &[u8], _name: &str, opts: &EncryptOptions) -> Vec<u8> {
    let mut src = std::io::Cursor::new(data);
    let mut out = Vec::new();
    encrypt_stream(&mut src, data.len() as u64, &test_root(), opts, &mut out).unwrap();
    out
}

pub fn seal(data: &[u8], name: &str) -> Vec<u8> {
    seal_with(
        data,
        name,
        &EncryptOptions {
            chunk_size: CHUNK,
        },
    )
}

pub fn open(blob: Vec<u8>) -> (Container, MemSource) {
    let src = MemSource::new(blob);
    let container = Container::open(&src, &test_root()).unwrap();
    (container, src)
}

pub fn random_bytes(len: usize) -> Vec<u8> {
    use rand::RngCore;
    let mut v = vec![0u8; len];
    rand::thread_rng().fill_bytes(&mut v);
    v
}
