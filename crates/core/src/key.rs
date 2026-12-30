use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use rand::RngCore;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::crypto;
use crate::error::{Error, Result};
use crate::format::{FIXED_LEN, NONCE_LEN, WRAPPED_DEK_LEN};

/// 根密钥：内置在软件里，用于包裹每个文件的数据密钥。
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct RootKey {
    bytes: [u8; 32],
}

/// 单个文件的数据密钥。
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct DataKey {
    bytes: [u8; 32],
}

impl RootKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self { bytes }
    }

    pub fn generate() -> Self {
        Self { bytes: random_key() }
    }

    /// 复制一份给后台线程用：副本同样是密钥，用完随 `Drop` 清零。
    pub fn duplicate(&self) -> Self {
        Self {
            bytes: self.bytes,
        }
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    pub(crate) fn cipher(&self) -> Aes256Gcm {
        crypto::cipher(&self.bytes)
    }
}

impl DataKey {
    pub fn generate() -> Self {
        Self { bytes: random_key() }
    }

    pub(crate) fn cipher(&self) -> Aes256Gcm {
        crypto::cipher(&self.bytes)
    }
}

fn random_key() -> [u8; 32] {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    b
}

/// 用根密钥包裹数据密钥，输出 nonce + 密文 + 认证标签。
pub fn wrap_dek(root: &RootKey, dek: &DataKey, aad: &[u8; FIXED_LEN]) -> [u8; WRAPPED_DEK_LEN] {
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = root
        .cipher()
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: &dek.bytes, aad })
        .expect("32 字节明文不会失败");
    let mut out = [0u8; WRAPPED_DEK_LEN];
    out[..NONCE_LEN].copy_from_slice(&nonce);
    out[NONCE_LEN..].copy_from_slice(&ct);
    out
}

pub fn unwrap_dek(root: &RootKey, aad: &[u8; FIXED_LEN], blob: &[u8]) -> Result<DataKey> {
    if blob.len() != WRAPPED_DEK_LEN {
        return Err(Error::Format("wrapped dek length"));
    }
    let (nonce, ct) = blob.split_at(NONCE_LEN);
    let pt = root
        .cipher()
        .decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad })
        .map_err(|_| Error::Auth("dek unwrap"))?;
    let mut bytes = [0u8; 32];
    if pt.len() != bytes.len() {
        return Err(Error::Format("dek length"));
    }
    bytes.copy_from_slice(&pt);
    Ok(DataKey { bytes })
}
