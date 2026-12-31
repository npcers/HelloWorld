//! 单向镜像同步（1 源 → N 目标）：任意位置之间做精确镜像，不保留版本历史。
//!
//! 位置类型：
//! - `Plain { dir }`：本机明文目录（可作源或目标）；
//! - `Local { dir }`：本机加密目录（FSC 目录索引，可作源或目标）；
//! - `Remote { url, sub }`：网盘加密空间的工作目录下相对目录（`sub` 空=工作目录根，可作源或目标）。
//!
//! 每次运行：扫描源得到清单，对每个目标扫描其目录树，比较（同名同类型且大小+秒级 mtime 相同视为未变）后
//! 复制/覆盖变化的文件、创建缺失目录、删除目标里多余条目（镜像）；源侧读取/索引失败的路径受保护，
//! 不删目标对应项。先完成全部复制再做删除；每个文件的所有目标全部成功后才删除中转文件
//! （失败则保留，下次复用）。定时由后台线程按「每 N 分钟（1~1440）/ 每天 HH:MM[:SS]」触发，不做实时监听。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fsc_core::{guess_mime, random_name, EntryKind, ReadAt, RootKey};
use fsc_plugin::Plugin;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::index::{self, IndexEntry, IndexFile, RemoteCache};
use crate::remote;
use crate::settings;
use crate::state::AppState;

const MAX_DEPTH: usize = 64;
const COPY_BUF: usize = 256 * 1024;
const CANCELLED: &str = "已取消";

// ───────────────────────── 模型 ─────────────────────────

/// 同步位置（只支持加密空间）：`Local` 本机空间（本机加密目录）、`Remote` 网盘空间（网盘加密工作目录下的相对目录）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncLoc {
    /// 本机空间：本机加密目录（含 `.fscindex`；空目录视为空加密目录）
    Local { dir: String },
    /// 网盘空间：`url` 为账号 url，`sub` 为工作目录 `/云上时光` 下的相对目录（空=工作目录根）
    Remote {
        url: String,
        #[serde(default)]
        sub: String,
    },
}

impl SyncLoc {
    fn remote_url(&self) -> Option<&str> {
        match self {
            SyncLoc::Remote { url, .. } if !url.trim().is_empty() => Some(url.as_str()),
            _ => None,
        }
    }
    fn same(&self, other: &SyncLoc) -> bool {
        match (self, other) {
            (SyncLoc::Local { dir: a }, SyncLoc::Local { dir: b }) => norm_path(a) == norm_path(b),
            (
                SyncLoc::Remote { url: ua, sub: sa },
                SyncLoc::Remote { url: ub, sub: sb },
            ) => ua.trim() == ub.trim() && norm_sub(sa) == norm_sub(sb),
            _ => false,
        }
    }
}

fn norm_path(p: &str) -> String {
    let s = p.trim().replace('\\', "/");
    let s = s.trim_end_matches('/').to_string();
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s
    }
}

