//! 插件协议：宿主与网盘插件之间的控制通道（stdio 上的逐行 JSON）和数据通道（命名管道）。
//!
//! 插件只搬运密文字节，不懂加密；宿主负责容器格式、密钥与界面。

mod protocol;
pub mod traffic;
mod server;
// 宿主侧的插件进程与命名管道只在 Windows 上有；安卓把网盘模块编译进宿主进程。
#[cfg(windows)]
mod host;

#[cfg(windows)]
pub use host::{Plugin, RemoteFile, RemoteWriter};
pub use protocol::*;
pub use server::{emit, serve, Backend, Upload, UploadControl};
