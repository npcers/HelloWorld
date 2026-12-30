//! 网盘空间会话：`data\session.json` 记录上次已连接的网盘空间（urls）与当前激活空间（active）。
//! 启动时据此静默重连（用已保存账号的凭据/插件自持令牌），前端收到 `session://restored` 后回到上次空间。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::settings::data_dir;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct Session {
    /// 当前激活的网盘账号 url；None 表示本机空间。
    pub active: Option<String>,
    /// 上次会话里已连接的网盘空间 url 列表（按 url 排序）。
    pub urls: Vec<String>,
}

pub fn store_path() -> Option<PathBuf> {
    Some(data_dir()?.join("session.json"))
}

fn read_from(path: &Path) -> Session {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// 先写临时文件再改名，避免崩溃留下半个文件。
fn write_to(path: &Path, session: &Session) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建会话目录失败：{e}"))?;
    }
    let text = serde_json::to_string_pretty(session).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("保存会话失败：{e}"))?;
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp, path).map_err(|e| format!("保存会话失败：{e}"))?;
    }
    Ok(())
}

pub fn load() -> Session {
    store_path().map(|p| read_from(&p)).unwrap_or_default()
}

pub fn save(session: &Session) {
    if let Some(path) = store_path() {
        let _ = write_to(&path, session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_roundtrip() {
        let dir = std::env::temp_dir().join(format!("fsc-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.json");
        let session = Session {
            active: Some("tianyi://alice".to_string()),
            urls: vec!["tianyi://alice".to_string(), "quark://bob".to_string()],
        };
        write_to(&path, &session).unwrap();
        assert_eq!(read_from(&path), session);
        // 旧/缺字段文件按默认值回退
        std::fs::write(&path, "{\"active\":null}").unwrap();
        assert_eq!(read_from(&path), Session { active: None, urls: Vec::new() });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