fn norm_sub(s: &str) -> String {
    s.trim()
        .split(['/', '\\'])
        .filter(|x| !x.is_empty() && *x != ".")
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SyncTask {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub source: SyncLoc,
    pub targets: Vec<SyncLoc>,
    /// 每 N 分钟触发一次（None=不用该规则）
    pub interval_minutes: Option<u64>,
    /// 每天 HH:MM[:SS] 触发（None=不用该规则）
    pub daily_at: Option<String>,
    pub created_at: i64,
}

impl Default for SyncTask {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "镜像任务".to_string(),
            enabled: true,
            source: SyncLoc::Local {
                dir: String::new(),
            },
            targets: Vec::new(),
            interval_minutes: Some(60),
            daily_at: None,
            created_at: 0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct TargetStat {
    pub label: String,
    pub copied: usize,
    pub deleted: usize,
    pub failed: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct LastRun {
    /// 运行结束时间（Unix 秒）
    pub at: i64,
    /// done / failed / cancelled
    pub status: String,
    pub summary: String,
    pub copied: usize,
    pub skipped: usize,
    pub deleted: usize,
    pub failed: usize,
    pub first_error: Option<String>,
    pub per_target: Vec<TargetStat>,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct SyncProgress {
    pub label: String,
    pub done: u64,
    pub total: u64,
    pub files_done: usize,
    pub files_total: usize,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SyncTaskView {
    pub task: SyncTask,
    pub running: bool,
    pub waiting_for: Option<String>,
    pub progress: Option<SyncProgress>,
    pub next_run_at: Option<i64>,
    pub last: Option<LastRun>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
struct TaskState {
    last: Option<LastRun>,
    relays: Vec<RelayRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RelayRecord {
    rel: String,
    size: u64,
    mtime: i64,
    /// 来源签名（明文源=size+mtime；加密源=size+mtime+各分片物理名），变了就不复用中转
    sig: String,
    dir: String,
    /// 各中转分片文件的密文字节数（下标即 part 序号）
    part_sizes: Vec<u64>,
    created_at: i64,
}

// ───────────────────────── 基础工具 ─────────────────────────

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn split_parent(rel: &str) -> (&str, &str) {
    match rel.rfind('/') {
        Some(pos) => (&rel[..pos], &rel[pos + 1..]),
        None => ("", rel),
    }
}

fn rel_depth(rel: &str) -> usize {
    if rel.is_empty() {
        0
    } else {
        rel.split('/').count()
    }
}

/// 源侧本轮读取失败/仍在变动的路径（受保护）：自身、子路径与祖先目录都不得删除目标对应项。
fn is_protected(rel: &str, protected: &HashSet<String>) -> bool {
    if protected.is_empty() {
        return false;
    }
    if protected.contains(rel) {
        return true;
    }
    for p in protected {
        if p.is_empty() {
            return true;
        }
        if rel.starts_with(&format!("{p}/")) || p.starts_with(&format!("{rel}/")) {
            return true;
        }
    }
    false
}

// ───────────────────────── 本地时间与调度 ─────────────────────────

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// 本机时区相对 UTC 的偏移秒数（用系统本地时间与 UTC 的差值，忽略夏令时切换瞬间误差）。
fn local_offset_secs() -> i64 {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default, Clone, Copy)]
        struct SystemTime {
            year: u16,
            month: u16,
            day_of_week: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            milliseconds: u16,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetLocalTime(lp: *mut SystemTime);
            fn GetSystemTime(lp: *mut SystemTime);
        }
        let (mut local, mut utc) = (SystemTime::default(), SystemTime::default());
        unsafe {
            GetLocalTime(&mut local);
            GetSystemTime(&mut utc);
        }
        let to_secs = |s: &SystemTime| -> i64 {
            days_from_civil(s.year as i64, s.month as u32, s.day as u32) * 86400
                + s.hour as i64 * 3600
                + s.minute as i64 * 60
                + s.second as i64
        };
        to_secs(&local) - to_secs(&utc)
    }
    #[cfg(not(windows))]
    {
        0
    }
}

fn parse_daily(text: &str) -> Option<(i64, i64, i64)> {
    let s = text.trim();
    let mut parts = s.split(':');
    let h: i64 = parts.next()?.trim().parse().ok()?;
    let m: i64 = parts.next()?.trim().parse().ok()?;
    let sec_text = parts.next().unwrap_or("0").trim();
    let sec: i64 = if sec_text.is_empty() { 0 } else { sec_text.parse().ok()? };
    if parts.next().is_some() {
        return None;
    }
    if (0..24).contains(&h) && (0..60).contains(&m) && (0..60).contains(&sec) {
        Some((h, m, sec))
    } else {
        None
    }
}

/// 下一次「每天 HH:MM[:SS]」（本地时间）的 Unix 时间戳；已过则取明天。
fn next_daily_ts(hm: (i64, i64, i64), now: i64) -> i64 {
    let off = local_offset_secs();
    let target_tod = hm.0 * 3600 + hm.1 * 60 + hm.2;
    let local_now = now + off;
    let local_tod = local_now.rem_euclid(86400);
    let mut delta = (target_tod - local_tod).rem_euclid(86400);
    if delta == 0 {
        delta = 86400;
    }
    now + delta
}

/// 今天（本地）该时刻的 Unix 时间戳（用于启动时判断今天是否错过）。
fn today_daily_ts(hm: (i64, i64, i64), now: i64) -> i64 {
    let off = local_offset_secs();
    let target_tod = hm.0 * 3600 + hm.1 * 60 + hm.2;
    let local_now = now + off;
    let local_day = local_now - local_now.rem_euclid(86400);
    local_day + target_tod - off
}

/// 运行结束后安排下一次触发时间。
fn next_after(task: &SyncTask, now: i64) -> Option<i64> {
    let mut best: Option<i64> = None;
    let take = |t: i64, best: &mut Option<i64>| {
        *best = Some(best.map_or(t, |b| b.min(t)));
    };
    if let Some(m) = task.interval_minutes {
        if m > 0 {
            take(now + m as i64 * 60, &mut best);
        }
    }
    if let Some(hm) = task.daily_at.as_deref().and_then(parse_daily) {
        take(next_daily_ts(hm, now), &mut best);
    }
    best
}

/// 启动/保存后计算下次触发：过期的立刻算到期（启动补跑），每天规则若今天已过且上次运行更早也算到期。
fn initial_next(task: &SyncTask, last_at: Option<i64>, now: i64) -> Option<i64> {
    let mut best: Option<i64> = None;
    let take = |t: i64, best: &mut Option<i64>| {
        *best = Some(best.map_or(t, |b| b.min(t)));
    };
    if let Some(m) = task.interval_minutes {
        if m > 0 {
            let due = match last_at {
                Some(at) => at + m as i64 * 60,
                None => now,
            };
            take(due.max(now), &mut best);
        }
    }
    if let Some(hm) = task.daily_at.as_deref().and_then(parse_daily) {
        let today = today_daily_ts(hm, now);
        if today <= now && today > last_at.unwrap_or(0) {
            take(now, &mut best);
        } else {
            take(next_daily_ts(hm, now), &mut best);
        }
    }
    best
}

// ───────────────────────── 存储 ─────────────────────────

fn tasks_store_path() -> Option<PathBuf> {
    Some(settings::data_dir()?.join("sync.json"))
}

fn state_dir() -> Option<PathBuf> {
    Some(settings::data_dir()?.join("sync"))
}

fn state_path(id: &str) -> Option<PathBuf> {
    Some(state_dir()?.join(format!("{id}.state.json")))
}

fn atomic_write(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, text).map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(path);
        fs::rename(&tmp, path).map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
    }
    Ok(())
}

fn load_tasks() -> Vec<SyncTask> {
    let Some(path) = tasks_store_path() else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    // 逐条反序列化：旧版本里已移除的位置类型等无效任务跳过，不影响其余任务
    let Ok(values) = serde_json::from_str::<Vec<serde_json::Value>>(&text) else {
        return Vec::new();
    };
    values
        .into_iter()
        .filter_map(|v| serde_json::from_value::<SyncTask>(v).ok())
        .collect()
}

fn save_tasks(tasks: &[SyncTask]) -> Result<(), String> {
    let path = tasks_store_path().ok_or("无法取得程序数据目录")?;
    let text = serde_json::to_string_pretty(tasks).map_err(|e| e.to_string())?;
    atomic_write(&path, &text)
}

fn load_state(id: &str) -> TaskState {
    state_path(id)
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_state(id: &str, st: &TaskState) -> Result<(), String> {
    let path = state_path(id).ok_or("无法取得程序数据目录")?;
    let text = serde_json::to_string(st).map_err(|e| e.to_string())?;
    atomic_write(&path, &text)
}

// ───────────────────────── 位置与扫描 ─────────────────────────

#[derive(Clone)]
enum PartSrc {
    Local(PathBuf),
    Remote { plugin: Arc<Plugin>, key: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Meta {
    is_dir: bool,
    size: u64,
    mtime: i64,
}

#[derive(Clone)]
struct SrcFileInfo {
    size: u64,
    mtime: i64,
    mime: Option<String>,
    /// 加密源：密文分片（中转复制用）
    parts: Vec<PartSrc>,
}

#[derive(Default)]
struct SourceTree {
    manifest: BTreeMap<String, Meta>,
    protected: HashSet<String>,
    files: HashMap<String, SrcFileInfo>,
    warnings: Vec<String>,
}

#[derive(Default, Clone)]
struct Snapshot {
    manifest: BTreeMap<String, Meta>,
    /// rel → 物理 key（Local 为本机物理路径；Remote 为逻辑 key，供 delete_remote 使用）
    keys: HashMap<String, String>,
}

/// 解析后的运行时位置（只支持加密空间）。
#[derive(Clone)]
enum LocRuntime {
    EncLocal {
        dir: PathBuf,
    },
    EncRemote {
        url: String,
        plugin: Arc<Plugin>,
        indices: Arc<Mutex<RemoteCache>>,
        /// 目标目录逻辑 key（如 `/云上时光/xxxx`）
        logical: String,
        /// 目标目录真实物理路径（`.fscindex` 所在目录）
        real: String,
    },
}

impl LocRuntime {
    fn label(&self) -> String {
        match self {
            LocRuntime::EncLocal { dir } => format!("本机空间：{}", dir.display()),
            LocRuntime::EncRemote { url, logical, .. } => format!("网盘空间：{url}{logical}"),
        }
    }
}

// ── 源扫描 ──

fn scan_local_enc_source(
    dir: &Path,
    root: &RootKey,
    rel: &str,
    out: &mut SourceTree,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        out.protected.insert(rel.to_string());
        out.warnings.push(format!("{rel}：目录层级过深，已跳过"));
        return Ok(());
    }
    let idx = match index::load_local(dir, root) {
        Ok(i) => i,
        Err(e) => {
            if rel.is_empty() {
                return Err(format!("读取源目录索引失败（{}）：{e}", dir.display()));
            }
            out.protected.insert(rel.to_string());
            out.warnings.push(format!("{rel}：{e}"));
            return Ok(());
        }
    };
    for e in idx.entries {
        let child_rel = join_rel(rel, &e.name);
        if e.is_dir() {
            out.manifest.insert(
                child_rel.clone(),
                Meta {
                    is_dir: true,
                    size: 0,
                    mtime: e.mtime,
                },
            );
            scan_local_enc_source(&dir.join(&e.phys), root, &child_rel, out, depth + 1)?;
        } else {
            out.manifest.insert(
                child_rel.clone(),
                Meta {
                    is_dir: false,
                    size: e.size,
                    mtime: e.mtime,
                },
            );
            let parts = e
                .parts
                .iter()
                .map(|p| PartSrc::Local(dir.join(p)))
                .collect();
            out.files.insert(
                child_rel,
                SrcFileInfo {
                    size: e.size,
                    mtime: e.mtime,
                    mime: e.mime.clone(),
                    parts,
                },
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn scan_remote_enc_source(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    real: &str,
    rel: &str,
    out: &mut SourceTree,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        out.protected.insert(rel.to_string());
        out.warnings.push(format!("{rel}：目录层级过深，已跳过"));
        return Ok(());
    }
    let idx = match index::load_remote_forced(plugin, indices, real, root) {
        Ok(i) => i,
        Err(e) => {
            if rel.is_empty() {
                return Err(format!("读取网盘源目录索引失败：{e}"));
            }
            out.protected.insert(rel.to_string());
            out.warnings.push(format!("{rel}：{e}"));
            return Ok(());
        }
    };
    for e in idx.entries {
        let child_rel = join_rel(rel, &e.name);
        let base = e.physical_base(real).to_string();
        if e.is_dir() {
            out.manifest.insert(
                child_rel.clone(),
                Meta {
                    is_dir: true,
                    size: 0,
                    mtime: e.mtime,
                },
            );
            let child_real = remote::join(&base, &e.phys);
            scan_remote_enc_source(plugin, indices, root, &child_real, &child_rel, out, depth + 1)?;
        } else {
            out.manifest.insert(
                child_rel.clone(),
                Meta {
                    is_dir: false,
                    size: e.size,
                    mtime: e.mtime,
                },
            );
            let parts = e
                .parts
                .iter()
                .map(|p| PartSrc::Remote {
                    plugin: plugin.clone(),
                    key: remote::join(&base, p),
                })
                .collect();
            out.files.insert(
                child_rel,
                SrcFileInfo {
                    size: e.size,
                    mtime: e.mtime,
                    mime: e.mime.clone(),
                    parts,
                },
            );
        }
    }
    Ok(())
}

fn scan_source(loc: &LocRuntime, root: &RootKey) -> Result<SourceTree, String> {
    let mut tree = SourceTree::default();
    match loc {
        LocRuntime::EncLocal { dir } => scan_local_enc_source(dir, root, "", &mut tree, 0)?,
        LocRuntime::EncRemote {
            plugin,
            indices,
            real,
            ..
        } => scan_remote_enc_source(plugin, indices, root, real, "", &mut tree, 0)?,
    }
    Ok(tree)
}

// ── 目标扫描 ──

fn scan_local_enc_target(
    dir: &Path,
    root: &RootKey,
    rel: &str,
    out: &mut Snapshot,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("目标目录层级过深：{rel}"));
    }
    let idx = index::load_local(dir, root)?;
    for e in idx.entries {
        let child_rel = join_rel(rel, &e.name);
        if e.is_dir() {
            out.manifest.insert(
                child_rel.clone(),
                Meta {
                    is_dir: true,
                    size: 0,
                    mtime: e.mtime,
                },
            );
            out.keys
                .insert(child_rel.clone(), dir.join(&e.phys).to_string_lossy().into_owned());
            scan_local_enc_target(&dir.join(&e.phys), root, &child_rel, out, depth + 1)?;
        } else {
            out.manifest.insert(
                child_rel.clone(),
                Meta {
                    is_dir: false,
                    size: e.size,
                    mtime: e.mtime,
                },
            );
            let key = dir
                .join(e.parts.first().map(String::as_str).unwrap_or(""))
                .to_string_lossy()
                .into_owned();
            out.keys.insert(child_rel, key);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn scan_remote_enc_target(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    real: &str,
    logical: &str,
    rel: &str,
    out: &mut Snapshot,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("目标目录层级过深：{rel}"));
    }
    let idx = index::load_remote_forced(plugin, indices, real, root)?;
    for e in idx.entries {
        let child_rel = join_rel(rel, &e.name);
        let base = e.physical_base(real).to_string();
        if e.is_dir() {
            out.manifest.insert(
                child_rel.clone(),
                Meta {
                    is_dir: true,
                    size: 0,
                    mtime: e.mtime,
                },
            );
            out.keys.insert(child_rel.clone(), remote::join(logical, &e.phys));
            let child_real = remote::join(&base, &e.phys);
            let child_logical = remote::join(logical, &e.phys);
            scan_remote_enc_target(
                plugin,
                indices,
                root,
                &child_real,
                &child_logical,
                &child_rel,
                out,
                depth + 1,
            )?;
        } else {
            out.manifest.insert(
                child_rel.clone(),
                Meta {
                    is_dir: false,
                    size: e.size,
                    mtime: e.mtime,
                },
            );
            let first = e.parts.first().map(String::as_str).unwrap_or("");
            out.keys.insert(child_rel, remote::join(logical, first));
        }
    }
    Ok(())
}

fn scan_target(loc: &LocRuntime, root: &RootKey) -> Result<Snapshot, String> {
    let mut snap = Snapshot::default();
    match loc {
        LocRuntime::EncLocal { dir } => scan_local_enc_target(dir, root, "", &mut snap, 0)?,
        LocRuntime::EncRemote {
            plugin,
            indices,
            real,
            logical,
            ..
        } => scan_remote_enc_target(plugin, indices, root, real, logical, "", &mut snap, 0)?,
    }
    Ok(snap)
}

// ───────────────────────── 目标写入上下文 ─────────────────────────

struct TargetCtx {
    loc: LocRuntime,
    /// 加密目标：相对目录 → 真实物理目录（`""` 为根）
    dirs: Mutex<HashMap<String, String>>,
}

impl TargetCtx {
    fn new(loc: LocRuntime) -> Self {
        let mut dirs = HashMap::new();
        let root_real = match &loc {
            LocRuntime::EncLocal { dir } => dir.to_string_lossy().into_owned(),
            LocRuntime::EncRemote { real, .. } => real.clone(),
        };
        dirs.insert(String::new(), root_real);
        Self {
            loc,
            dirs: Mutex::new(dirs),
        }
    }

    fn join(&self, parent: &str, name: &str) -> String {
        match &self.loc {
            LocRuntime::EncRemote { .. } => remote::join(parent, name),
            LocRuntime::EncLocal { .. } => Path::new(parent).join(name).to_string_lossy().into_owned(),
        }
    }

    fn load_index(&self, real: &str, root: &RootKey) -> Result<IndexFile, String> {
        match &self.loc {
            LocRuntime::EncLocal { .. } => index::load_local(Path::new(real), root),
            LocRuntime::EncRemote { plugin, .. } => index::load_remote(plugin, real, root),
        }
    }

    fn save_index(&self, real: &str, root: &RootKey, idx: &IndexFile) -> Result<(), String> {
        match &self.loc {
            LocRuntime::EncLocal { .. } => index::save_local(Path::new(real), root, idx),
            LocRuntime::EncRemote {
                plugin, indices, ..
            } => {
                index::save_remote(plugin, real, root, idx)?;
                remote::put_cache(indices, real, idx);
                Ok(())
            }
        }
    }

    fn mkdir_obj(&self, real: &str) -> Result<(), String> {
        match &self.loc {
            LocRuntime::EncLocal { .. } => {
                fs::create_dir(Path::new(real)).map_err(|e| format!("创建目录失败 {real}：{e}"))
            }
            LocRuntime::EncRemote { plugin, .. } => plugin.mkdir(real),
        }
    }

    fn discard_dir(&self, child: &str) {
        match &self.loc {
            LocRuntime::EncRemote { plugin, .. } => {
                let _ = plugin.remove(&remote::join(child, index::INDEX_NAME));
                let _ = plugin.remove(&remote::join(child, index::INDEX_TMP_NAME));
                let _ = plugin.remove(child);
            }
            LocRuntime::EncLocal { .. } => {
                let _ = fs::remove_dir_all(child);
            }
        }
    }

    fn remove_obj(&self, real: &str) {
        match &self.loc {
            LocRuntime::EncLocal { .. } => {
                let _ = fs::remove_file(real);
            }
            LocRuntime::EncRemote { plugin, .. } => {
                let _ = plugin.remove(real);
            }
        }
    }

    /// 确保目标里的相对目录存在（加密目标：必要时建随机物理目录并写空索引 + 父索引条目），返回真实物理目录。
    fn ensure_dir(&self, rel_dir: &str, root: &RootKey) -> Result<String, String> {
        let rel_dir = rel_dir.trim_matches('/');
        if rel_dir.is_empty() {
            return Ok(self.dirs.lock().unwrap().get("").cloned().unwrap_or_default());
        }
        if let Some(p) = self.dirs.lock().unwrap().get(rel_dir).cloned() {
            return Ok(p);
        }
        let (parent_rel, name) = split_parent(rel_dir);
        let parent_real = self.ensure_dir(parent_rel, root)?;
        let _guard = index::lock_mutations();
        let mut idx = self.load_index(&parent_real, root)?;
        if let Some(e) = idx.entries.iter().find(|e| e.is_dir() && e.name == name) {
            let child = self.join(&parent_real, &e.phys);
            self.dirs
                .lock()
                .unwrap()
                .insert(rel_dir.to_string(), child.clone());
            return Ok(child);
        }
        if idx.entries.iter().any(|e| !e.is_dir() && e.name == name) {
            return Err(format!("目标目录里同名位置是文件：{rel_dir}"));
        }
        let phys = random_name();
        let child = self.join(&parent_real, &phys);
        self.mkdir_obj(&child)?;
        // 远端空子索引懒创建（缺失按空处理）；本机仍写空索引。
        if matches!(self.loc, LocRuntime::EncLocal { .. }) {
            if let Err(e) = self.save_index(&child, root, &IndexFile::default()) {
                self.discard_dir(&child);
                return Err(e);
            }
        }
        idx.entries.push(IndexEntry {
            name: name.to_string(),
            kind: EntryKind::Dir,
            phys,
            parts: Vec::new(),
            size: 0,
            mtime: now_secs(),
            mime: None,
            phys_base: None,
            dir_size: None,
        });
        if let Err(e) = self.save_index(&parent_real, root, &idx) {
            self.discard_dir(&child);
            return Err(e);
        }
        self.dirs
            .lock()
            .unwrap()
            .insert(rel_dir.to_string(), child.clone());
        Ok(child)
    }

    /// 把中转分片上传到目标的某个父目录下（随机物理名），返回该分片名。
    fn upload_relay_part(
        &self,
        rel_parent: &str,
        relay_path: &Path,
        size: u64,
        root: &RootKey,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        let dir = self.ensure_dir(rel_parent, root)?;
        let name = random_name();
        match &self.loc {
            LocRuntime::EncLocal { .. } => {
                let dest = Path::new(&dir).join(&name);
                copy_file_cancellable(relay_path, &dest, cancel)?;
                Ok(name)
            }
            LocRuntime::EncRemote { plugin, .. } => {
                let key = remote::join(&dir, &name);
                upload_remote_part(plugin, &key, relay_path, size, cancel)?;
                Ok(name)
            }
        }
    }

    /// 在锁内重读目录索引：同名文件条目原位替换为新条目（没有则追加），返回被替换的旧条目。
    fn commit_file_entry(
        &self,
        rel_parent: &str,
        entry: &IndexEntry,
        root: &RootKey,
    ) -> Result<Option<IndexEntry>, String> {
        let dir = self.ensure_dir(rel_parent, root)?;
        let _guard = index::lock_mutations();
        let mut idx = self.load_index(&dir, root)?;
        let pos = idx
            .entries
            .iter()
            .position(|e| e.name == entry.name || e.name.eq_ignore_ascii_case(&entry.name));
        let old = match pos {
            Some(i) => {
                if idx.entries[i].is_dir() {
                    return Err(format!("目标位置同名是文件夹：{}", entry.name));
                }
                let old = idx.entries[i].clone();
                idx.entries[i] = entry.clone();
                Some(old)
            }
            None => {
                idx.entries.push(entry.clone());
                None
            }
        };
        self.save_index(&dir, root, &idx)?;
        Ok(old)
    }

    /// 索引提交成功后清理旧条目对应的物理分片（失败留孤儿，由校验修复清理）。
    fn cleanup_old_entry(&self, rel_parent: &str, old: &IndexEntry, root: &RootKey) {
        if old.is_dir() {
            return;
        }
        if let Ok(dir) = self.ensure_dir(rel_parent, root) {
            let base = old.physical_base(&dir).to_string();
            for p in &old.parts {
                self.remove_obj(&self.join(&base, p));
            }
        }
    }
}

fn copy_file_cancellable(src: &Path, dest: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let mut input = File::open(src).map_err(|e| format!("打开中转文件失败：{e}"))?;
    let mut output = File::create(dest).map_err(|e| format!("创建目标文件失败：{e}"))?;
    let mut buf = vec![0u8; COPY_BUF];
    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(output);
            let _ = fs::remove_file(dest);
            return Err(CANCELLED.to_string());
        }
        let n = input.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n]).map_err(|e| e.to_string())?;
    }
    output.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn upload_remote_part(
    plugin: &Arc<Plugin>,
    key: &str,
    relay: &Path,
    size: u64,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let writer = plugin.open_write(key, size)?;
    let mut writer = writer;
    let mut input = File::open(relay).map_err(|e| format!("打开中转文件失败：{e}"))?;
    let mut buf = vec![0u8; COPY_BUF];
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = drop(writer);
            let _ = plugin.remove(key);
            return Err(CANCELLED.to_string());
        }
        let n = input.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).map_err(|e| e.to_string())?;
    }
    writer.flush().map_err(|e| e.to_string())?;
    let done = AtomicU64::new(0);
    match writer.finish_with(cancel, &done, 0) {
        Ok(()) => Ok(()),
        Err(e) => {
            if cancel.load(Ordering::Relaxed) {
                let _ = plugin.remove(key);
            }
            Err(e)
        }
    }
}

