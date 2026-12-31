//! 与平台无关的账号模型、显示名与加密账号存储（桌面/安卓共用候选）。
//!
//! 存储：`<data_dir>/accounts.dat`，内容为内置根密钥 AES-GCM 加密的 JSON 数组，
//! 写入采用临时文件 + 原子改名，避免半截文件损坏账号数据。

use std::path::{Path, PathBuf};

use fsc_core::{builtin_root_key, open_blob, random_name, seal_blob};
use serde::{Deserialize, Serialize};

/// 已保存账号（展示层不包含 password）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    pub channel: String,
    pub url: String,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub extra: String,
    #[serde(default)]
    pub remark: String,
    /// 渠道短名（天翼/蓝奏/百度/夸克/阿里/WebDAV），显示用。
    #[serde(default)]
    pub name: String,
}

pub const ACCOUNTS_FILE: &str = "accounts.dat";
const ACCOUNTS_AAD: &[u8] = b"fsc-android-accounts-v1";

/// 统一显示名：`渠道 · 名称`；名称依次取备注 → 登录名 → 地址，缺省为「账号」。
pub fn account_label(a: &Account) -> String {
    let who = if !a.remark.trim().is_empty() {
        a.remark.trim().to_string()
    } else if !a.username.trim().is_empty() {
        a.username.trim().to_string()
    } else if !a.url.trim().is_empty() {
        a.url.trim().to_string()
    } else {
        "账号".to_string()
    };
    if a.name.is_empty() {
        who
    } else {
        format!("{} · {}", a.name, who)
    }
}

fn accounts_file(dir: &Path) -> PathBuf {
    dir.join(ACCOUNTS_FILE)
}

/// 读取账号列表；文件不存在、密钥不符或内容损坏时返回空列表（不抛错，避免阻断启动）。
pub fn load_accounts(dir: &Path) -> Vec<Account> {
    let path = accounts_file(dir);
    let Ok(bytes) = std::fs::read(&path) else {
        return Vec::new();
    };
    let root = builtin_root_key();
    let Ok(plain) = open_blob(&root, ACCOUNTS_AAD, &bytes) else {
        return Vec::new();
    };
    serde_json::from_slice::<Vec<Account>>(&plain).unwrap_or_default()
}

/// 加密并原子保存账号列表（先写同目录临时文件，再改名覆盖正式文件）。
pub fn save_accounts(dir: &Path, accounts: &[Account]) -> Result<(), String> {
    let json = serde_json::to_vec(accounts).map_err(|e| e.to_string())?;
    let root = builtin_root_key();
    let blob = seal_blob(&root, ACCOUNTS_AAD, &json);
    std::fs::create_dir_all(dir).map_err(|e| format!("创建数据目录失败：{e}"))?;
    let path = accounts_file(dir);
    let tmp = dir.join(format!("accounts.{}.tmp", random_name()));
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(&tmp, &blob).map_err(|e| format!("写入账号失败：{e}"))?;
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err("保存账号失败".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acc(remark: &str, username: &str, url: &str, name: &str) -> Account {
        Account {
            channel: "aliyun".into(),
            url: url.into(),
            username: username.into(),
            password: "secret".into(),
            extra: String::new(),
            remark: remark.into(),
            name: name.into(),
        }
    }

    #[test]
    fn label_prefers_remark_then_username_then_url() {
        assert_eq!(account_label(&acc("家里", "u", "https://x", "阿里")), "阿里 · 家里");
        assert_eq!(account_label(&acc("  ", "u", "https://x", "阿里")), "阿里 · u");
        assert_eq!(account_label(&acc("", "", "https://x", "阿里")), "阿里 · https://x");
        assert_eq!(account_label(&acc("", "", "", "")), "账号");
    }

    #[test]
    fn save_and_load_roundtrip_is_encrypted() {
        let dir = std::env::temp_dir().join(format!("fsc-auth-test-{}", random_name()));
        let list = vec![acc("备注", "user", "https://example.com", "阿里")];
        save_accounts(&dir, &list).unwrap();
        let raw = std::fs::read(accounts_file(&dir)).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("secret"));
        let loaded = load_accounts(&dir);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].remark, "备注");
        assert_eq!(loaded[0].password, "secret");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_or_corrupt_returns_empty() {
        let dir = std::env::temp_dir().join(format!("fsc-auth-test-{}", random_name()));
        assert!(load_accounts(&dir).is_empty());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(accounts_file(&dir), b"not a sealed blob").unwrap();
        assert!(load_accounts(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
