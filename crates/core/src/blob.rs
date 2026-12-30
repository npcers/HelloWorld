use aes_gcm::aead::{Aead, Payload};
use aes_gcm::Nonce;
use rand::RngCore;

use crate::error::{Error, Result};
use crate::format::NONCE_LEN;
use crate::key::RootKey;

/// 用根密钥加密一小段数据（网盘凭据等）：输出 nonce + 密文 + 认证标签。
/// aad 绑定用途与位置，例如网盘地址，换一个地址的密文就解不开。
pub fn seal_blob(root: &RootKey, aad: &[u8], plain: &[u8]) -> Vec<u8> {
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = root
        .cipher()
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: plain, aad })
        .expect("AEAD 加密不会失败");
    let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    out
}

pub fn open_blob(root: &RootKey, aad: &[u8], blob: &[u8]) -> Result<Vec<u8>> {
    if blob.len() < NONCE_LEN + 16 {
        return Err(Error::Format("blob length"));
    }
    let (nonce, ct) = blob.split_at(NONCE_LEN);
    root.cipher()
        .decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad })
        .map_err(|_| Error::Auth("blob"))
}
