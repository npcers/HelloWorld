//! 宿主侧网盘流量统计（累计上传/下载字节数），供界面计算实时网速。
//! 仅统计经网盘插件数据通道搬运的密文字节（上传 = RemoteWriter 写入，下载 = RemoteFile 读取）。

use std::sync::atomic::{AtomicU64, Ordering};

static UP_BYTES: AtomicU64 = AtomicU64::new(0);
static DOWN_BYTES: AtomicU64 = AtomicU64::new(0);

pub fn add_up(bytes: u64) {
    if bytes > 0 {
        UP_BYTES.fetch_add(bytes, Ordering::Relaxed);
    }
}

pub fn add_down(bytes: u64) {
    if bytes > 0 {
        DOWN_BYTES.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// 返回（累计上传字节，累计下载字节）。
pub fn snapshot() -> (u64, u64) {
    (
        UP_BYTES.load(Ordering::Relaxed),
        DOWN_BYTES.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_accumulate() {
        let (up0, down0) = snapshot();
        add_up(100);
        add_down(250);
        add_up(0);
        let (up1, down1) = snapshot();
        assert_eq!(up1 - up0, 100);
        assert_eq!(down1 - down0, 250);
    }
}
