//! 设置：程序目录的 data\settings.json（明文 JSON；里面没有账号和密钥）。
//! 设置结构与安卓共用 `fsc-settings`，保证两端 JSON 字段一致。
use std::path::{Path, PathBuf};

pub use fsc_settings::{
    Settings, DEFAULT_CHUNK_MB, DEFAULT_PARALLEL, DEFAULT_PART_MB, DEFAULT_SYNC_PARALLEL,
};

/// 程序数据目录：<exe 所在目录>\data（便携，与旧版一致）。
pub fn data_dir() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join("data"))
}

pub fn store_path() -> Option<PathBuf> {
    Some(data_dir()?.join("settings.json"))
}

/// 读取程序设置；文件不存在或损坏时返回默认设置。
pub fn load() -> Settings {
    store_path()
        .map(|path| Settings::load_from(&path))
        .unwrap_or_default()
}

/// 保存程序设置到 `data/settings.json`。
pub fn save(settings: &Settings) -> Result<(), String> {
    let Some(path) = store_path() else {
        return Err("无法取得程序数据目录".to_string());
    };
    settings.save_to(&path)
}

pub fn resolve_initial_dir(settings: &Settings) -> PathBuf {
    if let Some(dir) = settings.last_dir.as_ref().map(PathBuf::from) {
        if dir.is_dir() {
            return dir;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// 网盘中转目录：设置里给了就用，留空用系统临时目录下独立的 `fsc-relay` 子目录。
pub fn relay_dir(settings: &Settings) -> PathBuf {
    if let Some(custom) = settings
        .relay_dir
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return PathBuf::from(custom);
    }
    std::env::temp_dir().join("fsc-relay")
}

/// 导出目录：设置里给了就用（相对路径按 base 算），否则 base\导出。
pub fn resolve_export_dir(settings: &Settings, base: &Path) -> PathBuf {
    if let Some(custom) = settings
        .export_dir
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let path = PathBuf::from(custom);
        return if path.is_absolute() {
            path
        } else {
            base.join(path)
        };
    }
    base.join("导出")
}
