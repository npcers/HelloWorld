//! 网盘账号：保存在程序目录的 data\accounts.json，密码用根密钥加密后存十六进制，文件里没有明文。

use fsc_core::{open_blob, seal_blob, RootKey};
use serde::{Deserialize, Serialize};

use crate::settings::data_dir;

#[derive(Serialize, Deserialize, Default)]
struct Store {
    #[serde(default)]
    accounts: Vec<Stored>,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    url: String,
    username: String,
    secret: String,
    /// 所属渠道（插件 id）。旧条目为空时按 URL 前缀回退推断。
    #[serde(default)]
    channel: String,
    /// 用户自定义备注（显示名优先用它）。
    #[serde(default)]
    remark: String,
    /// 登录后从网盘接口取到的真实用户名（如天翼登录名），作为默认显示名。
    #[serde(default)]
    login_name: String,
}

pub struct Saved {
    pub channel: String,
    pub url: String,
    pub username: String,
    pub password: String,
    pub remark: String,
    pub login_name: String,
}

/// 旧账号条目没写 channel：按 URL 前缀回退推断（新建账号一律显式写 channel）。
pub fn channel_of(url: &str) -> String {
    let lower = url.to_ascii_lowercase();
    for id in ["tianyi", "lanzou", "aliyun", "quark", "baidu"] {
        if lower.starts_with(&format!("{id}://")) {
            return id.to_string();
        }
    }
    "webdav".to_string()
}

fn store_path() -> Option<std::path::PathBuf> {
    Some(data_dir()?.join("accounts.json"))
}

fn read_store() -> Store {
    let Some(path) = store_path() else {
        return Store::default();
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_store(store: &Store) -> Result<(), String> {
    let path = store_path().ok_or("无法取得程序目录")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建配置目录失败：{e}"))?;
    }
    let text = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("保存账号失败：{e}"))
}

/// 读出全部账号，最近用过的排在最前；解不开的条目跳过。
pub fn load(root: &RootKey) -> Vec<Saved> {
    read_store()
        .accounts
        .into_iter()
        .filter_map(|stored| {
            let secret = from_hex(&stored.secret)?;
            let password = open_blob(root, stored.url.as_bytes(), &secret).ok()?;
            let channel = if stored.channel.trim().is_empty() {
                channel_of(&stored.url)
            } else {
                stored.channel.clone()
            };
            Some(Saved {
                channel,
                url: stored.url,
                username: stored.username,
                password: String::from_utf8(password).ok()?,
                remark: stored.remark,
                login_name: stored.login_name,
            })
        })
        .collect()
}


/// 记下或更新一个账号（显式指定所属渠道 id）。
pub fn remember_in(
    root: &RootKey,
    channel: &str,
    url: &str,
    username: &str,
    password: &str,
) -> Result<(), String> {
    let mut store = read_store();
    let existing = store.accounts.iter().find(|a| a.url == url);
    let remark = existing.map(|a| a.remark.clone()).unwrap_or_default();
    let login_name = existing.map(|a| a.login_name.clone()).unwrap_or_default();
    store.accounts.retain(|a| a.url != url);
    let secret = seal_blob(root, url.as_bytes(), password.as_bytes());
    store.accounts.insert(
        0,
        Stored {
            url: url.to_string(),
            username: username.to_string(),
            secret: to_hex(&secret),
            channel: channel.to_string(),
            remark,
            login_name,
        },
    );
    write_store(&store)
}

/// 修改账号备注（留空即恢复默认显示名）。
pub fn set_remark(url: &str, remark: &str) -> Result<(), String> {
    let trimmed = remark.trim();
    if trimmed.chars().count() > 40 {
        return Err("备注最多 40 个字".to_string());
    }
    let mut store = read_store();
    let Some(item) = store.accounts.iter_mut().find(|a| a.url == url) else {
        return Err("已保存账号里没有这一项".to_string());
    };
    if item.remark == trimmed {
        return Ok(());
    }
    item.remark = trimmed.to_string();
    write_store(&store)
}

/// 记下网盘接口返回的真实用户名（用于默认显示名）；查不到或没变化不写盘。
pub fn set_login_name(url: &str, login_name: &str) -> Result<(), String> {
    let trimmed = login_name.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let mut store = read_store();
    let Some(item) = store.accounts.iter_mut().find(|a| a.url == url) else {
        return Ok(());
    };
    if item.login_name == trimmed {
        return Ok(());
    }
    item.login_name = trimmed.to_string();
    write_store(&store)
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok())
        .collect()
}

fn delete_tianyi_token(username: &str) {
    if let Some(dir) = data_dir() {
        let name = if username.trim().is_empty() { "default" } else { username.trim() };
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        name.hash(&mut h);
        let file = format!("{:016x}.tok", h.finish());
        let _ = std::fs::remove_file(dir.join("tianyi").join(&file));
        // 旧版插件把令牌写在 plugins\data\tianyi 下，顺手清掉。
        let _ = std::fs::remove_file(dir.join("plugins").join("data").join("tianyi").join(&file));
    }
}


/// 删除一个已保存账号及其天翼登录令牌缓存。
pub fn forget(url: &str, username: &str) -> Result<(), String> {
    let mut store = read_store();
    store.accounts.retain(|a| a.url != url);
    write_store(&store)?;
    if url.starts_with("tianyi://") {
        delete_tianyi_token(username);
    }
    Ok(())
}
