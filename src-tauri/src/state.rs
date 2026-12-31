//! 全局后端状态：根密钥、设置、缩略图仓库、传输队列、视频明文流、网盘连接。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64};
use std::sync::{Arc, Mutex};

use fsc_core::RootKey;
use fsc_plugin::Plugin;

use crate::index::RemoteCache;
use crate::media::LocalStream;
use crate::settings::Settings;
use crate::thumbnail::ThumbStore;
use crate::transfer::Queue;

/// 一次已建立的网盘连接。
pub struct RemoteConn {
    /// "webdav" / "tianyi"
    #[allow(dead_code)]
    pub kind: String,
    /// 账号键：WebDAV 是地址，天翼是 tianyi://用户名
    pub url: String,
    pub plugin: Arc<Plugin>,
    /// 网盘目录索引的内存缓存（物理目录路径 → 解密后的索引）
    pub indices: Arc<Mutex<RemoteCache>>,
    /// 本连接的工作目录（网盘根目录下的明文目录「云上时光」，物理路径如 `/云上时光`）
    pub work_dir: String,
}

pub struct AppState {
    pub root: RootKey,
    pub settings: Mutex<Settings>,
    pub thumbs: ThumbStore,
    pub queue: Queue,
    /// 当前打开的视频明文流（同一时刻只留一个）。
    pub video: Mutex<Option<LocalStream>>,
    /// 卡片视频缩略图用的临时明文流（可由前端按 id 打开/关闭）。
    pub video_thumbs: Mutex<HashMap<u32, LocalStream>>,
    pub video_thumb_seq: AtomicU32,
    /// 多个已连接的网盘会话：账号 url → 连接实例（切换空间时全部保留）。
    pub remotes: Mutex<HashMap<String, RemoteConn>>,
    /// 当前激活的网盘账号 url；None 表示当前是本机空间。
    pub active_remote: Mutex<Option<String>>,
    /// 登录请求代次：点「取消」时自增，正在进行的连接完成后发现代次变了就不落任何状态。
    pub login_epoch: AtomicU64,
    /// 插件扫描缓存：exe 路径 → (文件大小, 修改时间秒, 握手元数据)，避免每次打开对话框都重新拉起插件。
    pub plugin_hellos: Mutex<HashMap<PathBuf, (u64, i64, fsc_plugin::HelloResult)>>,
    /// 通用登录会话：渠道 id → 保留中的认证插件进程（二维码/短信/网页登录共用）。
    pub auth_sessions: Mutex<HashMap<String, Arc<Plugin>>>,
    /// 单向镜像同步（1→N）管理器：任务配置、调度与运行状态。
    pub sync: Arc<crate::sync::SyncManager>,
    /// 维护操作（清理孤儿等）进行中：为真时传输队列与镜像同步都不启动新任务，
    /// 避免在途上传的分片尚未写入索引时被当成孤儿删除。
    pub maintenance: std::sync::atomic::AtomicBool,
}
