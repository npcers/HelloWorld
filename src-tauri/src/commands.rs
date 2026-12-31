//! Tauri 命令：前端只通过这里与 Rust 后端通信。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fsc_core::{EntryKind, EncryptOptions, RootKey};
use fsc_plugin::{AccountSpec, AuthReply, Plugin};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};

use crate::accounts;
use crate::copy::{self, CopyMode, RelayDest, RelayItem, RelaySource, RelaySpec};
use crate::file::FileLoc;
use crate::index::{self, RemoteCache};
use crate::media::LocalStream;
use crate::ops;
use crate::remote;
use crate::session;
use crate::settings::{self, Settings};
use crate::state::{AppState, RemoteConn};
use crate::thumbnail;
use crate::transfer::{DecryptItem, Destination, Source, TransferSnapshot};

fn active_remote_parts(
    state: &AppState,
) -> Result<(Arc<Plugin>, Arc<std::sync::Mutex<RemoteCache>>, String, String), String> {
    let active = state
        .active_remote
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "还没有连接网盘".to_string())?;
    let guard = state.remotes.lock().unwrap();
    let conn = guard
        .get(&active)
        .ok_or_else(|| "网盘连接已失效，请重新连接".to_string())?;
    Ok((
        conn.plugin.clone(),
        conn.indices.clone(),
        conn.work_dir.clone(),
        conn.url.clone(),
    ))
}


fn store_remote(state: &AppState, conn: RemoteConn) {
    let key = conn.url.clone();
    let _ = crate::totals::register(&conn.plugin, state.root.duplicate(), &conn.work_dir);
    state.remotes.lock().unwrap().insert(key.clone(), conn);
    *state.active_remote.lock().unwrap() = Some(key);
}

/// 把当前「已连接空间列表 + 激活空间」写入 data\session.json（启动时据此静默重连）。
fn save_session(state: &AppState) {
    let urls = {
        let mut list: Vec<String> = state.remotes.lock().unwrap().keys().cloned().collect();
        list.sort();
        list
    };
    let active = state.active_remote.lock().unwrap().clone();
    session::save(&session::Session { active, urls });
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficStats {
    /// 累计上传字节（经网盘插件数据通道写出）。
    pub up: u64,
    /// 累计下载字节（经网盘插件数据通道读入）。
    pub down: u64,
}

/// 网盘流量累计计数：前端每秒轮询一次做差得到实时网速。
#[tauri::command]
pub fn traffic_stats() -> TrafficStats {
    let (up, down) = fsc_plugin::traffic::snapshot();
    TrafficStats { up, down }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub name: &'static str,
    pub version: &'static str,
    pub root_key_ready: bool,
}

#[tauri::command]
pub fn app_info(state: State<'_, AppState>) -> AppInfo {
    AppInfo {
        name: "云上时光",
        version: env!("CARGO_PKG_VERSION"),
        root_key_ready: state.root.as_bytes().len() == 32,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryDto {
    pub key: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub mime: String,
    /// dir / image / video / text / other
    pub kind: &'static str,
    /// 图片/视频的缩略图 id（配合 thumb 协议；其余为 None）
    pub thumb_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowseResult {
    pub dir: String,
    /// 解密后的显示路径（逐级用 .dirmeta 原名替换加密目录名），只用于界面显示与输入框跳转。
    pub display_dir: String,
    /// 侧边栏「本机 · xxx」用的最后一层明文根目录名。
    pub space_label: String,
    pub parent: Option<String>,
    pub entries: Vec<EntryDto>,
}

#[tauri::command(async)]
pub fn browse(state: State<'_, AppState>, dir: Option<String>) -> Result<BrowseResult, String> {
    let raw = match dir {
        Some(text) if !text.trim().is_empty() => PathBuf::from(text.trim()),
        _ => {
            let current = state.settings.lock().unwrap().clone();
            settings::resolve_initial_dir(&current)
        }
    };
    let dir_path = std::fs::canonicalize(&raw).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("目录不存在：{}", raw.display()),
        std::io::ErrorKind::PermissionDenied => "没有权限访问这个目录".to_string(),
        _ => format!("无法打开目录：{e}"),
    })?;
    let entries = ops::list_local(&dir_path, &state.root)?;
    state.thumbs.reset_registry();
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let kind = if entry.is_dir {
            "dir"
        } else {
            ops::media_kind(&entry.mime, &entry.name)
        };
        let thumb_id = if kind == "image" || kind == "video" {
            let id = thumbnail::id_for(&entry.key, entry.size, entry.mtime);
            state.thumbs.register(
                id.clone(),
                FileLoc::Local {
                    parent: dir_path.clone(),
                    entry: entry.entry.clone(),
                },
            );
            Some(id)
        } else {
            None
        };
        out.push(EntryDto {
            key: entry.key.to_string_lossy().into_owned(),
            name: entry.name,
            is_dir: entry.is_dir,
            size: entry.size,
            mtime: entry.mtime,
            mime: entry.mime,
            kind,
            thumb_id,
        });
    }
    let dir_text = dir_path.to_string_lossy().into_owned();
    let parent = dir_path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| p != &dir_text);
    {
        let mut current = state.settings.lock().unwrap();
        if current.last_dir.as_deref() != Some(dir_text.as_str()) {
            current.last_dir = Some(dir_text.clone());
            let _ = settings::save(&current);
        }
    }
    Ok(BrowseResult {
        dir: dir_text,
        display_dir: ops::local_display_path(&dir_path, &state.root),
        space_label: ops::local_space_label(&dir_path, &state.root),
        parent,
        entries: out,
    })
}

