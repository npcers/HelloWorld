//! 云上时光桌面壳（Tauri 2）：窗口、IPC 命令与事件、缩略图协议、视频明文流。
//! 阶段 1：本机浏览、缩略图/预览、加密与导出队列、视频方案 A。网盘在阶段 2 接入。

mod accounts;
mod commands;
mod copy;
mod file;
mod index;
mod maintain;
mod media;
mod ops;
mod remote;
mod session;
mod settings;
mod state;
mod sync;
#[cfg(test)]
mod test_support;
mod thumbnail;
mod totals;
mod transfer;

use std::sync::Mutex;

use tauri::http::{Request, Response};
use tauri::{AppHandle, Manager};

use crate::state::AppState;
use crate::thumbnail::{ThumbMode, ThumbStore};
use crate::transfer::Queue;

/// 自定义协议 thumb://：/t/<id> 缩略图（480×360），/p/<id> 预览图（长边 ≤4096）。
/// 在后台线程生成，避免阻塞 WebView 协议线程。
fn serve_thumb(app: &AppHandle, request: Request<Vec<u8>>) -> Response<Vec<u8>> {
    let method = request.method().as_str();
    if method != "GET" && method != "HEAD" {
        return plain_response(405, "Method Not Allowed");
    }
    let path = request.uri().path();
    let mut parts = path.split('/').filter(|s| !s.is_empty());
    let mode = match parts.next() {
        Some("t") => ThumbMode::Thumb,
        Some("p") => ThumbMode::Preview,
        _ => return plain_response(404, "Not Found"),
    };
    let Some(id) = parts.next() else {
        return plain_response(404, "Not Found");
    };
    if id.len() > 64 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return plain_response(404, "Not Found");
    }
    let state = app.state::<AppState>();
    let root = state.root.duplicate();
    match state.thumbs.get_or_build(id, mode, &root) {
        Ok(bytes) => {
            let body = if method == "HEAD" {
                Vec::new()
            } else {
                bytes.as_ref().clone()
            };
            Response::builder()
                .status(200)
                .header("Content-Type", "image/jpeg")
                .header("Cache-Control", "no-store")
                .header("Access-Control-Allow-Origin", "*")
                .header("Cross-Origin-Resource-Policy", "cross-origin")
                .body(body)
                .unwrap_or_else(|_| plain_response(500, "Internal Server Error"))
        }
        Err(e) => plain_response(404, &e),
    }
}

fn plain_response(status: u16, text: &str) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header("Content-Type", "text/plain; charset=utf-8")
        .header("Access-Control-Allow-Origin", "*")
        .body(text.as_bytes().to_vec())
        .unwrap_or_else(|_| Response::new(Vec::new()))
}

fn boot_log(message: &str) {
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(dir) = exe.parent() else { return };
    let dir = dir.join("data").join("logs");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("startup.log"))
    {
        use std::io::Write as _;
        let _ = writeln!(file, "{} {message}", std::process::id());
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    boot_log("run enter");
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .register_asynchronous_uri_scheme_protocol("thumb", |ctx, request, responder| {
            let app = ctx.app_handle().clone();
            std::thread::spawn(move || {
                let response = serve_thumb(&app, request);
                responder.respond(response);
            });
        })
        .setup(|app| {
            boot_log("setup enter");
            let root = commands::load_root_key();
            let settings = settings::load();
            let parallel = settings
                .parallel
                .unwrap_or(settings::DEFAULT_PARALLEL)
                .clamp(1, 16);
            let queue = Queue::new(app.handle().clone(), parallel);
            let sync = sync::SyncManager::new(app.handle().clone());
            app.manage(AppState {
                root,
                settings: Mutex::new(settings),
                thumbs: ThumbStore::new(),
                queue,
                video: Mutex::new(None),
                video_thumbs: Mutex::new(std::collections::HashMap::new()),
                video_thumb_seq: std::sync::atomic::AtomicU32::new(1),
                remotes: Mutex::new(std::collections::HashMap::new()),
                active_remote: Mutex::new(None),
                login_epoch: std::sync::atomic::AtomicU64::new(0),
                plugin_hellos: Mutex::new(std::collections::HashMap::new()),
                auth_sessions: Mutex::new(std::collections::HashMap::new()),
                sync,
                maintenance: std::sync::atomic::AtomicBool::new(false),
            });
            commands::migrate_legacy_token_files();
            ops::cleanup_open_temps();
            // 上次未完成的本机任务直接续跑；依赖网盘空间的恢复任务等会话静默重连完成后由 kick 唤醒。
            app.state::<AppState>().queue.kick();
            app.state::<AppState>().sync.start();
            commands::restore_remote_session(app.handle().clone());
            // 主窗口在 setup 里创建（而不是 tauri.conf.json 的 windows）：
            // 配置窗口的创建发生在 setup 之前，若 WebView2 环境初始化异常会卡住整个启动且无日志；
            // 放在 setup 里可以先落日志，也便于统一处理创建失败。
            let title = format!("云上时光 {}", env!("CARGO_PKG_VERSION"));
            let main = tauri::WebviewWindowBuilder::new(
                app,
                "main",
                tauri::WebviewUrl::App("index.html".into()),
            )
            .title(title)
            .inner_size(1280.0, 820.0)
            .min_inner_size(980.0, 640.0)
            .center()
            .build();
            match &main {
                Ok(_win) => {
                    boot_log("main window created");
                }
                Err(e) => boot_log(&format!("main window create failed: {e}")),
            }
            boot_log("setup done");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_info,
            commands::traffic_stats,
            commands::channels_list,
            commands::channel_connect,
            commands::channel_auth,
            commands::channel_auth_cancel,
            commands::open_external,
            maintain::maintain_scan,
            maintain::maintain_clean_orphans,
            maintain::maintain_repair_index,
            commands::browse,
            commands::resolve_path,
            commands::read_text,
            commands::rename_entry,
            commands::delete_entries,
            commands::create_dir,
            commands::open_with_system,
            commands::settings_get,
            commands::settings_set,
            commands::export_dir_default,
            commands::transfer_encrypt,
            commands::transfer_decrypt,
            commands::transfer_snapshot,
            commands::transfer_cancel,
            commands::transfer_retry,
            commands::transfer_remove,
            commands::transfer_clear_finished,
            commands::transfer_clear_all,
            commands::transfer_set_parallel,
            commands::video_open,
            commands::video_close,
            commands::video_thumb_open,
            commands::video_thumb_close,
            commands::accounts_list,
            commands::account_set_remark,
            commands::account_forget,
            commands::remote_connections,
            commands::remote_session,
            commands::remote_activate,
            commands::remote_connection_close,
            commands::remote_list,
            commands::clipboard_paste,
            commands::remote_read_text,
            commands::remote_rename_entry,
            commands::remote_delete_entries,
            commands::remote_create_dir,
            commands::remote_open_with_system,
            commands::transfer_encrypt_remote,
            commands::transfer_decrypt_remote,
            commands::sync_list,
            commands::sync_save,
            commands::sync_delete,
            commands::sync_run_now,
            commands::sync_cancel,
        ])
        .run(tauri::generate_context!())
        .expect("启动云上时光失败");
}