fn delete_target_entries(
    loc: &LocRuntime,
    root: &RootKey,
    items: &[(String, bool)],
) -> Result<(), String> {
    if items.is_empty() {
        return Ok(());
    }
    match loc {
        LocRuntime::EncLocal { .. } => crate::ops::delete_paths(items, root).map(|_| ()),
        LocRuntime::EncRemote {
            plugin, indices, ..
        } => remote::delete_remote(plugin, indices, root, items).map(|_| ()),
    }
}

// ───────────────────────── 中转准备 ─────────────────────────

struct RelayPart {
    path: PathBuf,
    size: u64,
}

struct RelayBundle {
    dir: PathBuf,
    parts: Vec<RelayPart>,
}

fn bundle_from_record(rec: &RelayRecord) -> Option<RelayBundle> {
    let dir = PathBuf::from(&rec.dir);
    if rec.part_sizes.is_empty() || !dir.is_dir() {
        return None;
    }
    let mut parts = Vec::with_capacity(rec.part_sizes.len());
    for (i, size) in rec.part_sizes.iter().enumerate() {
        let path = dir.join(format!("part_{i}"));
        let md = fs::metadata(&path).ok()?;
        if md.len() != *size {
            return None;
        }
        parts.push(RelayPart { path, size: *size });
    }
    Some(RelayBundle { dir, parts })
}

fn record_from_bundle(rel: &str, size: u64, mtime: i64, sig: &str, bundle: &RelayBundle) -> RelayRecord {
    RelayRecord {
        rel: rel.to_string(),
        size,
        mtime,
        sig: sig.to_string(),
        dir: bundle.dir.to_string_lossy().into_owned(),
        part_sizes: bundle.parts.iter().map(|p| p.size).collect(),
        created_at: now_secs(),
    }
}

/// 源文件「可复用中转」的签名：大小+秒级 mtime+各密文分片物理标识
/// （覆盖更新会换随机分片名，签名随之改变，避免复用过期中转）。
fn source_sig(meta: Meta, info: &SrcFileInfo) -> String {
    let mut sig = format!("e:{}:{}", meta.size, meta.mtime);
    for part in &info.parts {
        sig.push('\u{1f}');
        match part {
            PartSrc::Local(path) => sig.push_str(&path.to_string_lossy()),
            PartSrc::Remote { key, .. } => sig.push_str(key),
        }
    }
    sig
}

/// 加密源 → 密文分片原样复制一次到中转（不重加密）。
fn prepare_enc_relay(
    parts: &[PartSrc],
    bundle: &mut RelayBundle,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let _ = fs::remove_dir_all(&bundle.dir);
    fs::create_dir_all(&bundle.dir).map_err(|e| format!("创建中转目录失败：{e}"))?;
    bundle.parts.clear();
    for (seq, part) in parts.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            let _ = fs::remove_dir_all(&bundle.dir);
            return Err(CANCELLED.to_string());
        }
        let out_path = bundle.dir.join(format!("part_{seq}"));
        match part {
            PartSrc::Local(path) => {
                let md = fs::metadata(path).map_err(|e| format!("读取源分片失败：{e}"))?;
                copy_file_cancellable(path, &out_path, cancel)?;
                bundle.parts.push(RelayPart {
                    path: out_path,
                    size: md.len(),
                });
            }
            PartSrc::Remote { plugin, key } => {
                let reader = plugin.open_read(key)?;
                let size = reader.size();
                let mut out = File::create(&out_path).map_err(|e| format!("创建中转文件失败：{e}"))?;
                let mut buf = vec![0u8; COPY_BUF];
                let mut offset = 0u64;
                while offset < size {
                    if cancel.load(Ordering::Relaxed) {
                        drop(out);
                        let _ = fs::remove_dir_all(&bundle.dir);
                        return Err(CANCELLED.to_string());
                    }
                    let want = ((size - offset) as usize).min(buf.len());
                    reader
                        .read_exact_at(offset, &mut buf[..want])
                        .map_err(|e| format!("读取网盘源分片失败：{e}"))?;
                    out.write_all(&buf[..want]).map_err(|e| e.to_string())?;
                    offset += want as u64;
                }
                out.flush().map_err(|e| e.to_string())?;
                bundle.parts.push(RelayPart {
                    path: out_path,
                    size,
                });
            }
        }
    }
    Ok(())
}

// ───────────────────────── 镜像执行 ─────────────────────────

struct RunCtx<'a> {
    root: RootKey,
    relay_base: PathBuf,
    sync_parallel: usize,
    cancel: &'a AtomicBool,
}

#[derive(Clone)]
struct Report {
    label: String,
    done: u64,
    total: u64,
    files_done: usize,
    files_total: usize,
}

struct TargetPlan {
    label: String,
    ctx: TargetCtx,
    copies: HashSet<String>,
    conflicts: Vec<(String, String, bool)>,
    extra: Vec<(String, String, bool)>,
    ensure_dirs: Vec<String>,
    blocked: Mutex<HashSet<String>>,
    stat: Mutex<TargetStat>,
}

impl TargetPlan {
    fn is_blocked(&self, rel: &str) -> bool {
        let b = self.blocked.lock().unwrap();
        if b.is_empty() {
            return false;
        }
        if b.contains(rel) {
            return true;
        }
        for p in b.iter() {
            if rel.starts_with(&format!("{p}/")) {
                return true;
            }
        }
        false
    }
    fn bump(&self, f: impl FnOnce(&mut TargetStat)) {
        f(&mut self.stat.lock().unwrap());
    }
}

