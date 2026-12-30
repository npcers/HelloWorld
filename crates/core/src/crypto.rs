use aes_gcm::aead::consts::U16;
use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce, Tag};

use crate::error::{Error, Result};
use crate::format::{NONCE_LEN, TAG_LEN};

/// 数据块 nonce = 文件盐前 4 字节 + 块序号（大端）：同一文件内不重复，且与位置绑定。
pub(crate) fn chunk_nonce(salt: &[u8; 16], index: u64) -> [u8; NONCE_LEN] {
    let mut n = [0u8; NONCE_LEN];
    n[..4].copy_from_slice(&salt[..4]);
    n[4..].copy_from_slice(&index.to_be_bytes());
    n
}

/// 数据块附加认证数据 = 块序号（小端）+ 是否末块：防重排、防截断。
pub(crate) fn chunk_aad(index: u64, is_last: bool) -> [u8; 9] {
    let mut a = [0u8; 9];
    a[..8].copy_from_slice(&index.to_le_bytes());
    a[8] = u8::from(is_last);
    a
}

pub(crate) fn cipher(key: &[u8; 32]) -> Aes256Gcm {
    Aes256Gcm::new_from_slice(key).expect("32 字节密钥")
}

/// 原地加密：进入时 buf 是明文，返回时变成 密文 + 认证标签。
pub(crate) fn seal_in_place(
    c: &Aes256Gcm,
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    buf: &mut Vec<u8>,
) -> Result<()> {
    let tag = c
        .encrypt_in_place_detached(Nonce::from_slice(nonce), aad, &mut buf[..])
        .map_err(|_| Error::Auth("seal"))?;
    buf.extend_from_slice(tag.as_slice());
    Ok(())
}

/// 原地解密：进入时 buf 是 密文 + 认证标签，成功后前 len-TAG_LEN 字节是明文。
pub(crate) fn open_in_place(
    c: &Aes256Gcm,
    nonce: &[u8],
    aad: &[u8],
    buf: &mut [u8],
) -> Result<()> {
    if nonce.len() != NONCE_LEN {
        return Err(Error::Format("nonce length"));
    }
    if buf.len() < TAG_LEN {
        return Err(Error::Format("block too short"));
    }
    let (ct, tag_bytes) = buf.split_at_mut(buf.len() - TAG_LEN);
    let tag: &Tag<U16> = Tag::from_slice(tag_bytes);
    c.decrypt_in_place_detached(Nonce::from_slice(nonce), aad, ct, tag)
        .map_err(|_| Error::Auth("block auth"))
}
