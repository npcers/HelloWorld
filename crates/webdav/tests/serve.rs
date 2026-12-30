// 给界面联调用的本机 WebDAV 服务器：平时不跑，带 `--ignored` 才启动。
// 用法：FSC_TEST_SEED=<本地目录> FSC_TEST_SECONDS=600 [FSC_TEST_IGNORE_RANGE=1]
//       cargo test -p fsc-webdav --test serve -- --ignored --nocapture
// 把种子目录里的文件原样放到网盘根目录下，目录层级保留。
// FSC_TEST_IGNORE_RANGE=1 时服务器故意忽略 Range：用来联调“整文件下载再播放”的退化。
mod common;

use std::time::Duration;

use common::{Server, Store};

#[test]
#[ignore = "联调时手动启动"]
fn serve_for_ui() {
    let seed = std::env::var("FSC_TEST_SEED").expect("FSC_TEST_SEED 指向一个本地目录");
    let seconds: u64 = std::env::var("FSC_TEST_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600);

    let mut store = Store::new();
    store.ignore_range = std::env::var("FSC_TEST_IGNORE_RANGE").is_ok_and(|v| v == "1");
    let mut pending = vec![(std::path::PathBuf::from(&seed), "/".to_string())];
    while let Some((dir, remote)) = pending.pop() {
        for item in std::fs::read_dir(&dir).expect("读种子目录") {
            let item = item.expect("读种子条目");
            let name = item.file_name().to_string_lossy().into_owned();
            if item.file_type().expect("取类型").is_dir() {
                let child = join(&remote, &name);
                store.mkdir(&child);
                pending.push((item.path(), child));
            } else {
                let data = std::fs::read(item.path()).expect("读种子文件");
                store.put(&join(&remote, &name), &data);
            }
        }
    }

    let server = Server::start(store);
    println!("URL={}", server.url);
    println!("READY");
    std::thread::sleep(Duration::from_secs(seconds));
}

fn join(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}