/// 执行一次镜像同步（不依赖 Tauri 运行时，便于单元测试）。
fn run_mirror(
    cfg: &RunCtx,
    task_id: &str,
    source: &LocRuntime,
    targets: &[LocRuntime],
    mut st: TaskState,
    report: &dyn Fn(Report),
) -> (LastRun, TaskState) {
    let mut last = LastRun {
        at: now_secs(),
        status: "running".to_string(),
        ..Default::default()
    };
    let cancel = cfg.cancel;
    let started = now_secs();

    // 1) 扫描源
    let src = match scan_source(source, &cfg.root) {
        Ok(t) => t,
        Err(e) => {
            last.status = "failed".to_string();
            last.first_error = Some(e.clone());
            last.summary = format!("读取源失败：{e}");
            last.at = now_secs();
            return (last, st);
        }
    };

    // 中转目录清理：丢弃来源签名已不匹配的旧记录，再删除本任务下未被保留记录引用的残留目录
    let task_relay_root = cfg.relay_base.join(task_id);
    {
        st.relays.retain(|r| {
            match (src.manifest.get(&r.rel), src.files.get(&r.rel)) {
                (Some(m), Some(f)) => {
                    r.sig == source_sig(*m, f)
                        && r.size == f.size
                        && r.mtime == f.mtime
                        && Path::new(&r.dir).is_dir()
                }
                _ => false,
            }
        });
        let referenced: HashSet<String> = st.relays.iter().map(|r| r.dir.clone()).collect();
        if let Ok(rd) = fs::read_dir(&task_relay_root) {
            for ent in rd.flatten() {
                let p = ent.path();
                let s = p.to_string_lossy().into_owned();
                if p.is_dir() && !referenced.contains(&s) {
                    let _ = fs::remove_dir_all(&p);
                }
            }
        }
    }

    // 2) 每个目标扫描 + 生成计划
    let mut plans: Vec<TargetPlan> = Vec::new();
    let mut first_error: Option<String> = None;
    let mut failed = 0usize;
    for loc in targets {
        let label = loc.label();
        let snap = match scan_target(loc, &cfg.root) {
            Ok(s) => s,
            Err(e) => {
                failed += 1;
                if first_error.is_none() {
                    first_error = Some(format!("{label}：{e}"));
                }
                continue;
            }
        };
        let mut copies = HashSet::new();
        let mut conflicts: Vec<(String, String, bool)> = Vec::new();
        let mut ensure_dirs: Vec<String> = Vec::new();
        for (rel, m) in &src.manifest {
            let tm = snap.manifest.get(rel);
            let key = snap.keys.get(rel).cloned().unwrap_or_default();
            if m.is_dir {
                match tm {
                    Some(t) if t.is_dir => {}
                    Some(_) => {
                        conflicts.push((rel.clone(), key, false));
                        ensure_dirs.push(rel.clone());
                    }
                    None => ensure_dirs.push(rel.clone()),
                }
            } else {
                match tm {
                    Some(t) if !t.is_dir && t.size == m.size && t.mtime == m.mtime => {}
                    Some(t) if t.is_dir => {
                        conflicts.push((rel.clone(), snap.keys.get(rel).cloned().unwrap_or_default(), true));
                        copies.insert(rel.clone());
                    }
                    _ => {
                        copies.insert(rel.clone());
                    }
                }
            }
        }
        ensure_dirs.sort_by_key(|r| rel_depth(r));
        // 目标侧命中排除/受保护路径的条目及其所有祖先目录都保守保留（否则删祖先目录会连带删掉受保护子项）
        let mut keep_paths: HashSet<String> = HashSet::new();
        for k in snap.manifest.keys() {
            if is_protected(k, &src.protected) {
                let mut cur = k.as_str();
                loop {
                    if !keep_paths.insert(cur.to_string()) {
                        break;
                    }
                    match cur.rfind('/') {
                        Some(p) => cur = &cur[..p],
                        None => break,
                    }
                }
            }
        }
        // 额外条目（镜像删除）：目标有、源没有（排除/受保护路径保留不动），从最外层起算
        let mut extra: Vec<(String, String, bool)> = Vec::new();
        let mut deleted_prefix: Vec<String> = Vec::new();
        for (rel, m) in &snap.manifest {
            if deleted_prefix
                .iter()
                .any(|p| rel == p || rel.starts_with(&format!("{p}/")))
            {
                continue;
            }
            if src.manifest.contains_key(rel) {
                continue;
            }
            if is_protected(rel, &src.protected) {
                continue;
            }
            // 自身或任一祖先目录位于保留集合（含受保护/排除子项）→ 整棵保留，不删
            let mut cur = rel.as_str();
            let mut kept = false;
            loop {
                if keep_paths.contains(cur) {
                    kept = true;
                    break;
                }
                match cur.rfind('/') {
                    Some(p) => cur = &cur[..p],
                    None => break,
                }
            }
            if kept {
                continue;
            }
            let key = snap.keys.get(rel).cloned().unwrap_or_default();
            extra.push((rel.clone(), key, m.is_dir));
            deleted_prefix.push(rel.clone());
        }
        plans.push(TargetPlan {
            label: label.clone(),
            ctx: TargetCtx::new(loc.clone()),
            copies,
            conflicts,
            extra,
            ensure_dirs,
            blocked: Mutex::new(HashSet::new()),
            stat: Mutex::new(TargetStat {
                label,
                ..Default::default()
            }),
        });
    }

    // 进度总量：按（源文件 × 需要复制的目标数）的逻辑字节
    let mut total_bytes = 0u64;
    let files_to_sync: Vec<&String> = src
        .manifest
        .iter()
        .filter(|(_, m)| !m.is_dir)
        .map(|(rel, _)| rel)
        .collect();
    for rel in &files_to_sync {
        let size = src.manifest.get(*rel).map(|m| m.size).unwrap_or(0);
        for plan in &plans {
            if plan.copies.contains(*rel) && !plan.is_blocked(rel) {
                total_bytes = total_bytes.saturating_add(size);
            }
        }
    }
    let skipped_files = files_to_sync
        .iter()
        .filter(|rel| !plans.iter().any(|p| p.copies.contains(**rel)))
        .count();
    let mk_report = |label: &str, done: u64, files_done: usize| Report {
        label: label.to_string(),
        done,
        total: total_bytes,
        files_done,
        files_total: files_to_sync.len(),
    };
    report(mk_report("准备目录…", 0, 0));

    // 3) 阶段 A0：类型冲突（源目录↔目标文件 / 源文件↔目标目录）先删目标旧条目
    for plan in plans.iter() {
        for (rel, key, is_dir) in &plan.conflicts {
            let res = delete_target_entries(&plan.ctx.loc, &cfg.root, &[(key.clone(), *is_dir)]);
            match res {
                Ok(()) => plan.bump(|s| s.deleted += 1),
                Err(e) => {
                    plan.blocked.lock().unwrap().insert(rel.clone());
                    plan.bump(|s| s.failed += 1);
                    failed += 1;
                    if first_error.is_none() {
                        first_error = Some(format!("{}：{rel}：{e}", plan.label));
                    }
                }
            }
        }
    }

    // 4) 阶段 A1：确保源里的目录在目标中存在
    for plan in plans.iter() {
        for rel_dir in &plan.ensure_dirs {
            if plan.is_blocked(rel_dir) {
                continue;
            }
            if let Err(e) = plan.ctx.ensure_dir(rel_dir, &cfg.root) {
                plan.blocked.lock().unwrap().insert(rel_dir.clone());
                plan.bump(|s| s.failed += 1);
                failed += 1;
                if first_error.is_none() {
                    first_error = Some(format!("{}：{rel_dir}：{e}", plan.label));
                }
            }
        }
    }

    // 5) 阶段 A2：逐源文件复制（中转一次 → 目标并发分发；所有目标成功才删中转）
    let mut done_bytes = 0u64;
    let mut cancelled = false;
    let mut relay_seq = 0usize;
    let mut files_processed = 0usize;
    let mut relay_needed: HashSet<String> = HashSet::new();
    for rel in &files_to_sync {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let meta = *src.manifest.get(*rel).unwrap();
        let info = match src.files.get(*rel) {
            Some(i) => i,
            None => {
                files_processed += 1;
                continue;
            }
        };
        let need: Vec<&TargetPlan> = plans
            .iter()
            .filter(|p| p.copies.contains(*rel) && !p.is_blocked(rel))
            .collect();
        if need.is_empty() {
            files_processed += 1;
            continue;
        }
        report(mk_report(rel, done_bytes, files_processed));
        let sig = source_sig(meta, info);
        // 准备中转：源密文分片原样复制一次，供所有目标共用；上次失败保留且签名匹配时直接复用
        let point = |st: &TaskState| st.relays.iter().find(|r| r.rel == **rel).cloned();
        let existing = point(&st);
        let mut relay: Option<RelayBundle> = None;
        if let Some(rec) = existing {
            if rec.sig == sig && rec.size == meta.size && rec.mtime == meta.mtime {
                relay = bundle_from_record(&rec);
            }
        }
        if relay.is_none() {
            relay_seq += 1;
            let dir = task_relay_root.join(format!("r{}-{}", started, relay_seq));
            let mut bundle = RelayBundle {
                dir,
                parts: Vec::new(),
            };
            match prepare_enc_relay(&info.parts, &mut bundle, cancel) {
                Ok(()) => relay = Some(bundle),
                Err(e) if e == CANCELLED => {
                    cancelled = true;
                    break;
                }
                Err(e) => {
                    for p in &need {
                        p.bump(|s| s.failed += 1);
                    }
                    failed += need.len();
                    if first_error.is_none() {
                        first_error = Some(format!("{rel}：准备中转失败：{e}"));
                    }
                    files_processed += 1;
                    continue;
                }
            }
        }
        let relay = relay.expect("中转准备完成");

        // fan-out：并发向各目标分发
        let results: Mutex<Vec<(usize, Result<(), String>)>> = Mutex::new(Vec::new());
        let next_idx = AtomicUsize::new(0);
        let worker_count = need.len().min(cfg.sync_parallel.max(1)).max(1);
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| loop {
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= need.len() {
                        break;
                    }
                    let plan = need[i];
                    let outcome = copy_one_target(cfg, plan, rel, meta, info, &relay, cancel);
                    results.lock().unwrap().push((i, outcome));
                });
            }
        });
        let mut all_ok = true;
        for (i, res) in results.into_inner().unwrap() {
            let plan = need[i];
            match res {
                Ok(()) => {
                    plan.bump(|s| s.copied += 1);
                    done_bytes = done_bytes.saturating_add(meta.size);
                }
                Err(e) => {
                    all_ok = false;
                    plan.bump(|s| s.failed += 1);
                    failed += 1;
                    if first_error.is_none() {
                        first_error = Some(format!("{}：{rel}：{e}", plan.label));
                    }
                }
            }
        }
        // 中转处理：所有目标都成功 → 删除并清记录；任一目标失败 → 保留记录下轮复用
        if all_ok {
            let _ = fs::remove_dir_all(&relay.dir);
            st.relays.retain(|r| r.rel != **rel);
        } else {
            relay_needed.insert(rel.to_string());
            let rec = record_from_bundle(rel, meta.size, meta.mtime, &sig, &relay);
            if let Some(slot) = st.relays.iter_mut().find(|r| r.rel == **rel) {
                *slot = rec;
            } else {
                st.relays.push(rec);
            }
        }
        files_processed += 1;
    }

    // 不再需要的中转记录（已成功/已无需复制/源已消失）连同目录清理；取消时保留待下次
    if !cancelled {
        let mut stale: Vec<String> = Vec::new();
        st.relays.retain(|r| {
            if relay_needed.contains(&r.rel) {
                true
            } else {
                stale.push(r.dir.clone());
                false
            }
        });
        for d in stale {
            let _ = fs::remove_dir_all(d);
        }
    }

    // 6) 阶段 B：镜像删除（全部复制完成后统一做）
    if !cancelled {
        report(mk_report("清理目标多余条目…", done_bytes, files_processed));
        for plan in plans.iter() {
            if plan.extra.is_empty() {
                continue;
            }
            let items: Vec<(String, String, bool)> = plan
                .extra
                .iter()
                .filter(|(rel, key, _)| !plan.is_blocked(rel) && !key.is_empty())
                .map(|(rel, key, is_dir)| (rel.clone(), key.clone(), *is_dir))
                .collect();
            if items.is_empty() {
                continue;
            }
            let batch: Vec<(String, bool)> =
                items.iter().map(|(_, k, d)| (k.clone(), *d)).collect();
            match delete_target_entries(&plan.ctx.loc, &cfg.root, &batch) {
                Ok(()) => plan.bump(|s| s.deleted += items.len()),
                Err(e) => {
                    plan.bump(|s| s.failed += items.len());
                    failed += items.len();
                    if first_error.is_none() {
                        first_error = Some(format!("{}：{e}", plan.label));
                    }
                }
            }
        }
    }

    // 7) 汇总
    let mut per_target: Vec<TargetStat> = plans.iter().map(|p| p.stat.lock().unwrap().clone()).collect();
    if failed > 0 || first_error.is_some() {
        // 扫描目标失败的目标补一条失败统计
        let planned = plans.len();
        for loc in targets.iter().skip(planned) {
            per_target.push(TargetStat {
                label: loc.label(),
                copied: 0,
                deleted: 0,
                failed: 1,
            });
        }
    }
    let copied = per_target.iter().map(|t| t.copied).sum::<usize>();
    let deleted = per_target.iter().map(|t| t.deleted).sum::<usize>();
    let failed_targets = per_target.iter().map(|t| t.failed).sum::<usize>();
    let skipped = skipped_files;
    last.copied = copied;
    last.skipped = skipped;
    last.deleted = deleted;
    last.failed = failed_targets.max(failed);
    last.first_error = first_error;
    last.per_target = per_target;
    last.at = now_secs();
    if cancelled {
        last.status = "cancelled".to_string();
        last.summary = format!(
            "已取消：复制 {copied} 个，跳过 {skipped} 个，删除 {deleted} 项，失败 {} 个",
            last.failed
        );
    } else if last.failed > 0 {
        last.status = "failed".to_string();
        let first = last.first_error.clone().unwrap_or_default();
        last.summary = format!(
            "复制 {copied} 个，跳过 {skipped} 个，删除 {deleted} 项，失败 {} 个（{first}）",
            last.failed
        );
    } else {
        last.status = "done".to_string();
        let warn = if src.warnings.is_empty() {
            String::new()
        } else {
            format!("，{} 处受保护/跳过", src.warnings.len())
        };
        last.summary = format!("复制 {copied} 个，跳过 {skipped} 个，删除 {deleted} 项{warn}");
    }
    // 整次镜像同步结束：各自标空间写一次 .fsctotals（无变更不写）。
    crate::totals::flush_all_dirty();
    (last, st)
}

