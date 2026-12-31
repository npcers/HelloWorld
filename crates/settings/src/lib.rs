//! 跨端共享设置模型与持久化：桌面 `data/settings.json` 与安卓 `dataDir/settings.json` 同格式
//! （camelCase JSON，里面没有账号和密钥），避免两端各写一份设置结构体。

use std::path::Path;

use serde::{Deserialize, Serialize};

/// 默认的加密参数（设置里没写时使用）。
pub const DEFAULT_CHUNK_MB: u32 = 1;
pub const DEFAULT_PART_MB: u32 = 300;
pub const DEFAULT_PARALLEL: usize = 2;
pub const DEFAULT_SYNC_PARALLEL: usize = 5;

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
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
    /// 从指定文件读取设置；文件不存在或内容损坏时返回默认设置。
    pub fn load_from(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// 写入指定文件（自动创建父目录，格式化 JSON）。
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("创建配置目录失败：{e}"))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| format!("保存设置失败：{e}"))
    }

    /// 修正越界值（与桌面 `settings_set` 的规则一致）。
    pub fn normalized(mut self) -> Self {
        self.chunk_mb = Some(
            self.chunk_mb
                .unwrap_or(DEFAULT_CHUNK_MB)
                .clamp(1, 64),
        );
        self.part_mb = Some(self.part_mb.unwrap_or(DEFAULT_PART_MB).min(4096));
        self.parallel = Some(self.parallel.unwrap_or(DEFAULT_PARALLEL).clamp(1, 16));
        self.sync_parallel = Some(
            self.sync_parallel
                .unwrap_or(DEFAULT_SYNC_PARALLEL)
                .clamp(1, 16),
        );
        self.relay_dir = self
            .relay_dir
            .map(|dir| dir.trim().to_string())
            .filter(|dir| !dir.is_empty());
        self
    }

    /// 生效的加密分块字节数。
    pub fn chunk_size_bytes(&self) -> u32 {
        self.chunk_mb.unwrap_or(DEFAULT_CHUNK_MB).clamp(1, 64) * 1024 * 1024
    }

    /// 生效的物理分片字节数（0 表示不拆分；渠道上限由调用方再取较小值）。
    pub fn part_size_bytes(&self) -> u64 {
        self.part_mb.unwrap_or(DEFAULT_PART_MB) as u64 * 1024 * 1024
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camel_case_roundtrip_and_clamp() {
        let dir = std::env::temp_dir().join(format!("fsc-settings-test-{}", std::process::id()));
        let path = dir.join("settings.json");
        let settings = Settings {
            chunk_mb: Some(999),
            part_mb: Some(99999),
            parallel: Some(0),
            remote_video_thumbnails: Some(true),
            ..Default::default()
        }
        .normalized();
        assert_eq!(settings.chunk_mb, Some(64));
        assert_eq!(settings.part_mb, Some(4096));
        assert_eq!(settings.parallel, Some(1));
        assert_eq!(settings.chunk_size_bytes(), 64 * 1024 * 1024);
        settings.save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"chunkMb\""));
        assert!(text.contains("\"remoteVideoThumbnails\""));
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.chunk_mb, Some(64));
        assert_eq!(loaded.remote_video_thumbnails, Some(true));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