/// 把输入框里「解密后的显示路径」解析成真实物理路径（转到按钮用）。
/// 网盘模式下按当前连接逐级查找；本机模式按 .dirmeta 原名逐级匹配。
#[tauri::command(async)]
pub fn resolve_path(
    state: State<'_, AppState>,
    remote: bool,
    path: String,
) -> Result<String, String> {
    let raw = path.trim().to_string();
    if raw.is_empty() {
        return Err("路径不能为空".to_string());
    }
    if remote {
        let (plugin, indices, work_dir, _) = active_remote_parts(&state)?;
        remote::resolve_display_path(&plugin, &indices, &state.root, &work_dir, &raw)
    } else {
        ops::resolve_local_display_path(Path::new(&raw), &state.root)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextPreview {
    pub text: String,
    pub truncated: bool,
}

#[tauri::command(async)]
pub fn read_text(state: State<'_, AppState>, key: String) -> Result<TextPreview, String> {
    let (text, truncated) = ops::read_text_local(Path::new(&key), &state.root)?;
    Ok(TextPreview { text, truncated })
}

#[tauri::command(async)]
pub fn rename_entry(
    state: State<'_, AppState>,
    key: String,
    is_dir: bool,
    new_name: String,
) -> Result<String, String> {
    ops::rename_local(Path::new(&key), is_dir, &new_name, &state.root)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteReq {
    pub key: String,
    pub is_dir: bool,
}

#[tauri::command(async)]
pub fn delete_entries(state: State<'_, AppState>, items: Vec<DeleteReq>) -> Result<String, String> {
    let pairs: Vec<(String, bool)> = items.into_iter().map(|i| (i.key, i.is_dir)).collect();
    ops::delete_paths(&pairs, &state.root)
}

#[tauri::command(async)]
pub fn create_dir(state: State<'_, AppState>, dir: String, name: String) -> Result<String, String> {
    ops::create_dir_local(Path::new(&dir), &name, &state.root)
}

#[tauri::command(async)]
pub fn open_with_system(
    state: State<'_, AppState>,
    key: String,
    name: String,
) -> Result<String, String> {
    ops::open_with_system_local(Path::new(&key), &name, &state.root)
}

#[tauri::command]
pub fn settings_get(state: State<'_, AppState>) -> Settings {
    state.settings.lock().unwrap().clone()
}

#[tauri::command(async)]
pub fn settings_set(state: State<'_, AppState>, settings: Settings) -> Result<Settings, String> {
    let mut next = settings;
    next.chunk_mb = Some(next.chunk_mb.unwrap_or(settings::DEFAULT_CHUNK_MB).clamp(1, 64));
    next.part_mb = Some(next.part_mb.unwrap_or(settings::DEFAULT_PART_MB).min(4096));
    next.parallel = Some(
        next.parallel
            .unwrap_or(settings::DEFAULT_PARALLEL)
            .clamp(1, 16),
    );
    next.sync_parallel = Some(
        next.sync_parallel
            .unwrap_or(settings::DEFAULT_SYNC_PARALLEL)
            .clamp(1, 16),
    );
    next.relay_dir = next
        .relay_dir
        .map(|dir| dir.trim().to_string())
        .filter(|dir| !dir.is_empty());
    settings::save(&next)?;
    state.queue.set_parallel(next.parallel.unwrap_or(settings::DEFAULT_PARALLEL));
    *state.settings.lock().unwrap() = next.clone();
    Ok(next)
}

/// 默认导出目录：设置里的 exportDir（相对路径按当前目录算），否则 当前目录\导出。
#[tauri::command]
pub fn export_dir_default(state: State<'_, AppState>, base: String) -> String {
    let current = state.settings.lock().unwrap().clone();
    let base = Path::new(&base);
    settings::resolve_export_dir(&current, base)
        .to_string_lossy()
        .into_owned()
}

#[tauri::command]
pub fn transfer_encrypt(
    state: State<'_, AppState>,
    paths: Vec<String>,
    dest: String,
) -> Result<u64, String> {
    let inputs: Vec<PathBuf> = paths
        .into_iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect();
    if inputs.is_empty() {
        return Err("没有要加密的文件".to_string());
    }
    let dest = dest.trim();
    if dest.is_empty() {
        return Err("缺少加密目标目录".to_string());
    }
    std::fs::create_dir_all(dest).map_err(|e| format!("无法创建目标目录：{e}"))?;
    let current = state.settings.lock().unwrap().clone();
    let opts = EncryptOptions {
        chunk_size: current.chunk_mb.unwrap_or(settings::DEFAULT_CHUNK_MB).clamp(1, 64)
            * 1024
            * 1024,
    };
    let part_size = current.part_mb.unwrap_or(settings::DEFAULT_PART_MB) as u64 * 1024 * 1024;
    state.queue.push_encrypt(
        inputs,
        Destination::Local(PathBuf::from(dest)),
        state.root.duplicate(),
        opts,
        part_size,
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecryptReq {
    pub key: String,
    pub name: String,
    pub size: u64,
    /// 是否文件夹：文件夹会递归展开并在导出目录下保留原层级。
    #[serde(default)]
    pub is_dir: bool,
}

impl DecryptReq {
    fn into_item(self) -> DecryptItem {
        DecryptItem {
            key: self.key,
            name: self.name,
            size: self.size,
            is_dir: self.is_dir,
        }
    }
}

#[tauri::command]
pub fn transfer_decrypt(
    state: State<'_, AppState>,
    files: Vec<DecryptReq>,
    out_dir: String,
) -> Result<u64, String> {
    let out_dir = out_dir.trim();
    if out_dir.is_empty() {
        return Err("缺少导出目录".to_string());
    }
    let list: Vec<DecryptItem> = files.into_iter().map(DecryptReq::into_item).collect();
    state
        .queue
        .push_decrypt(list, Source::Local, PathBuf::from(out_dir), state.root.duplicate())
}

#[tauri::command]
pub fn transfer_snapshot(state: State<'_, AppState>) -> TransferSnapshot {
    state.queue.snapshot()
}

#[tauri::command]
pub fn transfer_cancel(state: State<'_, AppState>, id: u64) {
    state.queue.cancel(id);
}

#[tauri::command]
pub fn transfer_retry(state: State<'_, AppState>, id: u64) {
    state.queue.retry(id);
}

#[tauri::command]
pub fn transfer_remove(state: State<'_, AppState>, id: u64) {
    state.queue.remove(id);
}

#[tauri::command]
pub fn transfer_clear_finished(state: State<'_, AppState>) {
    state.queue.clear_finished();
}

#[tauri::command]
pub fn transfer_clear_all(state: State<'_, AppState>) {
    state.queue.clear_all();
}

#[tauri::command]
pub fn transfer_set_parallel(state: State<'_, AppState>, parallel: usize) {
    state.queue.set_parallel(parallel);
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoInfo {
    pub url: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
}

fn resolve_video_file(
    state: &AppState,
    key: &str,
) -> Result<(FileLoc, String, String, u64), String> {
    let loc = if key.starts_with('/') {
        let (plugin, indices, _, _) = active_remote_parts(state)?;
        let (_parent_key, parent_real, idx, pos) =
            remote::find_entry(&plugin, &indices, &state.root, key)?;
        FileLoc::Remote {
            plugin,
            parent: parent_real,
            entry: idx.entries[pos].clone(),
        }
    } else {
        let (parent, idx, pos) = index::find_local(Path::new(key), &state.root)?;
        FileLoc::Local {
            parent,
            entry: idx.entries[pos].clone(),
        }
    };
    let entry = loc.entry().clone();
    let mime = {
        let m = entry.mime_or_guess();
        if m.is_empty() {
            "application/octet-stream".to_string()
        } else {
            m
        }
    };
    Ok((loc, entry.name, mime, entry.size))
}

#[tauri::command(async)]
pub fn video_open(state: State<'_, AppState>, key: String) -> Result<VideoInfo, String> {
    let (loc, name, mime, size) = resolve_video_file(&state, &key)?;
    let file = loc.open(&state.root)?;
    let stream = LocalStream::from_file(file, &name, mime.clone())?;
    let url = stream.url().to_string();
    *state.video.lock().unwrap() = Some(stream);
    Ok(VideoInfo {
        url,
        name,
        mime,
        size,
    })
}

#[tauri::command]
pub fn video_close(state: State<'_, AppState>) {
    state.video.lock().unwrap().take();
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoThumbInfo {
    pub id: u32,
    pub url: String,
}

/// 给卡片视频缩略图开一条独立的临时本机明文流（前端 <video> 抽帧后调用 video_thumb_close 释放）。
#[tauri::command(async)]
pub fn video_thumb_open(
    state: State<'_, AppState>,
    key: String,
) -> Result<VideoThumbInfo, String> {
    let (loc, name, mime, _size) = resolve_video_file(&state, &key)?;
    let file = loc.open(&state.root)?;
    let stream = LocalStream::from_file(file, &name, mime)?;
    let id = state
        .video_thumb_seq
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let url = stream.url().to_string();
    let mut map = state.video_thumbs.lock().unwrap();
    if map.len() >= 8 {
        if let Some(old) = map.keys().next().copied() {
            map.remove(&old);
        }
    }
    map.insert(id, stream);
    Ok(VideoThumbInfo { id, url })
}

#[tauri::command]
pub fn video_thumb_close(state: State<'_, AppState>, id: u32) {
    state.video_thumbs.lock().unwrap().remove(&id);
}

// ───────── 网盘：账号、连接、登录、远程操作 ─────────

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountDto {
    pub channel: String,
    pub url: String,
    pub username: String,
    pub password: String,
    pub remark: String,
    pub login_name: String,
}

#[tauri::command]
pub fn accounts_list(state: State<'_, AppState>) -> Vec<AccountDto> {
    accounts::load(&state.root)
        .into_iter()
        .map(|a| AccountDto {
            channel: a.channel,
            url: a.url,
            username: a.username,
            password: a.password,
            remark: a.remark,
            login_name: a.login_name,
        })
        .collect()
}

/// 修改已保存账号的备注（WebDAV / 天翼通用；留空恢复默认显示名）。
#[tauri::command]
pub fn account_set_remark(url: String, remark: String) -> Result<(), String> {
    accounts::set_remark(&url, &remark)
}

#[tauri::command]
pub fn account_forget(url: String, username: String) -> Result<(), String> {
    accounts::forget(&url, &username)
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct RemoteLoginResult {
    /// connected / qr / captcha / expired / error
    pub status: String,
    pub image: Option<String>,
    pub url: Option<String>,
    pub username: Option<String>,
    pub message: Option<String>,
}

fn plugins_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("无法取得程序目录")?;
    Ok(dir.join("plugins"))
}


fn valid_channel_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn channel_data_dir(id: &str) -> Result<PathBuf, String> {
    let dir = settings::data_dir()
        .ok_or("无法取得程序数据目录")?
        .join(id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建插件数据目录失败：{e}"))?;
    Ok(dir)
}

/// 渠道元数据（来自插件 `hello`）：前端按它渲染页签与登录方式。
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ChannelInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub auth: fsc_plugin::AuthSpec,
}

/// 扫描 `plugins\fsc-*.exe` 并握手读取元数据（按文件大小 + 修改时间缓存，不必每次都拉进程）。
/// 未按协议 v2 提供完整元数据（id 不匹配 / 没有声明登录方式 / 握手失败）的 exe 不列出。
fn discover_channels(state: &AppState) -> Vec<ChannelInfo> {
    let Ok(dir) = plugins_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_exe = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("exe"))
            .unwrap_or(false);
        if !is_exe {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(id) = stem.strip_prefix("fsc-") else {
            continue;
        };
        if !valid_channel_id(id) {
            continue;
        }
        let Ok(md) = std::fs::metadata(&path) else { continue };
        let size = md.len();
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let cached = state.plugin_hellos.lock().unwrap().get(&path).cloned();
        let hello = match cached {
            Some((c_size, c_mtime, hello)) if c_size == size && c_mtime == mtime => hello,
            _ => {
                let Ok(data_dir) = channel_data_dir(id) else { continue };
                match Plugin::spawn_with_data_dir(&path, &data_dir) {
                    Ok(plugin) => {
                        let hello = plugin.hello().clone();
                        drop(plugin);
                        state
                            .plugin_hellos
                            .lock()
                            .unwrap()
                            .insert(path.clone(), (size, mtime, hello.clone()));
                        hello
                    }
                    Err(e) => {
                        eprintln!("[channels] 跳过插件 {}：{e}", path.display());
                        continue;
                    }
                }
            }
        };
        if hello.protocol != fsc_plugin::PROTOCOL_VERSION
            || hello.id != id
            || hello.auth.methods.is_empty()
        {
            continue;
        }
        out.push(ChannelInfo {
            id: hello.id,
            name: hello.name,
            version: hello.version,
            auth: hello.auth,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// 当前可用渠道列表（`plugins\fsc-*.exe` 握手成功且声明了登录方式的插件）。
#[tauri::command(async)]
pub fn channels_list(state: State<'_, AppState>) -> Vec<ChannelInfo> {
    discover_channels(&state)
}

fn find_channel_plugin(id: &str) -> Result<PathBuf, String> {
    if !valid_channel_id(id) {
        return Err("无效的渠道标识".to_string());
    }
    let path = plugins_dir()?.join(format!("fsc-{id}.exe"));
    if !path.is_file() {
        return Err(format!("渠道插件不存在：fsc-{id}.exe"));
    }
    Ok(path)
}

fn spawn_channel(id: &str) -> Result<Arc<Plugin>, String> {
    let path = find_channel_plugin(id)?;
    let data_dir = channel_data_dir(id)?;
    Plugin::spawn_with_data_dir(&path, &data_dir)
}

/// 通用登录后的收尾：建工作目录、保存账号（加密）、登记当前连接。
fn establish_channel_connection(
    state: &AppState,
    id: &str,
    plugin: Arc<Plugin>,
    account: &AccountSpec,
    login_name: Option<&str>,
) -> Result<RemoteLoginResult, String> {
    if account.url.trim().is_empty() {
        return Err("插件未返回账号地址".to_string());
    }
    let work_dir = remote::ensure_work_dir(&plugin)?;
    let key = account.url.clone();
    let saved = accounts::remember_in(&state.root, id, &key, &account.username, &account.password);
    if let Some(name) = login_name {
        let _ = accounts::set_login_name(&key, name);
    } else if let Some(name) = plugin.account_name() {
        let _ = accounts::set_login_name(&key, &name);
    }
    let indices = Arc::new(std::sync::Mutex::new(RemoteCache::default()));
    store_remote(
        state,
        RemoteConn {
            kind: id.to_string(),
            url: key.clone(),
            plugin,
            indices,
            work_dir,
        },
    );
    save_session(state);
    // 该空间可能正是重新启动时未能连上、被标记失败的恢复任务所等待的空间：连上后立即续跑。
    state.queue.kick();
    Ok(RemoteLoginResult {
        status: "connected".into(),
        image: None,
        url: Some(key),
        username: Some(account.username.clone()),
        message: saved.err(),
    })
}

/// 用已保存/已知凭据直接连接某渠道（无需多步登录时使用，也可用于点选已保存账号）。
#[tauri::command(async)]
pub fn channel_connect(
    state: State<'_, AppState>,
    id: String,
    account: AccountSpec,
) -> Result<RemoteLoginResult, String> {
    let plugin = spawn_channel(&id)?;
    plugin.connect_extra(
        &account.url,
        &account.username,
        &account.password,
        &account.extra,
    )?;
    establish_channel_connection(&state, &id, plugin, &account, None)
}

/// 从 WebView2 Cookie 库里按插件给的过滤条件收集 Cookie。
fn collect_webview_cookies(
    win: &tauri::WebviewWindow,
    filter: &fsc_plugin::ExtractCookies,
) -> Vec<fsc_plugin::CookieSpec> {
    win.cookies()
        .unwrap_or_default()
        .into_iter()
        .filter(|c| {
            let domain_ok = filter.domains.is_empty()
                || filter
                    .domains
                    .iter()
                    .any(|d| c.domain().map(|cd| cd.contains(d.as_str())).unwrap_or(false));
            let name_ok = filter.names.is_empty() || filter.names.iter().any(|n| n == c.name());
            domain_ok && name_ok
        })
        .map(|c| fsc_plugin::CookieSpec {
            name: c.name().to_string(),
            value: c.value().to_string(),
        })
        .collect()
}

fn prune_old_plugin_login_dirs() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("fsc-plugin-login-") {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs() > 86_400)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// 通用登录窗口（网页登录 / 滑块验证共用）：注入脚本、按前缀拦截成功/取消跳转、
/// 种入/取回 Cookie，窗口关闭后返回结果给插件。
fn run_generic_webview(
    app: &AppHandle,
    req: &fsc_plugin::WebviewRequest,
) -> Result<fsc_plugin::WebviewOutcome, String> {
    use std::sync::Mutex as StdMutex;
    struct Slot {
        url: Option<String>,
        cancelled: bool,
    }
    const LABEL: &str = "plugin-login";
    if let Some(old) = app.get_webview_window(LABEL) {
        let _ = old.close();
    }
    prune_old_plugin_login_dirs();
    let data_dir = std::env::temp_dir().join(format!("fsc-plugin-login-{}", now_millis()));
    let _ = std::fs::create_dir_all(&data_dir);
    let parsed: tauri::Url = req
        .url
        .parse()
        .map_err(|e| format!("登录地址无效：{e}"))?;
    let slot = Arc::new(StdMutex::new(Slot {
        url: None,
        cancelled: false,
    }));
    let success_prefix = req.success_url_prefix.clone();
    let cancel_prefix = req.cancel_url_prefix.clone();
    let slot_nav = slot.clone();
    let has_cookies = !req.cookies_in.is_empty();
    let initial_url: tauri::Url = if has_cookies {
        "about:blank".parse().unwrap_or(parsed.clone())
    } else {
        parsed.clone()
    };
    let title = req.title.clone();
    let width = req.width.unwrap_or(520.0);
    let height = req.height.unwrap_or(720.0);
    let init_script = req.init_script.clone();
    let dir_for_build = data_dir.clone();
    let app_build = app.clone();
    let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
    app.run_on_main_thread(move || {
        let mut builder = WebviewWindowBuilder::new(&app_build, LABEL, WebviewUrl::External(initial_url))
            .title(&title)
            .inner_size(width, height)
            .min_inner_size(360.0, 480.0)
            .center()
            .data_directory(dir_for_build)
            .incognito(true);
        if let Some(script) = init_script {
            builder = builder.initialization_script(script);
        }
        let result = builder
            .on_navigation(move |url| {
                let text = url.as_str();
                if let Some(prefix) = &cancel_prefix {
                    if text.starts_with(prefix) {
                        slot_nav.lock().unwrap().cancelled = true;
                        return false;
                    }
                }
                if let Some(prefix) = &success_prefix {
                    if text.starts_with(prefix) {
                        slot_nav.lock().unwrap().url = Some(text.to_string());
                        return false;
                    }
                }
                true
            })
            .build()
            .map(|_| ())
            .map_err(|e| e.to_string());
        let _ = tx.send(result);
    })
    .map_err(|e| format!("调度登录窗口失败：{e}"))?;
    rx.recv()
        .map_err(|_| "打开登录窗口失败".to_string())??;
    let win = app
        .get_webview_window(LABEL)
        .ok_or_else(|| "登录窗口未能创建".to_string())?;
    if has_cookies {
        for c in &req.cookies_in {
            let cookie = tauri::webview::Cookie::build((c.name.as_str(), c.value.as_str()))
                .domain(c.domain.as_str())
                .path("/")
                .secure(true)
                .build();
            let _ = win.set_cookie(cookie);
        }
        let _ = win.navigate(parsed);
    }
    let started = std::time::Instant::now();
    let mut outcome = fsc_plugin::WebviewOutcome {
        cancelled: false,
        url: String::new(),
        cookies: Vec::new(),
    };
    // 滑块验证模式：等页面加载完先拍一次 Cookie 基线，之后出现新增/变化即认为验证通过。
    let snapshot_cookies = || -> std::collections::HashMap<String, String> {
        win.cookies()
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.name().to_string(), c.value().to_string()))
            .collect()
    };
    let mut baseline: Option<std::collections::HashMap<String, String>> = None;
    loop {
        if started.elapsed() > Duration::from_secs(240) {
            let _ = win.close();
            let _ = std::fs::remove_dir_all(&data_dir);
            return Err("登录窗口等待超时".to_string());
        }
        {
            let s = slot.lock().unwrap();
            if s.cancelled {
                outcome.cancelled = true;
                break;
            }
            if let Some(url) = &s.url {
                outcome.url = url.clone();
                break;
            }
        }
        if req.success_on_cookie_change {
            if started.elapsed() >= Duration::from_millis(2200) {
                let now_cookies = snapshot_cookies();
                match &baseline {
                    None => baseline = Some(now_cookies),
                    Some(base) => {
                        let changed = now_cookies
                            .iter()
                            .any(|(k, v)| base.get(k).map(|old| old != v).unwrap_or(true));
                        if changed {
                            outcome.url = win.url().map(|u| u.to_string()).unwrap_or_default();
                            if let Some(filter) = &req.extract_cookies {
                                outcome.cookies = collect_webview_cookies(&win, filter);
                            }
                            let _ = win.close();
                            let _ = std::fs::remove_dir_all(&data_dir);
                            return Ok(outcome);
                        }
                    }
                }
            }
        }
        if !req.success_cookie_names.is_empty() {
            let cookies = win.cookies().unwrap_or_default();
            let all_present = req.success_cookie_names.iter().all(|name| {
                cookies
                    .iter()
                    .any(|c| c.name() == name && !c.value().is_empty())
            });
            if all_present {
                outcome.url = win.url().map(|u| u.to_string()).unwrap_or_default();
                if let Some(filter) = &req.extract_cookies {
                    outcome.cookies = collect_webview_cookies(&win, filter);
                }
                let _ = win.close();
                let _ = std::fs::remove_dir_all(&data_dir);
                return Ok(outcome);
            }
        }
        if app.get_webview_window(LABEL).is_none() {
            // 用户手动关闭窗口：按取消处理
            outcome.cancelled = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if !outcome.cancelled {
        if let Some(filter) = &req.extract_cookies {
            outcome.cookies = collect_webview_cookies(&win, filter);
        }
    }
    let _ = win.close();
    let _ = std::fs::remove_dir_all(&data_dir);
    Ok(outcome)
}

/// 通用登录操作：按渠道元数据声明的 op 调插件 `auth`；插件返回 `need_webview` 时由宿主
/// 跑通用登录窗口并把结果通过 `webview_result` 回给插件，直至得到终态。
/// `connected` 时自动提升会话进程、建工作目录、加密保存账号并登记连接。
#[tauri::command(async)]
pub fn channel_auth(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    op: String,
    params: serde_json::Value,
) -> Result<AuthReply, String> {
    let epoch = state
        .login_epoch
        .load(std::sync::atomic::Ordering::SeqCst);
    let plugin = {
        let existing = state.auth_sessions.lock().unwrap().get(&id).cloned();
        match existing {
            Some(plugin) if plugin.alive() => plugin,
            _ => {
                let plugin = spawn_channel(&id)?;
                state
                    .auth_sessions
                    .lock()
                    .unwrap()
                    .insert(id.clone(), plugin.clone());
                plugin
            }
        }
    };
    let call_plugin = |op: &str, params: serde_json::Value| -> Result<AuthReply, String> {
        let raw = plugin.auth(op, params)?;
        serde_json::from_value(raw).map_err(|e| format!("插件认证回执无效：{e}"))
    };
    let mut reply = match call_plugin(&op, params) {
        Ok(reply) => reply,
        Err(e) => {
            if !plugin.alive() {
                state.auth_sessions.lock().unwrap().remove(&id);
            }
            return Err(e);
        }
    };
    let mut steps = 0;
    while reply.status == "need_webview" {
        steps += 1;
        if steps > 4 {
            state.auth_sessions.lock().unwrap().remove(&id);
            return Err("网页登录步骤过多".to_string());
        }
        let req = reply
            .webview
            .clone()
            .ok_or("插件要求网页登录但未提供窗口参数")?;
        let outcome = run_generic_webview(&app, &req)?;
        if state
            .login_epoch
            .load(std::sync::atomic::Ordering::SeqCst)
            != epoch
        {
            return Err("已取消登录".to_string());
        }
        let payload = serde_json::to_value(&outcome).map_err(|e| e.to_string())?;
        reply = match call_plugin(fsc_plugin::auth_op::WEBVIEW_RESULT, payload) {
            Ok(reply) => reply,
            Err(e) => {
                if !plugin.alive() {
                    state.auth_sessions.lock().unwrap().remove(&id);
                }
                return Err(e);
            }
        };
    }
    if state
        .login_epoch
        .load(std::sync::atomic::Ordering::SeqCst)
        != epoch
    {
        return Err("已取消登录".to_string());
    }
    if reply.status == "connected" {
        let account = reply
            .account
            .clone()
            .ok_or("插件回执 connected 但缺少账号信息")?;
        state.auth_sessions.lock().unwrap().remove(&id);
        plugin.connect_extra(
            &account.url,
            &account.username,
            &account.password,
            &account.extra,
        )?;
        establish_channel_connection(&state, &id, plugin, &account, reply.login_name.as_deref())?;
    }
    Ok(reply)
}

/// 取消当前渠道的通用登录：关闭登录窗口、丢弃保留的认证插件进程并使旧请求结果失效。
#[tauri::command(async)]
pub fn channel_auth_cancel(app: AppHandle, state: State<'_, AppState>, id: String) {
    if let Some(win) = app.get_webview_window("plugin-login") {
        let _ = win.close();
    }
    state.auth_sessions.lock().unwrap().remove(&id);
    state
        .login_epoch
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}


fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}


#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSpaceDto {
    pub url: String,
    pub kind: String,
    pub work_dir: String,
}

#[tauri::command]
pub fn remote_connections(state: State<'_, AppState>) -> Vec<RemoteSpaceDto> {
    let mut out: Vec<RemoteSpaceDto> = state
        .remotes
        .lock()
        .unwrap()
        .values()
        .map(|conn| RemoteSpaceDto {
            url: conn.url.clone(),
            kind: conn.kind.clone(),
            work_dir: conn.work_dir.clone(),
        })
        .collect();
    out.sort_by(|a, b| a.kind.cmp(&b.kind).then(a.url.cmp(&b.url)));
    out
}

#[tauri::command]
pub fn remote_activate(state: State<'_, AppState>, url: Option<String>) -> Result<(), String> {
    match url {
        Some(key) => {
            if !state.remotes.lock().unwrap().contains_key(&key) {
                return Err("该网盘连接已断开，请重新连接".to_string());
            }
            *state.active_remote.lock().unwrap() = Some(key);
        }
        None => {
            *state.active_remote.lock().unwrap() = None;
        }
    }
    save_session(&state);
    Ok(())
}

/// 只移除当前进程里的连接实例（不删账号凭据/令牌），下次仍可从已保存账号重新连接。
#[tauri::command]
pub fn remote_connection_close(state: State<'_, AppState>, url: String) {
    let removed = state.remotes.lock().unwrap().remove(&url);
    if let Some(conn) = &removed {
        let _ = crate::totals::flush_for(&conn.plugin);
        crate::totals::unregister(&conn.plugin);
    }
    {
        let mut active = state.active_remote.lock().unwrap();
        if active.as_deref() == Some(url.as_str()) {
            *active = None;
        }
    }
    save_session(&state);
}

/// 用系统默认浏览器打开外部链接（登录面板里的提示链接等；只允许 http/https）。
#[tauri::command(async)]
pub fn open_external(url: String) -> Result<(), String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err("只允许打开 http/https 链接".to_string());
    }
    ops::spawn_open(Path::new(trimmed))
}

// ───────── 单向镜像同步（1→N） ─────────

#[tauri::command(async)]
pub fn sync_list(state: State<'_, AppState>) -> Vec<crate::sync::SyncTaskView> {
    state.sync.list()
}

#[tauri::command(async)]
pub fn sync_save(
    state: State<'_, AppState>,
    task: crate::sync::SyncTask,
) -> Result<crate::sync::SyncTaskView, String> {
    state.sync.save_task(task)
}

#[tauri::command(async)]
pub fn sync_delete(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.sync.delete_task(&id)
}

#[tauri::command(async)]
pub fn sync_run_now(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.sync.run_now(&id)
}

#[tauri::command(async)]
pub fn sync_cancel(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.sync.cancel(&id)
}

/// 当前会话快照：激活的网盘 url 与已连接空间列表（前端挂载时查询，配合 `session://restored` 事件避免漏事件）。
#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct SessionView {
    pub active: Option<String>,
    pub connected: Vec<String>,
}

#[tauri::command]
pub fn remote_session(state: State<'_, AppState>) -> SessionView {
    let mut connected: Vec<String> = state.remotes.lock().unwrap().keys().cloned().collect();
    connected.sort();
    let active = state
        .active_remote
        .lock()
        .unwrap()
        .clone()
        .filter(|url| connected.contains(url));
    SessionView { active, connected }
}

/// 启动时按 data\session.json 静默重连上次的网盘空间并恢复上次激活的空间：
/// 用已保存账号的凭据/插件自持令牌直接 connect，全程不弹任何窗口；单个账号失效只跳过该空间。
/// 结束后发 `session://restored` 事件通知前端回到上次空间，并唤醒等待网盘连接的恢复任务。
pub fn restore_remote_session(app: AppHandle) {
    std::thread::spawn(move || {
        let state = app.state::<AppState>();
        let saved = session::load();
        if !saved.urls.is_empty() {
            let accounts = accounts::load(&state.root);
            // 待重连任务：每个账号（插件 spawn + 连接校验）互不依赖，并行重连缩短启动等待。
            let mut jobs: Vec<(String, String, String, String)> = Vec::new();
            for url in &saved.urls {
                if state.remotes.lock().unwrap().contains_key(url) {
                    continue;
                }
                let Some(acc) = accounts.iter().find(|a| &a.url == url) else {
                    continue;
                };
                let channel = if acc.channel.trim().is_empty() {
                    accounts::channel_of(url)
                } else {
                    acc.channel.clone()
                };
                jobs.push((url.clone(), channel, acc.username.clone(), acc.password.clone()));
            }
            let app_state: &AppState = &state;
            std::thread::scope(|scope| {
                for (url, channel, username, password) in &jobs {
                    scope.spawn(move || {
                        let Ok(plugin) = spawn_channel(channel) else {
                            return;
                        };
                        if let Err(e) = plugin.connect_extra(url, username, password, "") {
                            eprintln!("[会话] 重连网盘空间失败 {url}：{e}");
                            return;
                        }
                        let Ok(work_dir) = remote::ensure_work_dir(&plugin) else {
                            return;
                        };
                        let conn = RemoteConn {
                            kind: channel.clone(),
                            url: url.clone(),
                            plugin,
                            indices: Arc::new(std::sync::Mutex::new(RemoteCache::default())),
                            work_dir,
                        };
                        let _ = crate::totals::register(
                            &conn.plugin,
                            app_state.root.duplicate(),
                            &conn.work_dir,
                        );
                        app_state
                            .remotes
                            .lock()
                            .unwrap()
                            .insert(url.clone(), conn);
                    });
                }
            });
        }
        let mut connected: Vec<String> = state.remotes.lock().unwrap().keys().cloned().collect();
        connected.sort();
        // 以磁盘上最新的 active 为准（恢复期间用户可能已手动切到本机/其他空间）：只在仍空闲时恢复。
        let preferred = session::load().active.filter(|u| connected.contains(u));
        let active = {
            let mut current = state.active_remote.lock().unwrap();
            if current.is_none() {
                *current = preferred;
            }
            current.clone()
        };
        session::save(&session::Session {
            active: active.clone(),
            urls: connected.clone(),
        });
        // 依赖网盘空间的恢复任务：已连上的空间由 kick 续跑；仍未连上的标记失败（保留参数可重试）。
        state.queue.kick();
        state.queue.fail_unresolved();
        let _ = app.emit(
            "session://restored",
            SessionView {
                active,
                connected,
            },
        );
    });
}


#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteListResult {
    pub dir: String,
    pub display_dir: String,
    pub parent: Option<String>,
    pub entries: Vec<EntryDto>,
}

#[tauri::command(async)]
pub fn remote_list(
    state: State<'_, AppState>,
    path: Option<String>,
    refresh: Option<bool>,
) -> Result<RemoteListResult, String> {
    let (plugin, indices, work_dir, _) = active_remote_parts(&state)?;
    if refresh.unwrap_or(false) {
        // 手动刷新：清宿主侧索引缓存、目录列表结果缓存，并让插件丢弃内部缓存；否则外部对网盘的改动
        // （如重命名目录、页面上传）在插件进程存活期间会被旧映射/旧列表挡住。
        {
            let mut cache = indices.lock().unwrap();
            cache.indices.clear();
            cache.listings.clear();
            cache.reconcile_at.clear();
            cache.refs = None;
        }
        let _ = plugin.refresh();
    }
    let path = match path {
        Some(p) if !p.trim().is_empty() => remote::normalize_remote(&p)?,
        _ => work_dir.clone(),
    };
    let path = if path == "/" { work_dir.clone() } else { path };
    // 带目录结果缓存：TTL 内重复进入同一目录零网盘请求（直接返回上次结果，重新注册缩略图即可）。
    let (rows, real_dir) = remote::list_remote_cached(&plugin, &indices, &state.root, &path)?;
    state.thumbs.reset_registry();
    let mut out = Vec::with_capacity(rows.len());
    for entry in rows {
        let is_dir = entry.kind == EntryKind::Dir;
        let key = entry.remote_key(&path);
        let mime = if is_dir {
            String::new()
        } else {
            entry.mime_or_guess()
        };
        let kind = if is_dir {
            "dir"
        } else {
            ops::media_kind(&mime, &entry.name)
        };
        let thumb_id = if kind == "image" || kind == "video" {
            let id = thumbnail::id_for(Path::new(&key), entry.size, entry.mtime);
            state.thumbs.register(
                id.clone(),
                FileLoc::Remote {
                    plugin: plugin.clone(),
                    parent: real_dir.clone(),
                    entry: entry.clone(),
                },
            );
            Some(id)
        } else {
            None
        };
        out.push(EntryDto {
            key,
            name: entry.name,
            is_dir,
            size: if is_dir {
                entry.dir_size.unwrap_or(0)
            } else {
                entry.size
            },
            mtime: entry.mtime,
            mime,
            kind,
            thumb_id,
        });
    }
    let parent = if path == work_dir {
        None
    } else {
        Some(match path.rfind('/') {
            Some(0) | None => work_dir.clone(),
            Some(index) => path[..index].to_string(),
        })
    };
    let display_dir = remote::display_path(&plugin, &indices, &state.root, &path);
    // 对账/同步过程若有大小表变更，列目录完成后统一写一次 .fsctotals（无变更不写）。
    let _ = crate::totals::flush_for(&plugin);
    Ok(RemoteListResult {
        dir: path,
        display_dir,
        parent,
        entries: out,
    })
}

#[tauri::command(async)]
pub fn remote_read_text(state: State<'_, AppState>, key: String) -> Result<TextPreview, String> {
    let (plugin, indices, _, _) = active_remote_parts(&state)?;
    let (text, truncated) = remote::read_text_remote(&plugin, &indices, &state.root, &key)?;
    Ok(TextPreview { text, truncated })
}

#[tauri::command(async)]
pub fn remote_rename_entry(
    state: State<'_, AppState>,
    key: String,
    is_dir: bool,
    new_name: String,
) -> Result<String, String> {
    let (plugin, indices, _, _) = active_remote_parts(&state)?;
    remote::rename_remote(&plugin, &indices, &state.root, &key, is_dir, &new_name)
}

#[tauri::command(async)]
pub fn remote_delete_entries(
    state: State<'_, AppState>,
    items: Vec<DeleteReq>,
) -> Result<String, String> {
    let (plugin, indices, _, _) = active_remote_parts(&state)?;
    let pairs: Vec<(String, bool)> = items.into_iter().map(|i| (i.key, i.is_dir)).collect();
    remote::delete_remote(&plugin, &indices, &state.root, &pairs)
}

#[tauri::command(async)]
pub fn remote_create_dir(
    state: State<'_, AppState>,
    parent: String,
    name: String,
) -> Result<String, String> {
    let (plugin, indices, _, _) = active_remote_parts(&state)?;
    remote::create_dir_remote(&plugin, &indices, &state.root, &parent, &name)
}

#[tauri::command(async)]
pub fn remote_open_with_system(
    state: State<'_, AppState>,
    key: String,
    name: String,
) -> Result<String, String> {
    let (plugin, indices, _, _) = active_remote_parts(&state)?;
    remote::open_with_system_remote(&plugin, &indices, &state.root, &key, &name)
}

// ───────── 剪贴板：同网盘索引移动 / 经中转复制到当前网盘 ─────────

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ClipItemReq {
    pub key: String,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipPayload {
    /// copy / cut
    pub mode: String,
    /// 来源空间 url；本机空间为空串
    pub source_url: String,
    pub items: Vec<ClipItemReq>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PasteResult {
    /// true = 已加入传输队列（异步）；false = 已即时完成（同网盘剪切只改索引）
    pub queued: bool,
    pub job_id: Option<u64>,
    pub message: String,
}

fn relay_dir_of(state: &AppState) -> PathBuf {
    let settings = state.settings.lock().unwrap().clone();
    settings::relay_dir(&settings)
}

fn copy_job_title(verb: &str, items: &[RelayItem]) -> String {
    if items.len() == 1 {
        format!("{verb} {}", items[0].name)
    } else {
        format!("{verb} {} 项", items.len())
    }
}

/// 粘贴剪贴板条目：目标可以是本机目录（`dest_remote=false`）或当前网盘的某个目录。
/// - 同一网盘内剪切：同步只改两份索引（零流量）；
/// - 其余组合（同网盘复制、跨网盘、本机↔网盘）：进入传输队列，密文经中转路径搬运；
///   剪切在目标索引全部落盘后才删除来源条目。
#[tauri::command(async)]
pub fn clipboard_paste(
    state: State<'_, AppState>,
    clip: ClipPayload,
    dest_dir: String,
    dest_remote: bool,
) -> Result<PasteResult, String> {
    if clip.items.is_empty() {
        return Err("剪贴板是空的".to_string());
    }
    let mode = match clip.mode.as_str() {
        "copy" => CopyMode::Copy,
        "cut" => CopyMode::Cut,
        other => return Err(format!("不支持的剪贴板操作：{other}")),
    };
    let items: Vec<RelayItem> = clip
        .items
        .iter()
        .map(|i| RelayItem {
            key: i.key.clone(),
            name: i.name.clone(),
            size: i.size,
            is_dir: i.is_dir,
        })
        .collect();
    let source_is_local = clip.source_url.is_empty() || clip.source_url == "local";
    let verb = if mode == CopyMode::Copy { "复制" } else { "移动" };
    let relay_dir = relay_dir_of(&state);

    if dest_remote {
        let (dest_plugin, dest_indices, work_dir, dest_url) = active_remote_parts(&state)?;
        let dest_key = match remote::normalize_remote(&dest_dir)? {
            d if d == "/" => work_dir.clone(),
            d => d,
        };
        // 同一网盘：剪切=索引移动、复制=索引复制（都只改索引、共享物理内容，零流量即时完成）。
        if !source_is_local && clip.source_url == dest_url {
            let message = if mode == CopyMode::Cut {
                copy::move_remote_items(&dest_plugin, &dest_indices, &state.root, &items, &dest_key)?
            } else {
                copy::copy_remote_items(&dest_plugin, &dest_indices, &state.root, &items, &dest_key)?
            };
            return Ok(PasteResult {
                queued: false,
                job_id: None,
                message,
            });
        }
        let source = if source_is_local {
            RelaySource::Local
        } else if clip.source_url == dest_url {
            RelaySource::Remote {
                url: clip.source_url.clone(),
                plugin: dest_plugin.clone(),
                indices: dest_indices.clone(),
            }
        } else {
            lookup_remote_source(&state, &clip.source_url)?
        };
        let title = copy_job_title(verb, &items);
        let target = format!("{dest_url}{dest_key}");
        let spec = RelaySpec {
            source,
            dest: RelayDest::Remote {
                url: dest_url.clone(),
                plugin: dest_plugin,
                dir_key: dest_key,
                indices: dest_indices,
            },
            items,
            mode,
            relay_dir,
            root: state.root.duplicate(),
        };
        let job_id = state.queue.push_copy(spec, title, target)?;
        return Ok(PasteResult {
            queued: true,
            job_id: Some(job_id),
            message: format!("已加入{verb}队列"),
        });
    }

    // 本机目标目录
    let dest_path = PathBuf::from(dest_dir.trim());
    if dest_dir.trim().is_empty() {
        return Err("缺少粘贴目标目录".to_string());
    }
    // 本机内部粘贴：优先走索引级复制/移动（移动=同卷 rename 瞬时；复制=硬链接共享密文，删除仅减链接引用）。
    if source_is_local {
        let pairs: Vec<(String, bool)> = items.iter().map(|i| (i.key.clone(), i.is_dir)).collect();
        if let Some(message) = crate::ops::index_transfer_local(
            &pairs,
            &dest_path,
            mode == CopyMode::Cut,
            &state.root,
        )? {
            return Ok(PasteResult {
                queued: false,
                job_id: None,
                message,
            });
        }
        // 需要退回（跨卷等）：继续走中转复制队列。
    }
    let source = if source_is_local {
        RelaySource::Local
    } else {
        lookup_remote_source(&state, &clip.source_url)?
    };
    let title = copy_job_title(verb, &items);
    let target = dest_path.to_string_lossy().into_owned();
    let spec = RelaySpec {
        source,
        dest: RelayDest::Local { dir: dest_path },
        items,
        mode,
        relay_dir,
        root: state.root.duplicate(),
    };
    let job_id = state.queue.push_copy(spec, title, target)?;
    Ok(PasteResult {
        queued: true,
        job_id: Some(job_id),
        message: format!("已加入{verb}队列"),
    })
}

fn lookup_remote_source(state: &AppState, source_url: &str) -> Result<RelaySource, String> {
    let guard = state.remotes.lock().unwrap();
    let conn = guard
        .get(source_url)
        .ok_or_else(|| "来源网盘空间已断开，请重新连接后再粘贴".to_string())?;
    Ok(RelaySource::Remote {
        url: source_url.to_string(),
        plugin: conn.plugin.clone(),
        indices: conn.indices.clone(),
    })
}

#[tauri::command(async)]
pub fn transfer_encrypt_remote(
    state: State<'_, AppState>,
    paths: Vec<String>,
    dir: String,
) -> Result<u64, String> {
    let inputs: Vec<PathBuf> = paths
        .into_iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect();
    if inputs.is_empty() {
        return Err("没有要加密的文件".to_string());
    }
    let (plugin, indices, _, url) = active_remote_parts(&state)?;
    let current = state.settings.lock().unwrap().clone();
    let opts = EncryptOptions {
        chunk_size: current.chunk_mb.unwrap_or(settings::DEFAULT_CHUNK_MB).clamp(1, 64)
            * 1024
            * 1024,
    };
    let mut part_size = current.part_mb.unwrap_or(settings::DEFAULT_PART_MB) as u64 * 1024 * 1024;
    // 渠道插件可声明物理分片大小上限（如蓝奏云 100MiB）：设置值 0=不拆分时按上限拆，否则取较小值。
    if let Some(limit_mb) = plugin.max_part_mb() {
        let limit = limit_mb as u64 * 1024 * 1024;
        part_size = if part_size == 0 {
            limit
        } else {
            part_size.min(limit)
        };
    }
    let dest = Destination::Remote {
        plugin,
        url,
        dir: remote::normalize_remote(&dir)?,
        indices,
    };
    state.queue.push_encrypt(
        inputs,
        dest,
        state.root.duplicate(),
        opts,
        part_size,
    )
}

#[tauri::command(async)]
pub fn transfer_decrypt_remote(
    state: State<'_, AppState>,
    files: Vec<DecryptReq>,
    out_dir: String,
) -> Result<u64, String> {
    let out_dir = out_dir.trim();
    if out_dir.is_empty() {
        return Err("缺少导出目录".to_string());
    }
    let (plugin, _, _, url) = active_remote_parts(&state)?;
    let list: Vec<DecryptItem> = files.into_iter().map(DecryptReq::into_item).collect();
    state.queue.push_decrypt(
        list,
        Source::Remote { plugin, url },
        PathBuf::from(out_dir),
        state.root.duplicate(),
    )
}

// ───────── 蓝奏云：内嵌官网登录并提取 Cookie ─────────


// ───────── 阿里云盘：内嵌官方网页登录并直连官方接口 ─────────


/// 各渠道登录令牌统一存放：`data/<渠道>/<账号标识>.tok`
/// （用内置根密钥加密，AAD 绑定渠道 + 文件名标识；旧版明文 JSON 由 upgrade_plaintext_tokens 迁移）。
/// 渠道目录名：tianyi / lanzou / aliyun / quark（天翼由插件自持加密格式）。
fn channel_token_dir(channel: &str) -> Result<PathBuf, String> {
    let dir = settings::data_dir()
        .ok_or("无法取得程序目录")?
        .join(channel);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建数据目录失败：{e}"))?;
    Ok(dir)
}

fn safe_token_id(id: &str, what: &str) -> Result<String, String> {
    let safe: String = id
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
        .collect();
    if safe.is_empty() || safe == "." || safe == ".." {
        return Err(format!("无效的{what}标识"));
    }
    Ok(safe)
}

fn channel_token_path(channel: &str, id: &str, what: &str) -> Result<PathBuf, String> {
    Ok(channel_token_dir(channel)?.join(format!("{}.tok", safe_token_id(id, what)?)))
}

/// 把旧版散落在 `data/` 根目录的令牌文件迁移到统一的 `data/<渠道>/<标识>.tok`。
pub fn migrate_legacy_token_files() {
    let Some(root) = settings::data_dir() else {
        return;
    };
    let move_to = |channel: &str, id: &str, legacy: &Path| {
        let Ok(target) = channel_token_path(channel, id, "账号") else {
            return;
        };
        if target != legacy {
            if !target.exists() {
                if std::fs::rename(legacy, &target).is_err() {
                    if let Ok(bytes) = std::fs::read(legacy) {
                        if std::fs::write(&target, bytes).is_ok() {
                            let _ = std::fs::remove_file(legacy);
                        }
                    }
                }
            } else {
                let _ = std::fs::remove_file(legacy);
            }
        }
    };
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("aliyun-token-") && name.ends_with(".json") {
                let uid = &name["aliyun-token-".len()..name.len() - ".json".len()];
                move_to("aliyun", uid, &entry.path());
            } else if name.starts_with("quark-token-") && name.ends_with(".json") {
                let uid = &name["quark-token-".len()..name.len() - ".json".len()];
                move_to("quark", uid, &entry.path());
            }
        }
    }
    // quark-session.json（旧版扫码/网盘登录会话）：{uid, cookie} → data/quark/<uid>.tok
    let quark_session = root.join("quark-session.json");
    if quark_session.exists() {
        if let Ok(text) = std::fs::read_to_string(&quark_session) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                let uid = v.get("uid").and_then(|x| x.as_str()).unwrap_or("");
                if !uid.is_empty() {
                    move_to("quark", uid, &quark_session);
                }
            }
        }
        let _ = std::fs::remove_file(&quark_session);
    }
    // lanzou-session.json：{ylogin, phpdisk_info} → data/lanzou/<ylogin>.tok
    let lanzou_session = root.join("lanzou-session.json");
    if lanzou_session.exists() {
        if let Ok(text) = std::fs::read_to_string(&lanzou_session) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                let ylogin = v.get("ylogin").and_then(|x| x.as_str()).unwrap_or("");
                if !ylogin.is_empty() {
                    move_to("lanzou", ylogin, &lanzou_session);
                }
            }
        }
        let _ = std::fs::remove_file(&lanzou_session);
    }
}


// ───────── 夸克网盘：内嵌官方网页登录并提取 Cookie ─────────


// ───────── 夸克网盘原生登录：短信验证码（程序内滑块验证）、夸克 App 扫码、微信扫码 ─────────


/// 根密钥：优先 FSC_ROOT_KEY 环境变量（64 位十六进制），否则内置根密钥。
pub fn load_root_key() -> RootKey {
    if let Ok(hex) = std::env::var("FSC_ROOT_KEY") {
        let hex = hex.trim();
        if hex.len() == 64 {
            let mut bytes = [0u8; 32];
            let mut ok = true;
            for (i, b) in bytes.iter_mut().enumerate() {
                match u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16) {
                    Ok(v) => *b = v,
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                return RootKey::from_bytes(bytes);
            }
        }
        eprintln!("FSC_ROOT_KEY 无效（需 64 位十六进制），改用内置根密钥");
    }
    fsc_core::builtin_root_key()
}