/// 把中转里的源密文分片写到目标目录，返回目标物理分片名列表。
/// 目标渠道声明了单分片大小上限（如蓝奏 100MiB）且源分片超过上限时，
/// 会先把中转分片流式解密并按上限重新加密成多个新容器再上传（不落明文、无需重新下载源）。
fn upload_file_parts(
    ctx: &TargetCtx,
    parent_rel: &str,
    parts: &[RelayPart],
    scratch_dir: &Path,
    target_limit: Option<u64>,
    root: &RootKey,
    cancel: &AtomicBool,
) -> Result<Vec<String>, String> {
    let mut new_names: Vec<String> = Vec::with_capacity(parts.len());
    let mut uploaded: Vec<String> = Vec::new();
    let rollback = |uploaded: &[String]| {
        if let Ok(dir) = ctx.ensure_dir(parent_rel, root) {
            for up in uploaded {
                ctx.remove_obj(&ctx.join(&dir, up));
            }
        }
    };
    for part in parts {
        if cancel.load(Ordering::Relaxed) {
            rollback(&uploaded);
            return Err(CANCELLED.to_string());
        }
        if let Some(limit) = target_limit {
            if part.size > limit {
                let src = crate::file::open_local_part_source(&part.path)?;
                let container = crate::file::open_part_container(&src, root)?;
                let produced = crate::file::rechunk_container_to_files(
                    src,
                    &container,
                    scratch_dir,
                    limit,
                    root,
                )?;
                let mut failure: Option<String> = None;
                for i in 0..produced.len() {
                    if cancel.load(Ordering::Relaxed) {
                        for (p, _) in produced.iter().skip(i) {
                            let _ = fs::remove_file(p);
                        }
                        failure = Some(CANCELLED.to_string());
                        break;
                    }
                    let (tmp_path, tmp_size) = (&produced[i].0, produced[i].1);
                    let res = ctx.upload_relay_part(parent_rel, tmp_path, tmp_size, root, cancel);
                    let _ = fs::remove_file(tmp_path);
                    match res {
                        Ok(name) => {
                            uploaded.push(name.clone());
                            new_names.push(name);
                        }
                        Err(e) => {
                            for (p, _) in produced.iter().skip(i + 1) {
                                let _ = fs::remove_file(p);
                            }
                            failure = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = failure {
                    rollback(&uploaded);
                    return Err(e);
                }
                continue;
            }
        }
        match ctx.upload_relay_part(parent_rel, &part.path, part.size, root, cancel) {
            Ok(name) => {
                uploaded.push(name.clone());
                new_names.push(name);
            }
            Err(e) => {
                rollback(&uploaded);
                return Err(e);
            }
        }
    }
    Ok(new_names)
}

#[allow(clippy::too_many_arguments)]
fn copy_one_target(
    cfg: &RunCtx,
    plan: &TargetPlan,
    rel: &str,
    meta: Meta,
    info: &SrcFileInfo,
    relay: &RelayBundle,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err(CANCELLED.to_string());
    }
    let (parent_rel, name) = split_parent(rel);
    let target_limit: Option<u64> = match &plan.ctx.loc {
        LocRuntime::EncRemote { plugin, .. } => {
            plugin.max_part_mb().map(|mb| mb as u64 * 1024 * 1024)
        }
        LocRuntime::EncLocal { .. } => None,
    };
    let new_names = upload_file_parts(
        &plan.ctx,
        parent_rel,
        &relay.parts,
        &relay.dir,
        target_limit,
        &cfg.root,
        cancel,
    )?;
    let entry = IndexEntry {
        name: name.to_string(),
        kind: EntryKind::File,
        phys: String::new(),
        parts: new_names,
        size: meta.size,
        mtime: meta.mtime,
        mime: info
            .mime
            .clone()
            .filter(|m| !m.is_empty())
            .or_else(|| guess_mime(name)),
        phys_base: None,
        dir_size: None,
    };
    match plan.ctx.commit_file_entry(parent_rel, &entry, &cfg.root) {
        Ok(old) => {
            if let Some(old) = old {
                plan.ctx.cleanup_old_entry(parent_rel, &old, &cfg.root);
            }
            Ok(())
        }
        Err(e) => {
            if let Ok(dir) = plan.ctx.ensure_dir(parent_rel, &cfg.root) {
                for up in &entry.parts {
                    plan.ctx.remove_obj(&plan.ctx.join(&dir, up));
                }
            }
            Err(format!("写入目标索引失败：{e}"))
        }
    }
}

// ───────────────────────── 调度与对外管理 ─────────────────────────

struct TaskRt {
    running: bool,
    cancel: Arc<AtomicBool>,
    progress: Option<SyncProgress>,
    waiting_for: Option<String>,
    next_run_at: Option<i64>,
    last: Option<LastRun>,
    last_progress_emit: Instant,
}

impl Default for TaskRt {
    fn default() -> Self {
        Self {
            running: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: None,
            waiting_for: None,
            next_run_at: None,
            last: None,
            last_progress_emit: Instant::now() - Duration::from_secs(10),
        }
    }
}

struct ManagerInner {
    tasks: Vec<SyncTask>,
    rt: HashMap<String, TaskRt>,
    global_running: bool,
}

/// 镜像同步管理器：任务配置、调度线程与运行状态；挂在 `AppState.sync`。
pub struct SyncManager {
    app: AppHandle,
    inner: Mutex<ManagerInner>,
}

impl SyncManager {
    pub fn new(app: AppHandle) -> Arc<Self> {
        let tasks = load_tasks();
        let now = now_secs();
        let mut rt = HashMap::new();
        for t in &tasks {
            let st = load_state(&t.id);
            let last_at = st.last.as_ref().map(|l| l.at);
            let next = if t.enabled {
                initial_next(t, last_at, now)
            } else {
                None
            };
            rt.insert(
                t.id.clone(),
                TaskRt {
                    last: st.last,
                    next_run_at: next,
                    ..Default::default()
                },
            );
        }
        Arc::new(Self {
            app,
            inner: Mutex::new(ManagerInner {
                tasks,
                rt,
                global_running: false,
            }),
        })
    }

    /// 启动调度线程（15 秒 tick；启动后已到期的任务会尽快补跑）。
    pub fn start(self: &Arc<Self>) {
        let mgr = self.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(15));
            mgr.tick();
        });
        // 启动后先 tick 一次，让到期任务不必等满 15 秒
        let mgr2 = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            mgr2.tick();
        });
    }

    fn snapshot(&self) -> Vec<SyncTaskView> {
        let g = self.inner.lock().unwrap();
        g.tasks
            .iter()
            .map(|t| {
                let r = g.rt.get(&t.id);
                SyncTaskView {
                    task: t.clone(),
                    running: r.map(|x| x.running).unwrap_or(false),
                    waiting_for: r.and_then(|x| x.waiting_for.clone()),
                    progress: r.and_then(|x| x.progress.clone()),
                    next_run_at: r.and_then(|x| x.next_run_at),
                    last: r.and_then(|x| x.last.clone()),
                }
            })
            .collect()
    }

    fn emit(&self) {
        let _ = self.app.emit("sync://changed", self.snapshot());
    }

    fn connected_remotes(&self) -> HashSet<String> {
        let state = self.app.state::<AppState>();
        let list: HashSet<String> = state.remotes.lock().unwrap().keys().cloned().collect();
        list
    }

    fn missing_spaces(&self, task: &SyncTask) -> Vec<String> {
        let connected = self.connected_remotes();
        let mut urls: Vec<String> = Vec::new();
        let mut push = |u: Option<&str>| {
            if let Some(u) = u {
                if !connected.contains(u) && !urls.iter().any(|x| x == u) {
                    urls.push(u.to_string());
                }
            }
        };
        push(task.source.remote_url());
        for t in &task.targets {
            push(t.remote_url());
        }
        urls
    }

    pub fn list(&self) -> Vec<SyncTaskView> {
        self.snapshot()
    }

    /// 是否有镜像任务正在运行（含排队启动中的）。
    pub fn is_running(&self) -> bool {
        let g = self.inner.lock().unwrap();
        g.global_running || g.rt.values().any(|r| r.running)
    }

    fn tick(self: &Arc<Self>) {
        let now = now_secs();
        let mut to_launch: Option<String> = None;
        let mut changed = false;
        {
            let mut g = self.inner.lock().unwrap();
            // 维护操作（清理孤儿）期间不启动新任务，避免误删在途上传的分片。
            if self.app.state::<AppState>().maintenance.load(Ordering::SeqCst) {
                return;
            }
            if g.global_running {
                return;
            }
            let ids: Vec<String> = g.tasks.iter().map(|t| t.id.clone()).collect();
            for id in ids {
                let Some(task) = g.tasks.iter().find(|t| t.id == id).cloned() else {
                    continue;
                };
                let rt = g.rt.entry(id.clone()).or_default();
                if !task.enabled || rt.running {
                    continue;
                }
                let due = rt.next_run_at.map(|t| t <= now).unwrap_or(false) || rt.waiting_for.is_some();
                if !due {
                    continue;
                }
                let missing = self.missing_spaces(&task);
                if !missing.is_empty() {
                    let msg = missing.join("、");
                    if rt.waiting_for.as_deref() != Some(msg.as_str()) {
                        rt.waiting_for = Some(msg);
                        changed = true;
                    }
                    continue;
                }
                if rt.waiting_for.is_some() {
                    rt.waiting_for = None;
                }
                rt.running = true;
                rt.cancel = Arc::new(AtomicBool::new(false));
                rt.progress = Some(SyncProgress {
                    label: "准备中…".to_string(),
                    ..Default::default()
                });
                rt.next_run_at = next_after(&task, now);
                g.global_running = true;
                to_launch = Some(id);
                changed = true;
                break;
            }
        }
        if changed {
            self.emit();
        }
        if let Some(id) = to_launch {
            self.spawn_run(id);
        }
    }

    fn spawn_run(self: &Arc<Self>, id: String) {
        let mgr = self.clone();
        std::thread::spawn(move || {
            mgr.execute(id);
        });
    }

    pub fn run_now(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        let Some(task) = g.tasks.iter().find(|t| t.id == id).cloned() else {
            return Err("任务不存在".to_string());
        };
        if self.app.state::<AppState>().maintenance.load(Ordering::SeqCst) {
            return Err("正在执行维护操作（清理孤儿），请稍后再试".to_string());
        }
        if g.global_running {
            return Err("已有镜像任务正在运行，请稍候".to_string());
        }
        let missing = self.missing_spaces(&task);
        if !missing.is_empty() {
            return Err(format!("网盘空间未连接：{}", missing.join("、")));
        }
        let rt = g.rt.entry(id.to_string()).or_default();
        if rt.running {
            return Err("该任务正在运行".to_string());
        }
        rt.running = true;
        rt.cancel = Arc::new(AtomicBool::new(false));
        rt.waiting_for = None;
        rt.progress = Some(SyncProgress {
            label: "准备中…".to_string(),
            ..Default::default()
        });
        // 手动触发同样重排下一次计划时间，避免刚手动跑完马上又自动跑
        rt.next_run_at = if task.enabled {
            next_after(&task, now_secs())
        } else {
            None
        };
        g.global_running = true;
        drop(g);
        self.emit();
        self.spawn_run(id.to_string());
        Ok(())
    }

    pub fn cancel(&self, id: &str) -> Result<(), String> {
        let g = self.inner.lock().unwrap();
        let Some(rt) = g.rt.get(id) else {
            return Err("任务不存在".to_string());
        };
        if !rt.running {
            return Err("任务当前没有在运行".to_string());
        }
        rt.cancel.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub fn save_task(&self, task: SyncTask) -> Result<SyncTaskView, String> {
        let mut task = task;
        validate_task(&mut task)?;
        let mut g = self.inner.lock().unwrap();
        if let Some(rt) = g.rt.get(&task.id) {
            if rt.running {
                return Err("任务正在运行，请先取消或等待完成再修改".to_string());
            }
        }
        let now = now_secs();
        let last_at = g.rt.get(&task.id).and_then(|r| r.last.as_ref().map(|l| l.at));
        let next = if task.enabled {
            initial_next(&task, last_at, now)
        } else {
            None
        };
        if let Some(slot) = g.tasks.iter_mut().find(|t| t.id == task.id) {
            *slot = task.clone();
        } else {
            g.tasks.push(task.clone());
        }
        let tasks_now = g.tasks.clone();
        let rt = g.rt.entry(task.id.clone()).or_default();
        rt.next_run_at = next;
        rt.waiting_for = None;
        if !task.enabled {
            rt.waiting_for = None;
        }
        drop(g);
        save_tasks(&tasks_now)?;
        self.emit();
        Ok(self
            .snapshot()
            .into_iter()
            .find(|v| v.task.id == task.id)
            .unwrap_or(SyncTaskView {
                task,
                running: false,
                waiting_for: None,
                progress: None,
                next_run_at: next,
                last: None,
            }))
    }

    pub fn delete_task(&self, id: &str) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        if g.rt.get(id).map(|r| r.running).unwrap_or(false) {
            return Err("任务正在运行，请先取消再删除".to_string());
        }
        g.tasks.retain(|t| t.id != id);
        g.rt.remove(id);
        let tasks_now = g.tasks.clone();
        drop(g);
        save_tasks(&tasks_now)?;
        if let Some(p) = state_path(id) {
            let _ = fs::remove_file(p);
        }
        if let Some(dir) = settings::data_dir() {
            // 中转目录在该任务下的残留一起清掉
            let settings = self.app.state::<AppState>().settings.lock().unwrap().clone();
            let relay = settings::relay_dir(&settings).join("sync").join(id);
            let _ = dir;
            let _ = fs::remove_dir_all(relay);
        }
        self.emit();
        Ok(())
    }

    fn execute(self: &Arc<Self>, id: String) {
        let task = {
            let g = self.inner.lock().unwrap();
            g.tasks.iter().find(|t| t.id == id).cloned()
        };
        let cancel = {
            let g = self.inner.lock().unwrap();
            g.rt
                .get(&id)
                .map(|r| r.cancel.clone())
                .unwrap_or_else(|| Arc::new(AtomicBool::new(false)))
        };
        let mut last = match task.clone() {
            Some(t) => self.execute_inner(&t, &cancel),
            None => LastRun {
                at: now_secs(),
                status: "failed".to_string(),
                summary: "任务不存在".to_string(),
                first_error: Some("任务不存在".to_string()),
                ..Default::default()
            },
        };
        last.at = now_secs();
        // 更新运行态
        {
            let mut g = self.inner.lock().unwrap();
            g.global_running = false;
            if let Some(rt) = g.rt.get_mut(&id) {
                rt.running = false;
                rt.progress = None;
                rt.cancel = Arc::new(AtomicBool::new(false));
                rt.last = Some(last.clone());
            }
        }
        if let Some(t) = task {
            let mut st = load_state(&t.id);
            // relays 已在运行结束时写盘（execute_inner 内）；这里只更新 last
            st.last = Some(last);
            let _ = save_state(&t.id, &st);
        }
        self.emit();
    }

    fn execute_inner(&self, task: &SyncTask, cancel: &Arc<AtomicBool>) -> LastRun {
        let state = self.app.state::<AppState>();
        let root = state.root.duplicate();
        let settings_now = state.settings.lock().unwrap().clone();
        let sync_parallel = settings_now
            .sync_parallel
            .unwrap_or(settings::DEFAULT_SYNC_PARALLEL)
            .clamp(1, 16);
        let relay_base = settings::relay_dir(&settings_now).join("sync");

        let source = match resolve_loc(&self.app, &task.source, false, &root) {
            Ok(l) => l,
            Err(e) => {
                return LastRun {
                    at: now_secs(),
                    status: "failed".to_string(),
                    summary: format!("源不可用：{e}"),
                    first_error: Some(e),
                    failed: 1,
                    ..Default::default()
                };
            }
        };
        let mut targets = Vec::new();
        for t in &task.targets {
            match resolve_loc(&self.app, t, true, &root) {
                Ok(l) => targets.push(l),
                Err(e) => {
                    return LastRun {
                        at: now_secs(),
                        status: "failed".to_string(),
                        summary: format!("目标不可用：{e}"),
                        first_error: Some(e),
                        failed: 1,
                        ..Default::default()
                    };
                }
            }
        }
        let st = load_state(&task.id);
        let ctx = RunCtx {
            root: root.duplicate(),
            relay_base,
            sync_parallel,
            cancel,
        };
        let mgr = self;
        let task_id = task.id.clone();
        let report = move |rep: Report| {
            mgr.report_progress(&task_id, rep);
        };
        let (last, st2) = run_mirror(&ctx, &task.id, &source, &targets, st, &report);
        if let Err(e) = save_state(&task.id, &st2) {
            eprintln!("[同步] 保存任务状态失败：{e}");
        }
        last
    }

    fn report_progress(&self, id: &str, rep: Report) {
        let mut g = self.inner.lock().unwrap();
        let mut emit = false;
        if let Some(rt) = g.rt.get_mut(id) {
            if rt.running {
                rt.progress = Some(SyncProgress {
                    label: rep.label,
                    done: rep.done,
                    total: rep.total,
                    files_done: rep.files_done,
                    files_total: rep.files_total,
                });
                if rt.last_progress_emit.elapsed() >= Duration::from_millis(200) {
                    rt.last_progress_emit = Instant::now();
                    emit = true;
                }
            }
        }
        drop(g);
        if emit {
            self.emit_views();
        }
    }

    fn emit_views(&self) {
        let _ = self.app.emit("sync://changed", self.snapshot());
    }
}

