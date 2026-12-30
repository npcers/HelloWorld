//! 渠道登录令牌文件（`data/<渠道>/<账号标识>.tok`）的加解密约定。
//!
//! 统一用内置根密钥（`builtin_root_key`）+ AES-GCM 加密，AAD 绑定「渠道 + 文件名标识」
//! （`<channel>-token:<id>`），换渠道或换文件名都解不开，也避免令牌以明文 JSON 落盘。
//!
//! 安全边界说明：内置根密钥随软件分发、只做了混淆，**这不是保密边界**——拿到本机 EXE 的人
//! 都能还原密钥并解开这些文件。这里的目的是「不把 Cookie / refresh_token 明文留在磁盘上」
//! （防误看、防备份/同步工具顺手带走明文、防日志采集），而不是对抗本地攻击者。
//! 历史版本留下的明文 JSON 令牌文件由 `read_token_plain` 兼容读取，并由宿主启动时的
//! `upgrade_plaintext_tokens` 原地加密迁移。

use std::path::Path;

use crate::blob::{open_blob, seal_blob};
use crate::builtin::builtin_root_key;

/// 令牌文件标识：取文件名主干（`<账号标识>.tok` → `<账号标识>`）。
pub fn token_id(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 令牌文件 AAD：`<channel>-token:<id>`。
pub fn token_aad(channel: &str, id: &str) -> String {
    format!("{channel}-token:{}", id.trim())
}

/// 加密一段令牌明文（通常是 JSON）写成 `.tok` 文件内容。
pub fn seal_token(channel: &str, id: &str, plain: &[u8]) -> Vec<u8> {
    seal_blob(&builtin_root_key(), token_aad(channel, id).as_bytes(), plain)
}

/// 解密 `.tok` 文件内容；格式不对/不是用同渠道同 id 加密的返回 `None`。
pub fn open_token(channel: &str, id: &str, blob: &[u8]) -> Option<Vec<u8>> {
    open_blob(&builtin_root_key(), token_aad(channel, id).as_bytes(), blob).ok()
}

/// 读取令牌明文：新格式解密；解密失败按旧版明文 JSON 原样返回（调用方自行解析并迁移）。
pub fn read_token_plain(channel: &str, path: &Path, blob: &[u8]) -> Vec<u8> {
    open_token(channel, &token_id(path), blob).unwrap_or_else(|| blob.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_roundtrip_and_binding() {
        let blob = seal_token("aliyun", "uid-1", b"{\"refresh_token\":\"r\"}");
        assert!(!blob.windows(8).any(|w| w == b"refresh_"));
        assert_eq!(
            open_token("aliyun", "uid-1", &blob).as_deref(),
            Some(&b"{\"refresh_token\":\"r\"}"[..])
        );
        // 换渠道或换文件名标识都解不开。
        assert!(open_token("quark", "uid-1", &blob).is_none());
        assert!(open_token("aliyun", "uid-2", &blob).is_none());
        // 旧版明文 JSON 原样返回，便于迁移。
        let legacy = b"{\"cookie\":\"c\"}";
        assert_eq!(
            read_token_plain("quark", Path::new("u.tok"), legacy),
            legacy.to_vec()
        );
    }
}
