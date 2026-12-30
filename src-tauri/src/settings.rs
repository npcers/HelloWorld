//! 设置：程序目录的 data\settings.json（明文 JSON；里面没有账号和密钥）。
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 程序数据目录：<exe 所在目录>\data（便携，与旧版一致）。
pub fn data_dir() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join("data"))
}

pub fn store_path() -> Option<PathBuf> {
    Some(data_dir()?.join("settings.json"))
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// 上次所在的本机目录。
    pub last_dir: Option<String>,
    /// 解密导出的目录；留空表示当前目录下的“导出”子目录。
    pub export_dir: Option<String>,
    /// 同时进行的传输任务数（1–16，与设置界面、Queue::set_parallel 的上限一致）。
    pub parallel: Option<usize>,
    /// 加密分块大小（MiB，1–64）：每个密文数据块的粒度，影响随机读取与开销。
    pub chunk_mb: Option<u32>,
    /// 物理分块大小（MiB，默认 300；0 表示不拆分）：大文件按此大小拆成多个独立加密文件，
    /// 用于适配单个文件大小受限的网盘；界面上仍显示为一个逻辑文件。渠道插件声明了更小上限时按渠道上限执行。
    pub part_mb: Option<u32>,
    /// 网盘图片缩略图；None 视为开启。
    pub remote_image_thumbnails: Option<bool>,
    /// 网盘视频缩略图；None 视为关闭，避免默认产生流量（本机图片/视频缩略图固定开启）。
    pub remote_video_thumbnails: Option<bool>,
    /// 网盘中转目录（跨账号/跨空间复制时密文分片临时存放）；留空表示系统临时目录下的 fsc-relay。
    pub relay_dir: Option<String>,
    /// 镜像同步时同一源文件向多个目标并发分发的并发数（默认 5，1–16）。
    pub sync_parallel: Option<usize>,
}

impl Settings {
    pub fn load() -> Self {
        store_path()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let Some(path) = store_path() else {
            return Err("无法取得程序数据目录".to_string());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("创建配置目录失败：{e}"))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| format!("保存设置失败：{e}"))
    }
}

/// 默认的加密参数（设置里没写时使用）。
pub const DEFAULT_CHUNK_MB: u32 = 1;
pub const DEFAULT_PART_MB: u32 = 300;
pub const DEFAULT_PARALLEL: usize = 2;
pub const DEFAULT_SYNC_PARALLEL: usize = 5;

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