// ───────────────────────── 任务校验与位置解析 ─────────────────────────

fn validate_loc(loc: &mut SyncLoc, label: &str) -> Result<(), String> {
    match loc {
        SyncLoc::Local { dir } => {
            *dir = dir.trim().to_string();
            if dir.is_empty() {
                return Err(format!("{label}未填写本机加密目录"));
            }
            Ok(())
        }
        SyncLoc::Remote { url, sub } => {
            *url = url.trim().to_string();
            if url.is_empty() {
                return Err(format!("{label}未选择网盘空间"));
            }
            *sub = norm_sub(sub);
            Ok(())
        }
    }
}

fn validate_task(task: &mut SyncTask) -> Result<(), String> {
    task.name = task.name.trim().to_string();
    if task.name.is_empty() {
        task.name = "镜像任务".to_string();
    }
    validate_loc(&mut task.source, "源")?;
    if task.targets.is_empty() {
        return Err("至少需要一个目标".to_string());
    }
    for (i, t) in task.targets.iter_mut().enumerate() {
        validate_loc(t, &format!("目标 {} ", i + 1))?;
        if task.source.same(t) {
            return Err(format!("目标 {} 与源位置相同", i + 1));
        }
    }
    for i in 0..task.targets.len() {
        for j in (i + 1)..task.targets.len() {
            if task.targets[i].same(&task.targets[j]) {
                return Err(format!("目标 {} 与目标 {} 重复", i + 1, j + 1));
            }
        }
    }
    if let Some(m) = task.interval_minutes {
        if !(1..=1440).contains(&m) {
            return Err("间隔分钟数应为 1~1440 的正整数，或留空表示不用间隔定时".to_string());
        }
    }
    if let Some(d) = &task.daily_at {
        let trimmed = d.trim().to_string();
        if trimmed.is_empty() {
            task.daily_at = None;
        } else if let Some(hm) = parse_daily(&trimmed) {
            // 时、分、秒全为 0 视为未启用固定时刻
            task.daily_at = if hm == (0, 0, 0) { None } else { Some(trimmed) };
        } else {
            return Err("每天定时格式应为 HH:MM 或 HH:MM:SS（如 02:30 或 02:30:15）".to_string());
        }
    }
    if task.id.trim().is_empty() {
        task.id = random_name();
    }
    if task.created_at == 0 {
        task.created_at = now_secs();
    }
    Ok(())
}

fn prepare_enc_dir(dir: &Path, create: bool, allow_empty: bool, root: &RootKey) -> Result<(), String> {
    let idx_file = dir.join(index::INDEX_NAME);
    if dir.exists() {
        if !dir.is_dir() {
            return Err(format!("不是目录：{}", dir.display()));
        }
        if !idx_file.exists() {
            let nonempty = fs::read_dir(dir)
                .map_err(|e| format!("读取目录失败：{e}"))?
                .next()
                .is_some();
            if nonempty {
                return Err(format!(
                    "该目录不是加密目录（缺少 {}）：{}",
                    index::INDEX_NAME,
                    dir.display()
                ));
            }
        }
        index::load_local(dir, root)?;
        Ok(())
    } else if create {
        fs::create_dir_all(dir).map_err(|e| format!("创建目录失败：{e}"))?;
        index::save_local(dir, root, &IndexFile::default())?;
        Ok(())
    } else if allow_empty {
        Err(format!("源目录不存在：{}", dir.display()))
    } else {
        Err(format!("目录不存在：{}", dir.display()))
    }
}

fn remote_work_dir(plugin: &Arc<Plugin>, create: bool) -> Result<String, String> {
    let path = format!("/{}", remote::WORK_DIR_NAME);
    match plugin.stat(&path) {
        Ok(e) if e.kind == fsc_plugin::EntryKind::Dir => Ok(path),
        Ok(_) => Err(format!("网盘根目录同名位置不是文件夹：{path}")),
        Err(e) if create && index::is_missing_error(&e) => {
            plugin
                .mkdir(&path)
                .map_err(|err| format!("创建网盘工作目录失败：{err}"))?;
            Ok(path)
        }
        Err(e) => Err(format!("网盘工作目录不可用：{e}")),
    }
}

fn create_named_remote_dir(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    parent_key: &str,
    name: &str,
) -> Result<String, String> {
    let _guard = index::lock_mutations();
    let parent_real = remote::resolve_dir_real(plugin, indices, root, parent_key)?;
    let mut idx = index::load_remote(plugin, &parent_real, root)?;
    if let Some(e) = idx.entries.iter().find(|e| e.is_dir() && e.name == name) {
        return Ok(e.phys.clone());
    }
    if idx.entries.iter().any(|e| !e.is_dir() && e.name == name) {
        return Err(format!("网盘目录里同名位置是文件：{name}"));
    }
    let phys = random_name();
    let child_real = remote::join(&parent_real, &phys);
    plugin.mkdir(&child_real)?;
    // 空子索引懒创建：缺失索引按空处理，省掉一轮上传/MOVE/校验请求
    idx.entries.push(IndexEntry {
        name: name.to_string(),
        kind: EntryKind::Dir,
        phys: phys.clone(),
        parts: Vec::new(),
        size: 0,
        mtime: now_secs(),
        mime: None,
        phys_base: None,
        dir_size: None,
    });
    if let Err(e) = index::save_remote(plugin, &parent_real, root, &idx) {
        let _ = plugin.remove(&child_real);
        return Err(e);
    }
    remote::put_cache(indices, &parent_real, &idx);
    Ok(phys)
}

