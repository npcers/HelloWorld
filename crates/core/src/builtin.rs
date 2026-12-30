//! 内置根密钥。
//!
//! # 安全边界（必须明确）
//! 这把根密钥随软件一起分发，`mask.rs` 里的掩码/分散存放只是**混淆**，不是加密：
//! 任何拿到本程序 EXE 的人都可还原出密钥，并用它解开本程序加密的文件、账号密码、
//! 登录令牌（`.tok`）与目录索引（`.fscindex`）。
//!
//! 因此它**只是防直接提取**（防止在二进制里 `strings` 一眼看到 32 字节明文、防误复制），
//! **不是保密边界**：不能用来对抗拿到本机程序的攻击者，也不承诺「只有我能解开」。
//! 产品实际的保护目标是不让网盘服务商、传输链路、同步/备份工具直接接触到明文。

use crate::key::RootKey;
use crate::mask;

static BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/builtin_key.bin"));

/// 内置根密钥：随软件分发（仅混淆，见模块文档的安全边界说明）。
pub fn builtin_root_key() -> RootKey {
    let mut key = [0u8; 32];
    for i in 0..32 {
        let mask = mask::key_mask(i / 8);
        key[i] = BLOB[mask::key_slot(i)] ^ mask[i % 8];
    }
    RootKey::from_bytes(key)
}
