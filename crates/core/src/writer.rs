use std::io::{Read, Write};

use rand::RngCore;

use crate::crypto::{chunk_aad, chunk_nonce, seal_in_place};
use crate::error::{Error, Result};
use crate::format::{
    Header, DATA_OFFSET, DEFAULT_CHUNK_SIZE, FORMAT_VERSION, MAX_CHUNK_SIZE, MIN_CHUNK_SIZE,
    TAG_LEN,
};
use crate::key::{wrap_dek, DataKey, RootKey};

#[derive(Debug, Clone)]
pub struct EncryptOptions {
    pub chunk_size: u32,
}

impl Default for EncryptOptions {
    fn default() -> Self {
        Self {
            chunk_size: DEFAULT_CHUNK_SIZE,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct EncryptStats {
    pub chunk_count: u64,
    pub total_len: u64,
}

pub fn chunk_count_of(plain_len: u64, chunk_size: u32) -> u64 {
    if plain_len == 0 {
        0
    } else {
        (plain_len - 1) / chunk_size as u64 + 1
    }
}

/// 加密后的总长度（不填充）：头 108B + 明文长度 + 每块 16B 认证标签。
pub fn sealed_len(plain_len: u64, chunk_size: u32) -> u64 {
    DATA_OFFSET + plain_len + chunk_count_of(plain_len, chunk_size) * TAG_LEN as u64
}

/// 把 src 的 `plain_len` 字节加密写出到 sink；src 实际长度必须与声明一致。
pub fn encrypt_stream<R: Read, W: Write>(
    src: &mut R,
    plain_len: u64,
    root: &RootKey,
    opts: &EncryptOptions,
    sink: &mut W,
) -> Result<EncryptStats> {
    let chunk = opts.chunk_size;
    if !(MIN_CHUNK_SIZE..=MAX_CHUNK_SIZE).contains(&chunk) {
        return Err(Error::Format("chunk size"));
    }
    let chunk_count = chunk_count_of(plain_len, chunk);

    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let dek = DataKey::generate();
    let header = Header {
        version: FORMAT_VERSION,
        chunk_size: chunk,
        chunk_count,
        salt,
    };
    let fixed = header.encode();
    sink.write_all(&fixed)?;
    sink.write_all(&wrap_dek(root, &dek, &fixed))?;

    let mut buf: Vec<u8> = Vec::with_capacity(chunk as usize + TAG_LEN);
    let mut left = plain_len;
    for i in 0..chunk_count {
        let want = left.min(chunk as u64) as usize;
        buf.clear();
        buf.resize(want, 0);
        src.read_exact(&mut buf[..want])?;
        left -= want as u64;
        let is_last = i + 1 == chunk_count;
        seal_in_place(
            &dek.cipher(),
            &chunk_nonce(&salt, i),
            &chunk_aad(i, is_last),
            &mut buf,
        )?;
        sink.write_all(&buf)?;
    }

    let mut probe = [0u8; 1];
    if src.read(&mut probe)? != 0 {
        return Err(Error::Format("source longer than declared size"));
    }
    sink.flush()?;

    Ok(EncryptStats {
        chunk_count,
        total_len: sealed_len(plain_len, chunk),
    })
}