/// 把「工作目录下的相对路径 sub」解析成网盘逻辑 key 与真实物理路径；`create` 为真时缺失目录会创建。
fn resolve_remote_enc(
    plugin: &Arc<Plugin>,
    indices: &Arc<Mutex<RemoteCache>>,
    root: &RootKey,
    sub: &str,
    create: bool,
) -> Result<(String, String), String> {
    let mut key = remote_work_dir(plugin, create)?;
    for seg in sub.split('/').filter(|s| !s.is_empty()) {
        let parent_real = remote::resolve_dir_real(plugin, indices, root, &key)?;
        let idx = index::load_remote_forced(plugin, indices, &parent_real, root)?;
        match idx.entries.iter().find(|e| e.is_dir() && e.name == seg) {
            Some(e) => key = remote::join(&key, &e.phys),
            None if create => {
                let phys = create_named_remote_dir(plugin, indices, root, &key, seg)?;
                key = remote::join(&key, &phys);
            }
            None => return Err(format!("网盘空间里找不到目录：{seg}")),
        }
    }
    let real = remote::resolve_dir_real(plugin, indices, root, &key)?;
    Ok((key, real))
}

fn resolve_loc(app: &AppHandle, loc: &SyncLoc, for_target: bool, root: &RootKey) -> Result<LocRuntime, String> {
    match loc {
        SyncLoc::Local { dir } => {
            let p = PathBuf::from(dir.trim());
            if p.as_os_str().is_empty() {
                return Err("未填写本机加密目录".to_string());
            }
            prepare_enc_dir(&p, for_target, true, root)?;
            Ok(LocRuntime::EncLocal { dir: p })
        }
        SyncLoc::Remote { url, sub } => {
            let state = app.state::<AppState>();
            let guard = state.remotes.lock().unwrap();
            let conn = guard
                .get(url)
                .ok_or_else(|| format!("网盘空间未连接：{url}"))?;
            let plugin = conn.plugin.clone();
            let indices = conn.indices.clone();
            drop(guard);
            let (logical, real) = resolve_remote_enc(&plugin, &indices, root, sub, for_target)?;
            Ok(LocRuntime::EncRemote {
                url: url.clone(),
                plugin,
                indices,
                logical,
                real,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsc_core::{encrypt_stream, EncryptOptions, DEFAULT_CHUNK_SIZE};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fsc-sync-{tag}-{}-{}",
            std::process::id(),
            random_name()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn enc(dir: &Path) -> LocRuntime {
        LocRuntime::EncLocal {
            dir: dir.to_path_buf(),
        }
    }

    fn run(
        cfg: &RunCtx,
        task: &str,
        src: &LocRuntime,
        targets: &[LocRuntime],
        st: TaskState,
    ) -> (LastRun, TaskState) {
        let report = |_r: Report| {};
        run_mirror(cfg, task, src, targets, st, &report)
    }

    /// 在加密目录树里建好父目录链（缺失就建随机物理目录 + 空索引 + 父索引条目），返回该目录物理路径。
    fn ensure_enc_parent(root_dir: &Path, rel: &str, root: &RootKey) -> Result<PathBuf, String> {
        let mut dir = root_dir.to_path_buf();
        for seg in rel.split('/').filter(|s| !s.is_empty()) {
            let mut idx = index::load_local(&dir, root)?;
            let phys = match idx.entries.iter().find(|e| e.is_dir() && e.name == seg) {
                Some(e) => e.phys.clone(),
                None => {
                    let phys = random_name();
                    let child = dir.join(&phys);
                    fs::create_dir_all(&child).map_err(|e| e.to_string())?;
                    index::save_local(&child, root, &IndexFile::default())?;
                    idx.entries.push(IndexEntry {
                        name: seg.to_string(),
                        kind: EntryKind::Dir,
                        phys: phys.clone(),
                        parts: Vec::new(),
                        size: 0,
                        mtime: 700,
                        mime: None,
                        phys_base: None,
                        dir_size: None,
                    });
                    index::save_local(&dir, root, &idx)?;
                    phys
                }
            };
            dir = dir.join(&phys);
        }
        Ok(dir)
    }

    fn write_enc_dir(root_dir: &Path, rel: &str, root: &RootKey) {
        ensure_enc_parent(root_dir, rel, root).unwrap();
    }

    /// 直接在加密目录里写入一个合法的加密文件条目（测试造源/造目标用）。
    fn write_enc_file(root_dir: &Path, rel: &str, data: &[u8], mtime: i64, root: &RootKey) {
        let (parent_rel, name) = split_parent(rel);
        let dir = ensure_enc_parent(root_dir, parent_rel, root).unwrap();
        let part = random_name();
        let mut f = File::create(dir.join(&part)).unwrap();
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        let mut slice = data;
        encrypt_stream(&mut slice, data.len() as u64, root, &opts, &mut f).unwrap();
        f.flush().unwrap();
        let entry = IndexEntry {
            name: name.to_string(),
            kind: EntryKind::File,
            phys: String::new(),
            parts: vec![part],
            size: data.len() as u64,
            mtime,
            mime: guess_mime(name),
            phys_base: None,
            dir_size: None,
        };
        let mut idx = index::load_local(&dir, root).unwrap();
        if let Some(pos) = idx.entries.iter().position(|e| e.name == name) {
            idx.entries[pos] = entry;
        } else {
            idx.entries.push(entry);
        }
        index::save_local(&dir, root, &idx).unwrap();
    }

    fn remove_enc_entry(root_dir: &Path, rel: &str, root: &RootKey) {
        let (parent_rel, name) = split_parent(rel);
        let dir = ensure_enc_parent(root_dir, parent_rel, root).unwrap();
        let mut idx = index::load_local(&dir, root).unwrap();
        idx.entries.retain(|e| e.name != name);
        index::save_local(&dir, root, &idx).unwrap();
    }

    fn read_enc_file(target_root: &Path, rel: &str, root: &RootKey) -> Result<Vec<u8>, String> {
        let segs: Vec<&str> = rel.split('/').collect();
        let mut dir = target_root.to_path_buf();
        let mut idx = index::load_local(&dir, root)?;
        for seg in &segs[..segs.len() - 1] {
            let e = idx
                .entries
                .iter()
                .find(|e| e.is_dir() && e.name == *seg)
                .ok_or_else(|| format!("缺少目录 {seg}"))?
                .clone();
            dir = dir.join(&e.phys);
            idx = index::load_local(&dir, root)?;
        }
        let name = *segs.last().unwrap();
        let e = idx
            .entries
            .iter()
            .find(|e| !e.is_dir() && e.name == name)
            .ok_or_else(|| format!("缺少文件 {name}"))?
            .clone();
        let opened = crate::file::FileLoc::Local {
            parent: dir,
            entry: e,
        }
        .open(root)?;
        let mut out = Vec::new();
        opened.decrypt_to(&mut out)?;
        Ok(out)
    }

    fn has_dir(root_dir: &Path, name: &str, root: &RootKey) -> bool {
        index::load_local(root_dir, root)
            .map(|idx| idx.entries.iter().any(|e| e.is_dir() && e.name == name))
            .unwrap_or(false)
    }

    fn count_data_files(dir: &Path) -> usize {
        let mut n = 0usize;
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    n += count_data_files(&p);
                } else {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if !name.starts_with(".fscindex") {
                        n += 1;
                    }
                }
            }
        }
        n
    }

    fn list_dir_names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    fn test_cfg<'a>(root: &RootKey, relay_base: &Path, cancel: &'a AtomicBool) -> RunCtx<'a> {
        RunCtx {
            root: root.duplicate(),
            relay_base: relay_base.to_path_buf(),
            sync_parallel: 5,
            cancel,
        }
    }

    /// 加密源 → 两个本机加密目标：首次分发（含空目录/排除）；二次全跳过；改文件覆盖并清旧片；删文件镜像删除。
    #[test]
    fn mirror_enc_to_two_enc_targets_mirror() {
        let base = temp_dir("enc2two");
        let root = RootKey::from_bytes([51u8; 32]);
        let src = temp_dir("src");
        let t1 = temp_dir("t1");
        let t2 = temp_dir("t2");
        let relay = base.join("relay");
        write_enc_file(&src, "a.txt", b"alpha-1", 1000, &root);
        write_enc_file(&src, "sub/b.bin", b"beta-1", 1001, &root);
        write_enc_dir(&src, "empty_dir", &root);

        let cancel = AtomicBool::new(false);
        let cfg = test_cfg(&root, &relay, &cancel);
        let targets = vec![enc(&t1), enc(&t2)];
        let (last, st) = run(&cfg, "task1", &enc(&src), &targets, TaskState::default());
        assert_eq!(last.status, "done", "{}", last.summary);
        assert_eq!(last.copied, 4, "2 文件 × 2 目标");
        assert_eq!(last.failed, 0);
        assert!(st.relays.is_empty());
        for t in [&t1, &t2] {
            assert_eq!(read_enc_file(t, "a.txt", &root).unwrap(), b"alpha-1");
            assert_eq!(read_enc_file(t, "sub/b.bin", &root).unwrap(), b"beta-1");
            assert!(has_dir(t, "empty_dir", &root));
        }
        assert!(list_dir_names(&relay.join("task1")).is_empty(), "中转应在全部目标成功后清空");

        // 二次运行：全部跳过，不新增物理文件
        let files_before = (count_data_files(&t1), count_data_files(&t2));
        let (last2, _) = run(&cfg, "task1", &enc(&src), &targets, TaskState::default());
        assert_eq!(last2.status, "done", "{}", last2.summary);
        assert_eq!(last2.copied, 0);
        assert_eq!(last2.skipped, 2);
        assert_eq!((count_data_files(&t1), count_data_files(&t2)), files_before);

        // 源覆盖 a.txt：两目标替换为新内容，旧分片删除（目标物理分片数不变）
        write_enc_file(&src, "a.txt", b"alpha-2-changed", 1100, &root);
        let (last3, _) = run(&cfg, "task1", &enc(&src), &targets, TaskState::default());
        assert_eq!(last3.status, "done", "{}", last3.summary);
        assert_eq!(last3.copied, 2);
        assert_eq!((count_data_files(&t1), count_data_files(&t2)), files_before);
        for t in [&t1, &t2] {
            assert_eq!(read_enc_file(t, "a.txt", &root).unwrap(), b"alpha-2-changed");
        }

        // 源删除 sub/b.bin：两目标镜像删除对应条目
        remove_enc_entry(&src, "sub/b.bin", &root);
        let (last4, _) = run(&cfg, "task1", &enc(&src), &targets, TaskState::default());
        assert_eq!(last4.status, "done", "{}", last4.summary);
        assert!(last4.deleted >= 2, "两目标各删 1 项：{}", last4.summary);
        for t in [&t1, &t2] {
            assert!(read_enc_file(t, "sub/b.bin", &root).is_err());
            assert_eq!(read_enc_file(t, "a.txt", &root).unwrap(), b"alpha-2-changed");
        }
        let _ = fs::remove_dir_all(&base);
        for d in [&src, &t1, &t2] {
            let _ = fs::remove_dir_all(d);
        }
    }

    /// 源侧索引损坏的目录受保护：目标对应目录（含其下文件）保留不动；其余多余条目照常删除。
    #[test]
    fn protected_source_dir_keeps_target_subtree() {
        let base = temp_dir("keep_ancestor");
        let root = RootKey::from_bytes([52u8; 32]);
        let src = temp_dir("k_src");
        let t = temp_dir("k_t");
        write_enc_file(&src, "keep.txt", b"keep", 120, &root);
        write_enc_dir(&src, "bad", &root);
        // 把源里 bad 子目录的索引写成坏数据：扫描时该目录受保护（不参与镜像也不删目标对应项）
        let root_idx = index::load_local(&src, &root).unwrap();
        let bad_phys = root_idx
            .entries
            .iter()
            .find(|e| e.is_dir() && e.name == "bad")
            .unwrap()
            .phys
            .clone();
        fs::write(src.join(&bad_phys).join(index::INDEX_NAME), b"not-an-index").unwrap();
        write_enc_file(&t, "bad/old.txt", b"old", 120, &root);
        write_enc_file(&t, "gone.txt", b"gone", 120, &root);

        let cancel = AtomicBool::new(false);
        let cfg = test_cfg(&root, &base.join("relay"), &cancel);
        let (l1, _) = run(&cfg, "m", &enc(&src), &[enc(&t)], TaskState::default());
        assert_eq!(l1.status, "done", "{}", l1.summary);
        assert_eq!(read_enc_file(&t, "keep.txt", &root).unwrap(), b"keep");
        assert!(read_enc_file(&t, "gone.txt", &root).is_err(), "多余条目应删除");
        // 受保护目录 bad 及其内容保留不动
        assert_eq!(read_enc_file(&t, "bad/old.txt", &root).unwrap(), b"old");
        let _ = fs::remove_dir_all(&base);
        for d in [&src, &t] {
            let _ = fs::remove_dir_all(d);
        }
    }

    /// 多目标中有一个提交失败（索引只读）：成功目标照常完成，中转保留并记入 state，下轮复用且全成功后清理。
    #[test]
    fn failed_target_keeps_relay_for_next_run() {
        let base = temp_dir("relaykeep");
        let root = RootKey::from_bytes([53u8; 32]);
        let src = temp_dir("r_src");
        let t1 = temp_dir("r_t1");
        let t2 = temp_dir("r_t2");
        write_enc_file(&src, "a.txt", b"relay-data", 120, &root);
        // t2 预置一个条目并把根索引设为只读：扫描/上传成功但提交索引失败，确定性制造单目标失败
        write_enc_file(&t2, "seed.txt", b"seed", 100, &root);
        let t2_index = t2.join(index::INDEX_NAME);
        let mut perm = fs::metadata(&t2_index).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&t2_index, perm.clone()).unwrap();

        let cancel = AtomicBool::new(false);
        let cfg = test_cfg(&root, &base.join("relay"), &cancel);
        let (last, st) = run(
            &cfg,
            "t4",
            &enc(&src),
            &[enc(&t1), enc(&t2)],
            TaskState::default(),
        );
        assert_eq!(last.status, "failed", "{}", last.summary);
        assert_eq!(last.copied, 1, "t1 应成功");
        assert!(last.failed >= 1, "t2 应失败：{}", last.summary);
        assert_eq!(read_enc_file(&t1, "a.txt", &root).unwrap(), b"relay-data");
        assert_eq!(st.relays.len(), 1, "部分失败应保留中转记录");
        let rec = st.relays[0].clone();
        let rec_dir = rec.dir.clone();
        assert!(Path::new(&rec_dir).is_dir());
        assert_eq!(rec.part_sizes.len(), 1);

        // 恢复可写并清理只读属性；换成新目标再跑：复用保留的中转成功，中转与记录清理
        perm.set_readonly(false);
        fs::set_permissions(&t2_index, perm).unwrap();
        let t1b = temp_dir("r_t1b");
        let (last2, st2) = run(&cfg, "t4", &enc(&src), &[enc(&t1b)], st);
        assert_eq!(last2.status, "done", "{}", last2.summary);
        assert_eq!(last2.copied, 1);
        assert!(st2.relays.is_empty());
        assert!(!Path::new(&rec_dir).exists());
        assert_eq!(read_enc_file(&t1b, "a.txt", &root).unwrap(), b"relay-data");
        let _ = fs::remove_dir_all(&base);
        for d in [&src, &t1, &t2, &t1b] {
            let _ = fs::remove_dir_all(d);
        }
    }

    /// 之前部分失败保留的中转记录，若该文件后续已无需复制（目标已同步），记录与中转目录应被清理。
    #[test]
    fn stale_relay_cleaned_when_no_longer_needed() {
        let base = temp_dir("stalelay");
        let root = RootKey::from_bytes([54u8; 32]);
        let src = temp_dir("s_src");
        let t1 = temp_dir("s_t1");
        let t2 = temp_dir("s_t2");
        write_enc_file(&src, "a.txt", b"keep-me", 120, &root);
        write_enc_file(&t2, "seed.txt", b"seed", 100, &root);
        let t2_index = t2.join(index::INDEX_NAME);
        let mut perm = fs::metadata(&t2_index).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&t2_index, perm.clone()).unwrap();
        let cancel = AtomicBool::new(false);
        let cfg = test_cfg(&root, &base.join("relay"), &cancel);
        let (l1, st1) = run(
            &cfg,
            "t",
            &enc(&src),
            &[enc(&t1), enc(&t2)],
            TaskState::default(),
        );
        assert_eq!(l1.status, "failed");
        assert_eq!(st1.relays.len(), 1);
        let dir1 = st1.relays[0].dir.clone();
        assert!(Path::new(&dir1).is_dir());

        // 只保留已同步的目标再跑一次：无需复制 → 旧中转记录与目录被清理
        let (l2, st2) = run(&cfg, "t", &enc(&src), &[enc(&t1)], st1);
        assert_eq!(l2.status, "done", "{}", l2.summary);
        assert_eq!(l2.copied, 0);
        assert!(st2.relays.is_empty());
        assert!(!Path::new(&dir1).exists());
        perm.set_readonly(false);
        fs::set_permissions(&t2_index, perm).unwrap();
        let _ = fs::remove_dir_all(&base);
        for d in [&src, &t1, &t2] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn task_validation_and_glob() {
        let mut t = SyncTask::default();
        t.name = "  ".to_string();
        t.source = SyncLoc::Local { dir: " C://data ".to_string() };
        t.targets = vec![SyncLoc::Remote { url: "tianyi://u".into(), sub: " /备份//子 ".into() }];
        validate_task(&mut t).unwrap();
        assert_eq!(t.name, "镜像任务");
        assert_eq!(t.source, SyncLoc::Local { dir: "C://data".into() });
        assert!(t.id.len() >= 8);
        assert_eq!(t.targets[0], SyncLoc::Remote { url: "tianyi://u".into(), sub: "备份/子".into() });
        // 目标与源相同 / 重复目标 / 非法时间 / 空目录
        let mut bad = t.clone();
        bad.targets.push(bad.source.clone());
        assert!(validate_task(&mut bad).is_err());
        let mut bad = t.clone();
        bad.targets = vec![t.targets[0].clone(), t.targets[0].clone()];
        assert!(validate_task(&mut bad).is_err());
        let mut bad = t.clone();
        bad.daily_at = Some("25:00".into());
        assert!(validate_task(&mut bad).is_err());
        let mut bad = t.clone();
        bad.source = SyncLoc::Local { dir: "  ".into() };
        assert!(validate_task(&mut bad).is_err());
        // 旧版明文位置任务无法反序列化为新模型（load_tasks 逐条跳过，不拖垮其它任务）
        let old_plain = r#"{ "id":"x", "name":"旧", "enabled":true,
            "source":{"kind":"plain","dir":"D://a"},
            "targets":[{"kind":"local","dir":"D://b"}] }"#;
        assert!(serde_json::from_str::<SyncTask>(old_plain).is_err());
        // 间隔 1~1440 或留空；每天 HH:MM[:SS]
        let mut ok = t.clone();
        ok.interval_minutes = Some(1440);
        ok.daily_at = Some("02:30:15".into());
        validate_task(&mut ok).unwrap();
        for bad_m in [0u64, 1441] {
            let mut b = t.clone();
            b.interval_minutes = Some(bad_m);
            assert!(validate_task(&mut b).is_err(), "interval {bad_m} 应被拒绝");
        }
        let mut b = t.clone();
        b.daily_at = Some("02:30:60".into());
        assert!(validate_task(&mut b).is_err());
        // 时、分、秒全为 0 视为未启用固定时刻
        let mut zero = t.clone();
        zero.daily_at = Some("00:00:00".into());
        validate_task(&mut zero).unwrap();
        assert!(zero.daily_at.is_none());
    }

    #[test]
    fn schedule_helpers() {
        let mut t = SyncTask::default();
        t.interval_minutes = Some(30);
        t.daily_at = None;
        assert_eq!(next_after(&t, 1000), Some(1000 + 1800));
        // 间隔过期：初始立即到期
        assert_eq!(initial_next(&t, Some(0), 5000), Some(5000));
        assert_eq!(initial_next(&t, Some(4900), 5000), Some(4900 + 1800));
        // 每天规则：next_daily_ts 落在未来 24h 内
        let now = now_secs();
        let hm = parse_daily("02:30").unwrap();
        let next = next_daily_ts(hm, now);
        assert!(next > now && next <= now + 86400 + 1);
        assert!(parse_daily("2:30").is_some());
        assert!(parse_daily("02:30:15").is_some());
        assert!(parse_daily("24:00").is_none());
        assert!(parse_daily("02:30:60").is_none());
        assert!(parse_daily("02:30:15:1").is_none());
    }

    /// 镜像同步目标写入：目标上限 1MiB（模拟蓝奏云）时源 2MiB 分片被重切成 2 个 1MiB 分片，明文一致；
    /// 无上限时保持原样单分片搬运。
    #[test]
    fn sync_upload_rechunks_2mb_part_for_1mb_target_limit() {
        use fsc_core::{encrypt_stream, EncryptOptions, DEFAULT_CHUNK_SIZE};
        let base = temp_dir("sync-rechunk");
        let root = RootKey::from_bytes([71u8; 32]);
        let data: Vec<u8> = (0..2 * 1024 * 1024u32).map(|i| ((i * 17 + 3) % 251) as u8).collect();
        let relay_dir = base.join("relay");
        std::fs::create_dir_all(&relay_dir).unwrap();
        let part_path = relay_dir.join("part_0");
        let mut sink = std::fs::File::create(&part_path).unwrap();
        encrypt_stream(
            &mut &data[..],
            data.len() as u64,
            &root,
            &EncryptOptions { chunk_size: DEFAULT_CHUNK_SIZE },
            &mut sink,
        )
        .unwrap();
        drop(sink);
        let part_size = std::fs::metadata(&part_path).unwrap().len();
        let relay = RelayBundle {
            dir: relay_dir.clone(),
            parts: vec![RelayPart { path: part_path, size: part_size }],
        };
        let target_dir = base.join("target");
        std::fs::create_dir_all(&target_dir).unwrap();
        let ctx = TargetCtx::new(LocRuntime::EncLocal { dir: target_dir.clone() });
        let cancel = AtomicBool::new(false);

        // 上限 1MiB：应拆成 2 个分片
        let names = upload_file_parts(&ctx, "", &relay.parts, &relay.dir, Some(1024 * 1024), &root, &cancel)
            .expect("rechunk upload");
        assert_eq!(names.len(), 2, "2MiB 源分片在 1MiB 上限下应拆成 2 个目标分片");
        for name in &names {
            let len = std::fs::metadata(target_dir.join(name)).unwrap().len();
            assert!(len < 1024 * 1024 + 4096, "目标分片应≈1MiB，实际 {len}");
        }
        let entry = IndexEntry {
            name: "photo.bin".to_string(),
            kind: EntryKind::File,
            phys: String::new(),
            parts: names,
            size: data.len() as u64,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        };
        let file = crate::file::FileLoc::Local { parent: target_dir.clone(), entry }
            .open(&root)
            .unwrap();
        let mut out = Vec::new();
        file.decrypt_to(&mut out).unwrap();
        assert_eq!(out, data, "重分片后明文应与源一致");

        // 无上限：原样搬运（1 个分片，密文大小不变）
        let names1 = upload_file_parts(&ctx, "", &relay.parts, &relay.dir, None, &root, &cancel)
            .expect("verbatim upload");
        assert_eq!(names1.len(), 1);
        assert_eq!(std::fs::metadata(target_dir.join(&names1[0])).unwrap().len(), part_size);
        let entry1 = IndexEntry {
            name: "photo2.bin".to_string(),
            kind: EntryKind::File,
            phys: String::new(),
            parts: names1,
            size: data.len() as u64,
            mtime: 1,
            mime: None,
            phys_base: None,
            dir_size: None,
        };
        let file1 = crate::file::FileLoc::Local { parent: target_dir.clone(), entry: entry1 }
            .open(&root)
            .unwrap();
        let mut out1 = Vec::new();
        file1.decrypt_to(&mut out1).unwrap();
        assert_eq!(out1, data);
        let _ = std::fs::remove_dir_all(&base);
    }
}
