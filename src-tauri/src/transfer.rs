//! 传输队列：本地加密与解密导出排队执行，带进度、速度、剩余时间、取消与重试。
//! 状态变化通过 `transfer://changed` 事件推给前端；重试时跳过已完成的条目。

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fsc_core::{
    encrypt_stream, guess_mime, random_name, sealed_len, EncryptOptions, EntryKind, RootKey,
};
use fsc_plugin::Plugin;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::file::FileLoc;
use crate::index::{self, IndexEntry, IndexFile, RemoteCache};
use crate::ops::{export_path, mtime_of};
use crate::settings;
use crate::state::AppState;

const CANCELLED: &str = "已取消";
const MAX_DEPTH: usize = 64;

/// 加密的落点：本机目录或网盘目录。
#[derive(Clone)]
pub enum Destination {
    Local(PathBuf),
    Remote {
        plugin: Arc<Plugin>,
        url: String,
        dir: String,
        indices: Arc<Mutex<RemoteCache>>,
    },
}

impl Destination {
    /// 落点里某个目录下放一个条目，返回它的路径或键。
    fn child(&self, parent: &str, name: &str) -> String {
        match self {
            Destination::Local(_) => Path::new(parent)
                .join(name)
                .to_string_lossy()
                .into_owned(),
            Destination::Remote { .. } => crate::remote::join(parent, name),
        }
    }

    /// 给前端比较用的位置标识：本机是目录路径，网盘是 URL + 路径。
    fn target_key(&self) -> String {
        match self {
            Destination::Local(dir) => dir.to_string_lossy().into_owned(),
            Destination::Remote { url, dir, .. } => format!("{url}{dir}"),
        }
    }
}

/// 解密导出的来源：本机文件，或网盘上的密文（通过插件读）。
/// 网盘来源带 url：任务参数持久化后，重启时可按 url 找回对应连接。
#[derive(Clone)]
pub enum Source {
    Local,
    Remote { plugin: Arc<Plugin>, url: String },
}

/// 后台任务进度：总字节、已做字节、取消位与当前条目标签。
pub struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    cancel: AtomicBool,
    label: Mutex<String>,
}

impl Progress {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
            label: Mutex::new(String::new()),
        })
    }

    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    pub fn add(&self, n: u64) {
        self.done.fetch_add(n, Ordering::Relaxed);
    }

    pub fn set_total(&self, n: u64) {
        self.total.store(n, Ordering::Relaxed);
    }

    pub fn set_label(&self, text: impl Into<String>) {
        *self.label.lock().unwrap() = text.into();
    }

    pub fn label(&self) -> String {
        self.label.lock().unwrap().clone()
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn reset(&self) {
        self.done.store(0, Ordering::Relaxed);
        self.cancel.store(false, Ordering::Relaxed);
    }

    pub(crate) fn cancel_flag(&self) -> &AtomicBool {
        &self.cancel
    }

    pub(crate) fn done_counter(&self) -> &AtomicU64 {
        &self.done
    }
}

/// 包一层写入器：数写出的字节，取消时停下。
/// 取消的错误种类不能是 `Interrupted`：标准库的 `write_all` 遇到它会重试，线程会空转不停。
struct ProgressWriter<W> {
    inner: W,
    progress: Arc<Progress>,
}

impl<W: Write> ProgressWriter<W> {
    fn new(inner: W, progress: Arc<Progress>) -> Self {
        Self { inner, progress }
    }

    fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> Write for ProgressWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.progress.cancelled() {
            return Err(std::io::Error::other(CANCELLED));
        }
        let n = self.inner.write(buf)?;
        self.progress.add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

enum JobKind {
    Encrypt {
        inputs: Vec<PathBuf>,
        dest: Destination,
        root: RootKey,
        opts: EncryptOptions,
        part_size: u64,
    },
    Decrypt {
        files: Vec<DecryptItem>,
        source: Source,
        out_dir: PathBuf,
        root: RootKey,
    },
    /// 网盘/本机条目搬运（复制或剪切）：密文经中转路径下载再上传，不重加密。
    Copy {
        spec: Arc<crate::copy::RelaySpec>,
    },
}

/// 任务的参数：本会话创建的或远端已连上的直接可用；从磁盘恢复的远端任务先记为 Stored，
/// 等对应网盘空间连接可用时再解析成可运行任务（远端断点续传依赖会话恢复 C1）。
enum JobSpec {
    Ready(Arc<JobKind>),
    Stored(StoredSpec),
}

/// 可序列化的任务参数（写入 data\queue.json，程序重启后据此重建并自动续跑任务）。
#[derive(Clone, Debug, Serialize, Deserialize)]
enum StoredSpec {
    Encrypt {
        inputs: Vec<String>,
        dest: StoredDest,
        chunk_size: u32,
        part_size: u64,
    },
    Decrypt {
        files: Vec<StoredItem>,
        source: StoredSource,
        out_dir: String,
    },
    /// 跨空间/本机↔网盘的中转搬运（复制或剪切）：重启后按 url 找回网盘连接再续跑。
    Copy {
        source: StoredSource,
        dest: StoredDest,
        items: Vec<StoredItem>,
        mode: crate::copy::CopyMode,
        relay_dir: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum StoredDest {
    Local { dir: String },
    Remote { url: String, dir: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum StoredSource {
    Local,
    Remote { url: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredItem {
    key: String,
    name: String,
    size: u64,
    is_dir: bool,
}

impl StoredSpec {
    /// 任务依赖的网盘空间 url 列表（本机任务为空；跨网盘搬运可能同时依赖来源与目标两个空间）。
    fn remote_urls(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        match self {
            StoredSpec::Encrypt {
                dest: StoredDest::Remote { url, .. },
                ..
            } => out.push(url.as_str()),
            StoredSpec::Decrypt {
                source: StoredSource::Remote { url },
                ..
            } => out.push(url.as_str()),
            StoredSpec::Copy { source, dest, .. } => {
                if let StoredSource::Remote { url } = source {
                    out.push(url.as_str());
                }
                if let StoredDest::Remote { url, .. } = dest {
                    if !out.contains(&url.as_str()) {
                        out.push(url.as_str());
                    }
                }
            }
            _ => {}
        }
        out
    }
}

/// 加密任务的增量检查点：已建目录映射（相对目录 → 物理目录 key）、已累计但尚未合并进目录索引的
/// 条目、正在写尚未完成的分片 key（重启续传时先清掉这些半截分片）。
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct EncryptCkpt {
    dirs: HashMap<String, String>,
    indices: HashMap<String, IndexFile>,
    pending_parts: Vec<String>,
}

/// 任务检查点（运行函数与队列共享）：已完成条目 + 加密检查点 + 落盘脏标记。
/// 节拍线程发现 dirty 时把队列（含已完成条目/检查点）写盘，程序中断后据此续传。
pub struct Checkpoint {
    finished: Arc<Mutex<HashSet<String>>>,
    encrypt: Arc<Mutex<EncryptCkpt>>,
    dirty: AtomicBool,
}

impl Checkpoint {
    pub fn new() -> Arc<Self> {
        Self::from_parts(HashSet::new(), EncryptCkpt::default())
    }

    fn from_parts(finished: HashSet<String>, encrypt: EncryptCkpt) -> Arc<Self> {
        Arc::new(Self {
            finished: Arc::new(Mutex::new(finished)),
            encrypt: Arc::new(Mutex::new(encrypt)),
            dirty: AtomicBool::new(false),
        })
    }

    pub(crate) fn has_finished(&self, key: &str) -> bool {
        self.finished.lock().unwrap().contains(key)
    }

    pub(crate) fn finish(&self, key: &str) {
        self.finished.lock().unwrap().insert(key.to_string());
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::Relaxed)
    }

    /// 清空全部进度（任务成功结束、或加密任务失败清理后调用）。
    fn clear(&self) {
        self.finished.lock().unwrap().clear();
        *self.encrypt.lock().unwrap() = EncryptCkpt::default();
    }
}

/// 一个待导出的条目：文件直接导出；文件夹递归展开，导出时保留原目录层级。
#[derive(Clone, Debug)]
pub struct DecryptItem {
    /// 密文路径（本机）或物理键（网盘）：文件是首分片，目录是物理目录。
    pub key: String,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobState {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl JobState {
    fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Done => "done",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
        }
    }
}

struct Job {
    id: u64,
    title: String,
    kind: String,
    /// 加密落点目录 / 导出目录 / 粘贴目标目录：前端据此判断完成后要不要刷新当前列表。
    target: String,
    /// 已解析/待解析的任务参数；None 表示从磁盘恢复的历史条目（旧版记录），不能重试。
    spec: Option<JobSpec>,
    state: JobState,
    progress: Arc<Progress>,
    speed: f64,
    sample: Option<(Instant, u64)>,
    message: Option<String>,
    /// 最近一次状态变化时间（Unix 秒）：界面显示「12/28 15:31:10」。
    at: i64,
    /// 已完成条目 / 加密检查点：重试时跳过已完成条目，程序重启后据续传。
    ckpt: Arc<Checkpoint>,
}

impl Job {
    /// 每 250ms 取一次样，速度做平滑，免得数字乱跳。
    fn sample_speed(&mut self) {
        let now = Instant::now();
        let done = self.progress.done();
        match self.sample {
            Some((at, before)) => {
                let seconds = now.duration_since(at).as_secs_f64();
                if seconds >= 0.4 {
                    let current = done.saturating_sub(before) as f64 / seconds;
                    self.speed = if self.speed <= 0.0 {
                        current
                    } else {
                        self.speed * 0.6 + current * 0.4
                    };
                    self.sample = Some((now, done));
                }
            }
            None => self.sample = Some((now, done)),
        }
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct JobView {
    pub id: u64,
    pub title: String,
    pub kind: String,
    pub target: String,
    pub state: String,
    pub done: u64,
    pub total: u64,
    pub speed: f64,
    pub eta_secs: Option<f64>,
    pub label: String,
    pub message: Option<String>,
    /// 最近一次状态变化时间（Unix 秒）
    pub at: i64,
    /// 是否允许重试（从磁盘恢复的历史条目没有任务参数，不能重试）
    pub retryable: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TransferSnapshot {
    pub jobs: Vec<JobView>,
    pub max_parallel: usize,
}

impl JobView {
    fn from(job: &Job) -> Self {
        let total = job.progress.total();
        let done = job.progress.done();
        let eta_secs = (job.state == JobState::Running && job.speed > 0.0 && total > done)
            .then(|| (total - done) as f64 / job.speed);
        Self {
            id: job.id,
            title: job.title.clone(),
            kind: job.kind.to_string(),
            target: job.target.clone(),
            state: job.state.as_str().to_string(),
            done,
            total,
            speed: job.speed,
            eta_secs,
            label: job.progress.label(),
            message: job.message.clone(),
            at: job.at,
            retryable: job.spec.is_some(),
        }
    }
}

struct QueueInner {
    jobs: Vec<Job>,
    next_id: u64,
    max_parallel: usize,
    dirty: bool,
}

fn snapshot_of(inner: &QueueInner) -> TransferSnapshot {
    TransferSnapshot {
        jobs: inner.jobs.iter().map(JobView::from).collect(),
        max_parallel: inner.max_parallel,
    }
}

/// 队列最多保留的条目数（含历史）。
const MAX_STORED_JOBS: usize = 200;

fn queue_store_path() -> Option<PathBuf> {
    Some(settings::data_dir()?.join("queue.json"))
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase", default)]
struct StoredJob {
    id: u64,
    title: String,
    kind: String,
    target: String,
    state: String,
    done: u64,
    total: u64,
    message: Option<String>,
    at: i64,
    /// 可序列化的任务参数（加密 / 导出 / 复制搬运）。
    spec: Option<StoredSpec>,
    /// 已完成条目（导出=已导出文件的 key；加密=已完成的条目 rel）：续传/重试时跳过。
    finished: Vec<String>,
    /// 加密任务的增量检查点。
    checkpoint: Option<EncryptCkpt>,
}

/// 把运行中的任务参数转成可持久化的形式（加密 / 导出 / 复制搬运）。
fn stored_spec_of(spec: Option<&JobSpec>) -> Option<StoredSpec> {
    match spec? {
        JobSpec::Stored(stored) => Some(stored.clone()),
        JobSpec::Ready(kind) => match &**kind {
            JobKind::Encrypt {
                inputs,
                dest,
                opts,
                part_size,
                ..
            } => Some(StoredSpec::Encrypt {
                inputs: inputs
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
                dest: match dest {
                    Destination::Local(dir) => StoredDest::Local {
                        dir: dir.to_string_lossy().into_owned(),
                    },
                    Destination::Remote { url, dir, .. } => StoredDest::Remote {
                        url: url.clone(),
                        dir: dir.clone(),
                    },
                },
                chunk_size: opts.chunk_size,
                part_size: *part_size,
            }),
            JobKind::Decrypt {
                files,
                source,
                out_dir,
                ..
            } => Some(StoredSpec::Decrypt {
                files: files
                    .iter()
                    .map(|f| StoredItem {
                        key: f.key.clone(),
                        name: f.name.clone(),
                        size: f.size,
                        is_dir: f.is_dir,
                    })
                    .collect(),
                source: match source {
                    Source::Local => StoredSource::Local,
                    Source::Remote { url, .. } => StoredSource::Remote { url: url.clone() },
                },
                out_dir: out_dir.to_string_lossy().into_owned(),
            }),
            JobKind::Copy { spec } => Some(StoredSpec::Copy {
                source: match &spec.source {
                    crate::copy::RelaySource::Local => StoredSource::Local,
                    crate::copy::RelaySource::Remote { url, .. } => {
                        StoredSource::Remote { url: url.clone() }
                    }
                },
                dest: match &spec.dest {
                    crate::copy::RelayDest::Local { dir } => StoredDest::Local {
                        dir: dir.to_string_lossy().into_owned(),
                    },
                    crate::copy::RelayDest::Remote { url, dir_key, .. } => StoredDest::Remote {
                        url: url.clone(),
                        dir: dir_key.clone(),
                    },
                },
                items: spec
                    .items
                    .iter()
                    .map(|item| StoredItem {
                        key: item.key.clone(),
                        name: item.name.clone(),
                        size: item.size,
                        is_dir: item.is_dir,
                    })
                    .collect(),
                mode: spec.mode,
                relay_dir: spec.relay_dir.to_string_lossy().into_owned(),
            }),
        },
    }
}

/// 已连接的网盘空间：url → (插件句柄, 索引缓存)。远端恢复任务解析参数时使用。
fn remote_handle(app: &AppHandle, url: &str) -> Result<(Arc<Plugin>, Arc<Mutex<RemoteCache>>), String> {
    let state = app.state::<AppState>();
    let guard = state.remotes.lock().unwrap();
    let conn = guard
        .get(url)
        .ok_or_else(|| format!("网盘空间未连接：{url}"))?;
    Ok((conn.plugin.clone(), conn.indices.clone()))
}

/// 把持久化的任务参数解析成可运行的 JobKind：远端落点/来源需要对应网盘空间已连接。
fn resolve_stored_spec(app: &AppHandle, stored: &StoredSpec) -> Result<JobKind, String> {
    let root = app.state::<AppState>().root.duplicate();
    match stored {
        StoredSpec::Encrypt {
            inputs,
            dest,
            chunk_size,
            part_size,
        } => {
            let dest = match dest {
                StoredDest::Local { dir } => Destination::Local(PathBuf::from(dir)),
                StoredDest::Remote { url, dir } => {
                    let (plugin, indices) = remote_handle(app, url)?;
                    Destination::Remote {
                        plugin,
                        url: url.clone(),
                        dir: dir.clone(),
                        indices,
                    }
                }
            };
            Ok(JobKind::Encrypt {
                inputs: inputs.iter().map(PathBuf::from).collect(),
                dest,
                root,
                opts: EncryptOptions {
                    chunk_size: *chunk_size,
                },
                part_size: *part_size,
            })
        }
        StoredSpec::Decrypt {
            files,
            source,
            out_dir,
        } => {
            let source = match source {
                StoredSource::Local => Source::Local,
                StoredSource::Remote { url } => {
                    let (plugin, _) = remote_handle(app, url)?;
                    Source::Remote {
                        plugin,
                        url: url.clone(),
                    }
                }
            };
            Ok(JobKind::Decrypt {
                files: files
                    .iter()
                    .map(|f| DecryptItem {
                        key: f.key.clone(),
                        name: f.name.clone(),
                        size: f.size,
                        is_dir: f.is_dir,
                    })
                    .collect(),
                source,
                out_dir: PathBuf::from(out_dir),
                root,
            })
        }
        StoredSpec::Copy {
            source,
            dest,
            items,
            mode,
            relay_dir,
        } => {
            let source = match source {
                StoredSource::Local => crate::copy::RelaySource::Local,
                StoredSource::Remote { url } => {
                    let (plugin, indices) = remote_handle(app, url)?;
                    crate::copy::RelaySource::Remote {
                        url: url.clone(),
                        plugin,
                        indices,
                    }
                }
            };
            let dest = match dest {
                StoredDest::Local { dir } => crate::copy::RelayDest::Local {
                    dir: PathBuf::from(dir),
                },
                StoredDest::Remote { url, dir } => {
                    let (plugin, indices) = remote_handle(app, url)?;
                    crate::copy::RelayDest::Remote {
                        url: url.clone(),
                        plugin,
                        dir_key: dir.clone(),
                        indices,
                    }
                }
            };
            Ok(JobKind::Copy {
                spec: Arc::new(crate::copy::RelaySpec {
                    source,
                    dest,
                    items: items
                        .iter()
                        .map(|item| crate::copy::RelayItem {
                            key: item.key.clone(),
                            name: item.name.clone(),
                            size: item.size,
                            is_dir: item.is_dir,
                        })
                        .collect(),
                    mode: *mode,
                    relay_dir: PathBuf::from(relay_dir),
                    root,
                }),
            })
        }
    }
}

fn load_stored_jobs() -> Vec<StoredJob> {
    let Some(path) = queue_store_path() else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut list: Vec<StoredJob> = serde_json::from_str(&text).unwrap_or_default();
    if list.len() > MAX_STORED_JOBS {
        let start = list.len() - MAX_STORED_JOBS;
        list = list.split_off(start);
    }
    list
}

/// 把队列当前条目写到 data\queue.json（先写临时文件再改名，避免半个文件）。
fn persist_jobs(jobs: &[Job]) {
    let Some(path) = queue_store_path() else {
        return;
    };
    // 超限时优先丢最老的已结束条目，保留活动任务。
    let mut list: Vec<&Job> = jobs.iter().collect();
    while list.len() > MAX_STORED_JOBS {
        if let Some(pos) = list
            .iter()
            .position(|j| !matches!(j.state, JobState::Queued | JobState::Running))
        {
            list.remove(pos);
        } else {
            list.remove(0);
        }
    }
    // 每条记录里的字符串也截断，保证单条体积可控、文件不会无限变大。
    fn clip(text: &str, max: usize) -> String {
        if text.chars().count() <= max {
            text.to_string()
        } else {
            text.chars().take(max).collect()
        }
    }
    while list.len() > MAX_STORED_JOBS {
        if let Some(pos) = list
            .iter()
            .position(|j| !matches!(j.state, JobState::Queued | JobState::Running))
        {
            list.remove(pos);
        } else if let Some(pos) = list.iter().position(|j| j.state == JobState::Queued) {
            list.remove(pos);
        } else {
            break;
        }
    }
    let stored: Vec<StoredJob> = list
        .into_iter()
        .map(|job| {
            // 加密 / 导出 / 复制搬运都持久化参数与进度检查点（复制按顶层条目记 finished）。
            let durable = matches!(job.kind.as_str(), "encrypt" | "decrypt" | "copy");
            let (spec, finished, checkpoint) = if durable {
                let mut fin: Vec<String> = job
                    .ckpt
                    .finished
                    .lock()
                    .unwrap()
                    .iter()
                    .cloned()
                    .collect();
                fin.sort();
                let checkpoint = if job.kind == "encrypt" {
                    Some(job.ckpt.encrypt.lock().unwrap().clone())
                } else {
                    None
                };
                (stored_spec_of(job.spec.as_ref()), fin, checkpoint)
            } else {
                (None, Vec::new(), None)
            };
            StoredJob {
                id: job.id,
                title: clip(&job.title, 200),
                kind: clip(&job.kind, 32),
                target: clip(&job.target, 512),
                state: job.state.as_str().to_string(),
                done: job.progress.done(),
                total: job.progress.total(),
                message: job.message.as_deref().map(|m| clip(m, 1000)),
                at: job.at,
                spec,
                finished,
                checkpoint,
            }
        })
        .collect();
    let Ok(text) = serde_json::to_string(&stored) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// 内存里也裁剪到最多 200 条：先丢最老的已结束条目；仍超限（极端情况全是活动任务）再丢最老的排队任务，运行中的任务不丢。
fn trim_jobs(jobs: &mut Vec<Job>) {
    while jobs.len() > MAX_STORED_JOBS {
        if let Some(pos) = jobs
            .iter()
            .position(|j| !matches!(j.state, JobState::Queued | JobState::Running))
        {
            jobs.remove(pos);
        } else {
            break;
        }
    }
    while jobs.len() > MAX_STORED_JOBS {
        if let Some(pos) = jobs.iter().position(|j| j.state == JobState::Queued) {
            jobs.remove(pos);
        } else {
            break;
        }
    }
}

fn emit_snapshot(inner: &QueueInner, app: &AppHandle) {
    let _ = app.emit("transfer://changed", snapshot_of(inner));
}

/// 启动能启动的排队任务；把当前快照推给前端。
fn pump_jobs(inner: &Arc<Mutex<QueueInner>>, app: &AppHandle) {
    let mut starts = Vec::new();
    {
        let mut g = inner.lock().unwrap();
        // 维护操作（清理孤儿）期间不启动新任务：在途上传的分片尚未写入索引，会被误判为孤儿。
        if app
            .state::<AppState>()
            .maintenance
            .load(Ordering::SeqCst)
        {
            return;
        }
        // 恢复的远端任务：对应网盘空间已连上时把持久化参数解析成可运行任务；没连上的继续排队等连接。
        for job in g.jobs.iter_mut() {
            if job.state != JobState::Queued {
                continue;
            }
            if let Some(JobSpec::Stored(stored)) = &job.spec {
                if let Ok(kind) = resolve_stored_spec(app, stored) {
                    job.spec = Some(JobSpec::Ready(Arc::new(kind)));
                }
            }
        }
        let mut running = g
            .jobs
            .iter()
            .filter(|job| job.state == JobState::Running)
            .count();
        let max = g.max_parallel;
        for job in g.jobs.iter_mut() {
            if running >= max {
                break;
            }
            if job.state == JobState::Queued {
                let Some(JobSpec::Ready(spec)) = &job.spec else { continue };
                let spec = spec.clone();
                job.state = JobState::Running;
                job.speed = 0.0;
                job.sample = None;
                job.message = None;
                job.at = crate::ops::now_secs();
                running += 1;
                starts.push((job.id, spec, job.progress.clone(), job.ckpt.clone()));
            }
        }
        g.dirty = false;
        emit_snapshot(&g, app);
    }
    for (id, spec, progress, ckpt) in starts {
        let inner_bg = inner.clone();
        let app_bg = app.clone();
        std::thread::spawn(move || {
            progress.set_label("正在扫描…");
            let outcome = match &*spec {
                JobKind::Encrypt {
                    inputs,
                    dest,
                    root,
                    opts,
                    part_size,
                } => run_encrypt(
                    inputs,
                    dest,
                    root,
                    opts,
                    *part_size,
                    &progress,
                    &ckpt,
                ),
                JobKind::Decrypt {
                    files,
                    source,
                    out_dir,
                    root,
                } => run_decrypt(files, source, out_dir, root, &progress, &ckpt),
                JobKind::Copy { spec } => crate::copy::run_relay_copy(spec, &progress, &ckpt),
            };
            {
                let mut g = inner_bg.lock().unwrap();
                if let Some(job) = g.jobs.iter_mut().find(|job| job.id == id) {
                    match outcome {
                        Ok(summary) => {
                            job.state = JobState::Done;
                            job.message = Some(summary);
                            // 任务已结束：进度检查点不再需要，清掉免得 queue.json 越写越大。
                            job.ckpt.clear();
                        }
                        Err(_) if progress.cancelled() => {
                            job.state = JobState::Cancelled;
                        }
                        Err(e) => {
                            job.state = JobState::Failed;
                            job.message = Some(e);
                        }
                    }
                    job.speed = 0.0;
                    job.at = crate::ops::now_secs();
                    g.dirty = true;
                }
                persist_jobs(&g.jobs);
            }
            // 任务结束：把本次任务的目录大小变更按空间各写一次 .fsctotals（不逐文件写）。
            crate::totals::flush_all_dirty();
            pump_jobs(&inner_bg, &app_bg);
        });
    }
}

/// 传输队列。内部用 Arc<Mutex<..>> 共享，后台线程更新进度与状态。
pub struct Queue {
    inner: Arc<Mutex<QueueInner>>,
    app: AppHandle,
}

impl Queue {
    pub fn new(app: AppHandle, max_parallel: usize) -> Self {
        let mut restored: Vec<Job> = Vec::new();
        let mut next_id = 1u64;
        for stored in load_stored_jobs() {
            let id = stored.id.max(0);
            // 有可序列化参数（加密/导出/复制）的任务才能跨重启恢复；旧记录仍按中断失败处理。
            let spec = stored.spec.clone().map(JobSpec::Stored);
            let interrupted = matches!(stored.state.as_str(), "running" | "queued");
            let state = match stored.state.as_str() {
                "done" => JobState::Done,
                "cancelled" => JobState::Cancelled,
                "failed" => JobState::Failed,
                // 上次退出时还在排队/运行：有参数则重新入队自动续传，没有参数标记为中断失败。
                "running" | "queued" => {
                    if spec.is_some() {
                        JobState::Queued
                    } else {
                        JobState::Failed
                    }
                }
                other => {
                    if other.is_empty() {
                        continue;
                    }
                    JobState::Failed
                }
            };
            let resume = interrupted && state == JobState::Queued;
            let message = if resume {
                None
            } else if interrupted {
                Some("程序重启，任务已中断".to_string())
            } else {
                stored.message
            };
            let progress = Progress::new();
            progress.set_total(stored.total);
            // 续传任务进度从头计（运行时会按未完成条目重算总量）；历史条目保留上次进度显示。
            if !resume && stored.done > 0 {
                progress.add(stored.done);
            }
            let ckpt = Checkpoint::from_parts(
                stored.finished.into_iter().collect(),
                stored.checkpoint.unwrap_or_default(),
            );
            next_id = next_id.max(id.saturating_add(1));
            restored.push(Job {
                id,
                title: stored.title,
                kind: stored.kind,
                target: stored.target,
                spec,
                state,
                progress,
                speed: 0.0,
                sample: None,
                message,
                at: stored.at,
                ckpt,
            });
        }
        trim_jobs(&mut restored);
        if restored.is_empty() {
            next_id = 1;
        }
        let inner = Arc::new(Mutex::new(QueueInner {
            jobs: restored,
            next_id,
            max_parallel: max_parallel.clamp(1, 16),
            dirty: false,
        }));
        // 进度节拍线程：更新速度、有任务运行时推送快照，并把运行中任务的新检查点落盘。
        let tick_inner = inner.clone();
        let tick_app = app.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            let snapshot = {
                let mut g = tick_inner.lock().unwrap();
                let mut running = 0usize;
                let mut checkpoint_dirty = false;
                for job in g.jobs.iter_mut() {
                    if job.state == JobState::Running {
                        running += 1;
                        job.sample_speed();
                        // 已完成条目 / 待清理分片有更新：把队列检查点写盘（崩溃后最多重做这 250ms 内完成的条目）。
                        if job.ckpt.take_dirty() {
                            checkpoint_dirty = true;
                        }
                    } else {
                        job.speed = 0.0;
                        job.sample = None;
                    }
                }
                if checkpoint_dirty {
                    persist_jobs(&g.jobs);
                }
                if running > 0 || g.dirty {
                    g.dirty = false;
                    Some(snapshot_of(&g))
                } else {
                    None
                }
            };
            if let Some(snapshot) = snapshot {
                let _ = tick_app.emit("transfer://changed", snapshot);
            }
        });
        Self { inner, app }
    }

    /// 重新尝试启动排队任务（会话恢复 / 新网盘空间连接后调用，让等待该空间的恢复任务续跑）。
    pub fn kick(&self) {
        pump_jobs(&self.inner, &self.app);
    }

    /// 维护模式下确认当前没有正在运行的传输任务（调用方需先置位 `AppState.maintenance`，
    /// 这样检查期间新任务也不会被启动）。
    pub fn assert_idle(&self) -> Result<(), String> {
        let g = self.inner.lock().unwrap();
        if g.jobs.iter().any(|job| job.state == JobState::Running) {
            return Err("有传输任务正在进行，请等待完成或取消后再清理孤儿文件".to_string());
        }
        Ok(())
    }

    /// 会话恢复结束后调用：仍解析不到远端连接（对应网盘空间没连上）的恢复任务标记为失败，
    /// 保留持久化参数，用户重新连接该空间后点「重试」即可续跑。
    pub fn fail_unresolved(&self) {
        {
            let mut g = self.inner.lock().unwrap();
            let connected: HashSet<String> = {
                let state = self.app.state::<AppState>();
                let list: HashSet<String> = state.remotes.lock().unwrap().keys().cloned().collect();
                list
            };
            let mut changed = false;
            for job in g.jobs.iter_mut() {
                if job.state != JobState::Queued {
                    continue;
                }
                let Some(JobSpec::Stored(stored)) = &job.spec else {
                    continue;
                };
                let still_missing = stored
                    .remote_urls()
                    .iter()
                    .any(|url| !connected.contains(*url));
                if still_missing {
                    job.state = JobState::Failed;
                    job.message = Some("网盘空间未连接，任务未能续传；重新连接后可点重试".to_string());
                    job.at = crate::ops::now_secs();
                    changed = true;
                }
            }
            if changed {
                g.dirty = true;
                persist_jobs(&g.jobs);
                emit_snapshot(&g, &self.app);
            }
        }
    }

    pub fn push_encrypt(
        &self,
        inputs: Vec<PathBuf>,
        dest: Destination,
        root: RootKey,
        opts: EncryptOptions,
        part_size: u64,
    ) -> Result<u64, String> {
        if inputs.is_empty() {
            return Err("没有要加密的文件".to_string());
        }
        let title = if inputs.len() == 1 {
            inputs[0]
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| inputs[0].display().to_string())
        } else {
            format!("{} 项", inputs.len())
        };
        let target = dest.target_key();
        let spec = Arc::new(JobKind::Encrypt {
            inputs,
            dest,
            root,
            opts,
            part_size,
        });
        self.push_job("encrypt", title, target, spec)
    }

    pub fn push_decrypt(
        &self,
        files: Vec<DecryptItem>,
        source: Source,
        out_dir: PathBuf,
        root: RootKey,
    ) -> Result<u64, String> {
        if files.is_empty() {
            return Err("没有要导出的文件或文件夹".to_string());
        }
        let title = if files.len() == 1 {
            files[0].name.clone()
        } else {
            format!("导出 {} 项", files.len())
        };
        let target = out_dir.to_string_lossy().into_owned();
        let spec = Arc::new(JobKind::Decrypt {
            files,
            source,
            out_dir,
            root,
        });
        self.push_job("decrypt", title, target, spec)
    }

    pub fn push_copy(
        &self,
        spec: crate::copy::RelaySpec,
        title: String,
        target: String,
    ) -> Result<u64, String> {
        let spec = Arc::new(JobKind::Copy { spec: Arc::new(spec) });
        self.push_job("copy", title, target, spec)
    }

    fn push_job(
        &self,
        kind: &'static str,
        title: String,
        target: String,
        spec: Arc<JobKind>,
    ) -> Result<u64, String> {
        let mut g = self.inner.lock().unwrap();
        let id = g.next_id;
        g.next_id += 1;
        g.jobs.push(Job {
            id,
            title,
            kind: kind.to_string(),
            target,
            spec: Some(JobSpec::Ready(spec)),
            state: JobState::Queued,
            progress: Progress::new(),
            speed: 0.0,
            sample: None,
            message: None,
            at: crate::ops::now_secs(),
            ckpt: Checkpoint::new(),
        });
        trim_jobs(&mut g.jobs);
        persist_jobs(&g.jobs);
        g.dirty = true;
        drop(g);
        pump_jobs(&self.inner, &self.app);
        Ok(id)
    }

    pub fn snapshot(&self) -> TransferSnapshot {
        snapshot_of(&self.inner.lock().unwrap())
    }

    pub fn cancel(&self, id: u64) {
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(job) = g.jobs.iter_mut().find(|job| job.id == id) {
                match job.state {
                    JobState::Queued => {
                        job.state = JobState::Cancelled;
                        job.at = crate::ops::now_secs();
                        g.dirty = true;
                    }
                    JobState::Running => job.progress.request_cancel(),
                    _ => {}
                }
            }
            persist_jobs(&g.jobs);
        }
        pump_jobs(&self.inner, &self.app);
    }

    /// 失败或取消的任务从头再来：已完成的条目会跳过。
    pub fn retry(&self, id: u64) {
        {
            let mut g = self.inner.lock().unwrap();
            let mut blocked: Option<String> = None;
            if let Some(job) = g.jobs.iter_mut().find(|job| job.id == id) {
                if job.spec.is_some()
                    && matches!(job.state, JobState::Failed | JobState::Cancelled)
                {
                    // 恢复任务：先确认依赖的网盘空间已连上，否则保持失败并提示（不进入无限排队）。
                    let mut ready = true;
                    if let Some(JobSpec::Stored(stored)) = &job.spec {
                        match resolve_stored_spec(&self.app, stored) {
                            Ok(kind) => job.spec = Some(JobSpec::Ready(Arc::new(kind))),
                            Err(e) => {
                                ready = false;
                                blocked = Some(e);
                            }
                        }
                    }
                    if ready {
                        job.progress.reset();
                        job.state = JobState::Queued;
                        job.message = None;
                        job.speed = 0.0;
                        job.sample = None;
                        job.at = crate::ops::now_secs();
                        g.dirty = true;
                    }
                }
            }
            if let Some(err) = blocked {
                if let Some(job) = g.jobs.iter_mut().find(|job| job.id == id) {
                    job.message = Some(format!("网盘空间未连接，无法续传：{err}"));
                    job.at = crate::ops::now_secs();
                    g.dirty = true;
                }
            }
            persist_jobs(&g.jobs);
        }
        pump_jobs(&self.inner, &self.app);
    }

    /// 从列表里拿掉一个已经结束的任务。
    pub fn remove(&self, id: u64) {
        {
            let mut g = self.inner.lock().unwrap();
            g.jobs.retain(|job| {
                job.id != id
                    || matches!(job.state, JobState::Queued | JobState::Running)
            });
            persist_jobs(&g.jobs);
            g.dirty = true;
        }
        let g = self.inner.lock().unwrap();
        emit_snapshot(&g, &self.app);
    }

    pub fn clear_finished(&self) {
        {
            let mut g = self.inner.lock().unwrap();
            g.jobs.retain(|job| {
                matches!(job.state, JobState::Queued | JobState::Running)
            });
            persist_jobs(&g.jobs);
            g.dirty = true;
        }
        let g = self.inner.lock().unwrap();
        emit_snapshot(&g, &self.app);
    }

    /// 手动清空队列（保留仍在排队/运行的任务，已结束的条目全部移除并落盘）。
    pub fn clear_all(&self) {
        self.clear_finished();
    }

    pub fn set_parallel(&self, n: usize) {
        {
            let mut g = self.inner.lock().unwrap();
            g.max_parallel = n.clamp(1, 16);
            g.dirty = true;
        }
        pump_jobs(&self.inner, &self.app);
    }
}

/// 扫描出来的一个条目：文件或目录，rel 是相对落点的路径。
struct Item {
    path: PathBuf,
    rel: String,
    name: String,
    is_dir: bool,
    size: u64,
    mtime: i64,
}

/// 把拖入或选中的路径展开成条目表；父目录总在子条目前面。
fn scan(inputs: &[PathBuf], skip: Option<&Path>) -> Result<(Vec<Item>, Vec<String>), String> {
    let mut out = Vec::new();
    let mut warnings = Vec::new();
    let mut used = HashSet::new();
    for input in inputs {
        let md = std::fs::metadata(input).map_err(|e| format!("{}：{e}", input.display()))?;
        let Some(name) = input.file_name().map(|name| name.to_string_lossy().into_owned()) else {
            return Err(format!("{}：取不到文件名", input.display()));
        };
        if md.is_file() {
            out.push(Item {
                path: input.clone(),
                rel: unique_name(&mut used, &name),
                name,
                is_dir: false,
                size: md.len(),
                mtime: mtime_of(&md),
            });
        } else if md.is_dir() {
            let top = unique_name(&mut used, &name);
            walk(input, &top, &mut out, &mut warnings, skip);
        }
    }
    Ok((out, warnings))
}

fn walk(
    dir: &Path,
    rel: &str,
    out: &mut Vec<Item>,
    warnings: &mut Vec<String>,
    skip: Option<&Path>,
) {
    let mut stack = vec![(dir.to_path_buf(), rel.to_string(), 0usize)];
    while let Some((path, rel, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            warnings.push(format!("{rel}：目录层数太深，已跳过"));
            continue;
        }
        let md = match std::fs::metadata(&path) {
            Ok(md) => md,
            Err(e) => {
                warnings.push(format!("{rel}：{e}"));
                continue;
            }
        };
        out.push(Item {
            path: path.clone(),
            rel: rel.clone(),
            name: rel.rsplit('/').next().unwrap_or(&rel).to_string(),
            is_dir: true,
            size: 0,
            mtime: mtime_of(&md),
        });
        let rd = match std::fs::read_dir(&path) {
            Ok(rd) => rd,
            Err(e) => {
                warnings.push(format!("{rel}：{e}"));
                continue;
            }
        };
        let mut children = Vec::new();
        for entry in rd {
            let Ok(entry) = entry else { continue };
            let Ok(kind) = entry.file_type() else { continue };
            let child = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if kind.is_dir() {
                // 落点自己就在输入里：跳过，不然会把刚加密的密文再加密一遍。
                if skip.is_some_and(|skip| std::fs::canonicalize(&child).is_ok_and(|c| c == skip)) {
                    continue;
                }
                children.push((child, format!("{rel}/{name}"), depth + 1));
            } else if kind.is_file() {
                let md = match entry.metadata() {
                    Ok(md) => md,
                    Err(e) => {
                        warnings.push(format!("{rel}/{name}：{e}"));
                        continue;
                    }
                };
                out.push(Item {
                    path: child,
                    rel: format!("{rel}/{name}"),
                    name,
                    is_dir: false,
                    size: md.len(),
                    mtime: mtime_of(&md),
                });
            }
            // 符号链接与设备文件：不跟进去，也不加密。
        }
        children.sort();
        stack.extend(children);
    }
}

/// 顶层同名时在扩展名前加“（n）”：两个不同位置的同名文件夹不能合成一个。
fn unique_name(used: &mut HashSet<String>, name: &str) -> String {
    if used.insert(name.to_string()) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(pos) if pos > 0 => (&name[..pos], &name[pos..]),
        _ => (name, ""),
    };
    for n in 2..10_000 {
        let candidate = format!("{stem}（{n}）{ext}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    name.to_string()
}

/// 把逻辑文件大小按物理分块大小切成若干分片的明文长度；0 表示不拆分。
fn split_part_sizes(size: u64, part_size: u64) -> Vec<u64> {
    if size == 0 {
        return vec![0];
    }
    if part_size == 0 || size <= part_size {
        return vec![size];
    }
    let mut out = Vec::new();
    let mut left = size;
    while left > 0 {
        let n = left.min(part_size);
        out.push(n);
        left -= n;
    }
    out
}

/// 本任务已创建的物理产物（失败/取消时按相反顺序清理，避免留下索引不引用的孤儿分片/目录）。
enum Made {
    Part(String),
    Dir(String),
}

fn cleanup_created(dest: &Destination, made: &[Made]) {
    for item in made.iter().rev() {
        match (dest, item) {
            (Destination::Local(_), Made::Part(path)) => {
                let _ = std::fs::remove_file(path);
            }
            (Destination::Local(_), Made::Dir(path)) => {
                // 随机名目录只可能装本任务创建的内容，整棵删掉。
                let _ = std::fs::remove_dir_all(path);
            }
            (Destination::Remote { plugin, .. }, Made::Part(path)) => {
                let _ = plugin.remove(path);
            }
            (Destination::Remote { plugin, .. }, Made::Dir(path)) => {
                let _ = plugin.remove(&crate::remote::join(path, index::INDEX_NAME));
                let _ = plugin.remove(&crate::remote::join(path, index::INDEX_TMP_NAME));
                let _ = plugin.remove(path);
            }
        }
    }
}

/// 从加密检查点重建「本任务已创建的物理产物」列表（续传时若再次失败/取消，按它统一清理）：
/// 先列子目录（按层级由浅到深）再列文件分片，cleanup_created 逆序删除 → 先删分片再删子目录。
fn rebuild_created(dest: &Destination, ckpt: &EncryptCkpt) -> Vec<Made> {
    let mut rels: Vec<&String> = ckpt.indices.keys().collect();
    rels.sort_by_key(|r| r.split('/').filter(|s| !s.is_empty()).count());
    let mut dirs_out = Vec::new();
    let mut parts_out = Vec::new();
    for rel in rels {
        let Some(dir_key) = ckpt.dirs.get(rel) else { continue };
        let Some(idx) = ckpt.indices.get(rel) else { continue };
        for e in &idx.entries {
            if e.is_dir() {
                dirs_out.push(Made::Dir(dest.child(dir_key, &e.phys)));
            } else {
                for part in &e.parts {
                    parts_out.push(Made::Part(dest.child(dir_key, part)));
                }
            }
        }
    }
    dirs_out.extend(parts_out);
    dirs_out
}

pub(crate) fn run_encrypt(
    inputs: &[PathBuf],
    dest: &Destination,
    root: &RootKey,
    opts: &EncryptOptions,
    part_size: u64,
    progress: &Arc<Progress>,
    ckpt: &Arc<Checkpoint>,
) -> Result<String, String> {
    progress.set_label("正在扫描…");
    // 有检查点（上次被程序退出/崩溃打断）→ 接着上次进度续传；否则从干净状态开始。
    let resume = {
        let mut guard = ckpt.encrypt.lock().unwrap();
        if guard.indices.is_empty() {
            None
        } else {
            // 取出待清理的半截分片（同时从检查点摘下，避免重复删除）
            Some(EncryptCkpt {
                dirs: guard.dirs.clone(),
                indices: guard.indices.clone(),
                pending_parts: std::mem::take(&mut guard.pending_parts),
            })
        }
    };
    let mut created: Vec<Made> = Vec::new();
    if let Some(snapshot) = &resume {
        // 上次写到一半、还没记入索引的分片直接删掉，稍后按条目录重新加密。
        for part in &snapshot.pending_parts {
            match dest {
                Destination::Local(_) => {
                    let _ = std::fs::remove_file(part);
                }
                Destination::Remote { plugin, .. } => {
                    let _ = plugin.remove(part);
                }
            }
        }
        created = rebuild_created(dest, snapshot);
    }
    let result = run_encrypt_inner(
        inputs,
        dest,
        root,
        opts,
        part_size,
        progress,
        ckpt,
        resume.as_ref(),
        &mut created,
    );
    if result.is_err() {
        // 失败或取消：清掉本任务建过的全部目录与分片（含续传前已完成的），不把孤儿留在目标目录里；
        // 同时清空检查点，重试/重启后从头干净开始。
        cleanup_created(dest, &created);
        ckpt.clear();
    }
    result
}

fn run_encrypt_inner(
    inputs: &[PathBuf],
    dest: &Destination,
    root: &RootKey,
    opts: &EncryptOptions,
    part_size: u64,
    progress: &Arc<Progress>,
    ckpt: &Arc<Checkpoint>,
    resume: Option<&EncryptCkpt>,
    created: &mut Vec<Made>,
) -> Result<String, String> {
    let skip = match dest {
        Destination::Local(dir) => {
            std::fs::create_dir_all(dir).map_err(|e| format!("无法创建目标目录：{e}"))?;
            std::fs::canonicalize(dir).ok()
        }
        Destination::Remote { .. } => None,
    };
    let (items, warnings) = scan(inputs, skip.as_deref())?;
    if items.is_empty() {
        return Err("没有可加密的文件".to_string());
    }
    // 总量只算尚未完成的条目（续传时已完成的跳过）。
    let total: u64 = items
        .iter()
        .filter(|item| !item.is_dir && !ckpt.has_finished(&item.rel))
        .map(|item| {
            split_part_sizes(item.size, part_size)
                .into_iter()
                .map(|n| sealed_len(n, opts.chunk_size))
                .sum::<u64>()
        })
        .sum();
    progress.set_total(total);

    // 物理目录 key 映射（相对路径 → 物理目录路径/网盘路径）与各目录的内存索引。
    // 续传：沿用检查点里已建的目录与已累计条目（尚未合并进网盘/本机目录索引）。
    let (mut keys, mut indices): (HashMap<String, String>, HashMap<String, IndexFile>) = match resume {
        Some(snapshot) => (snapshot.dirs.clone(), snapshot.indices.clone()),
        None => {
            let root_key = match dest {
                Destination::Local(dir) => dir.to_string_lossy().into_owned(),
                Destination::Remote { plugin, dir, indices: cache, .. } => {
                    crate::remote::resolve_dir_real(plugin, cache, root, dir)?
                }
            };
            let root_index = match dest {
                Destination::Local(dir) => index::load_local(dir, root)?,
                Destination::Remote { plugin, .. } => index::load_remote(plugin, &root_key, root)?,
            };
            let mut keys = HashMap::new();
            let mut indices = HashMap::new();
            keys.insert(String::new(), root_key.clone());
            indices.insert(String::new(), root_index);
            {
                let mut guard = ckpt.encrypt.lock().unwrap();
                guard.dirs.insert(String::new(), root_key);
                guard
                    .indices
                    .insert(String::new(), indices.get("").unwrap().clone());
            }
            (keys, indices)
        }
    };

    // 目标目录里已有同名条目就整单直接拒绝，避免同一个文件被反复加密成多份。
    // 续传时只检查尚未完成的顶层条目（已完成的条目是本次任务自己之前建的，还只在检查点里）。
    {
        let root_entries = &indices.get("").unwrap().entries;
        for item in items
            .iter()
            .filter(|it| !it.rel.contains('/') && !ckpt.has_finished(&it.rel))
        {
            if index::name_taken(root_entries, &item.name) {
                return Err(format!(
                    "目标目录已存在同名条目：{}，请先删除或改名后再上传",
                    item.name
                ));
            }
        }
    }

    let count = items.len();
    let mut files = items
        .iter()
        .filter(|it| !it.is_dir && ckpt.has_finished(&it.rel))
        .count();
    for (index_no, item) in items.iter().enumerate() {
        if progress.cancelled() {
            return Err(CANCELLED.to_string());
        }
        if ckpt.has_finished(&item.rel) {
            continue;
        }
        progress.set_label(format!("{}（{}/{}）", item.rel, index_no + 1, count));
        let (parent_rel, _) = match item.rel.rfind('/') {
            Some(pos) => (&item.rel[..pos], &item.rel[pos + 1..]),
            None => ("", item.rel.as_str()),
        };
        let parent_key = keys
            .get(parent_rel)
            .cloned()
            .ok_or_else(|| format!("{}：父目录还没有创建", item.rel))?;
        if item.is_dir {
            let phys = random_name();
            let new_key = dest.child(&parent_key, &phys);
            match dest {
                Destination::Local(_) => {
                    std::fs::create_dir(Path::new(&new_key))
                        .map_err(|e| format!("{}：{e}", item.rel))?;
                }
                Destination::Remote { plugin, .. } => {
                    plugin.mkdir(&new_key).map_err(|e| format!("{}：{e}", item.rel))?;
                }
            }
            created.push(Made::Dir(new_key.clone()));
            let child_save = match dest {
                Destination::Local(_) => {
                    index::save_local(Path::new(&new_key), root, &IndexFile::default())
                }
                // 远端空子索引懒创建：缺失索引按空处理，省掉新建目录时一整轮上传/MOVE/校验请求
                Destination::Remote { .. } => Ok(()),
            };
            if let Err(e) = child_save {
                return Err(format!("{}：{e}", item.rel));
            }
            keys.insert(item.rel.clone(), new_key.clone());
            indices.insert(item.rel.clone(), IndexFile::default());
            let dir_entry = IndexEntry {
                name: item.name.clone(),
                kind: EntryKind::Dir,
                phys,
                parts: Vec::new(),
                size: 0,
                mtime: item.mtime,
                mime: None,
                phys_base: None,
                dir_size: None,
            };
            if let Some(parent_idx) = indices.get_mut(parent_rel) {
                parent_idx.entries.push(dir_entry.clone());
            } else {
                return Err(format!("{}：找不到父目录索引", item.rel));
            }
            // 同步检查点：目录映射 + 新目录的空索引 + 父目录新增的目录条目。
            {
                let mut guard = ckpt.encrypt.lock().unwrap();
                guard.dirs.insert(item.rel.clone(), new_key);
                guard.indices.insert(item.rel.clone(), IndexFile::default());
                match guard.indices.get_mut(parent_rel) {
                    Some(parent_idx) => parent_idx.entries.push(dir_entry),
                    None => return Err(format!("{}：找不到父目录索引", item.rel)),
                }
            }
            ckpt.finish(&item.rel);
        } else {
            let mut src = std::fs::File::open(&item.path)
                .map_err(|e| format!("{}：{e}", item.rel))?;
            let sizes = split_part_sizes(item.size, part_size);
            let mut parts = Vec::with_capacity(sizes.len());
            let mut part_keys = Vec::with_capacity(sizes.len());
            for part_len in sizes {
                let part_name = random_name();
                let key = dest.child(&parent_key, &part_name);
                // 先登记为「正在写的分片」再写：崩溃后未完成的分片会在下次续传时被清掉。
                ckpt.encrypt.lock().unwrap().pending_parts.push(key.clone());
                ckpt.mark_dirty();
                created.push(Made::Part(key.clone()));
                write_part(dest, root, opts, &key, &mut src, part_len, progress)
                    .map_err(|e| format!("{}：{e}", item.rel))?;
                parts.push(part_name);
                part_keys.push(key);
            }
            let entry = IndexEntry {
                name: item.name.clone(),
                kind: EntryKind::File,
                phys: String::new(),
                parts,
                size: item.size,
                mtime: item.mtime,
                mime: guess_mime(&item.name),
                phys_base: None,
                dir_size: None,
            };
            if let Some(parent_idx) = indices.get_mut(parent_rel) {
                parent_idx.entries.push(entry.clone());
            } else {
                return Err(format!("{}：找不到父目录索引", item.rel));
            }
            // 文件写完：从待清理分片移除 + 条目计入检查点索引 + 标记已完成。
            {
                let mut guard = ckpt.encrypt.lock().unwrap();
                guard.pending_parts.retain(|k| !part_keys.contains(k));
                match guard.indices.get_mut(parent_rel) {
                    Some(parent_idx) => parent_idx.entries.push(entry),
                    None => return Err(format!("{}：找不到父目录索引", item.rel)),
                }
            }
            ckpt.finish(&item.rel);
            files += 1;
        }
    }

    // 索引落盘：先子目录后父目录，保证父索引引用的子目录里已经存在子索引。
    // 并行加密任务可能同时向同一父目录添加条目：在全局互斥锁内重新读取最新索引，
    // 把本任务新增的条目合并进去再保存，避免后写用旧快照覆盖先写导致条目丢失。
    let mut rels: Vec<String> = indices.keys().cloned().collect();
    rels.sort_by_key(|r| {
        std::cmp::Reverse(if r.is_empty() {
            0usize
        } else {
            r.split('/').count()
        })
    });
    // 锁内：重读最新索引 → 合并（同名并发冲突报错、同对象去重）→ 保存。
    // 读索引失败必须上抛，不能当成空索引再整份写回（那会把旧条目全部覆盖掉）。
    let merged = (|| -> Result<(), String> {
        let _mutation_guard = index::lock_mutations();
        for rel in rels {
            let Some(key) = keys.get(&rel) else { continue };
            let idx = indices.get(&rel).unwrap();
            match dest {
                Destination::Local(_) => {
                    let mut current = index::load_local(Path::new(key), root)?;
                    index::merge_entries(&mut current.entries, &idx.entries)?;
                    index::save_local(Path::new(key), root, &current)?;
                }
                Destination::Remote { plugin, indices: cache, .. } => {
                    let mut current = index::load_remote_forced(plugin, cache, key, root)?;
                    index::merge_entries(&mut current.entries, &idx.entries)?;
                    index::save_remote(plugin, key, root, &current)?;
                    cache
                        .lock()
                        .unwrap()
                        .indices
                        .insert(key.clone(), Arc::new(current));
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = merged {
        return Err(format!("写入目录索引失败：{e}"));
    }

    let mut summary = format!("{files} 个文件");
    if !warnings.is_empty() {
        summary.push_str(&format!("，{} 处没能读取", warnings.len()));
        for warning in &warnings {
            eprintln!("[传输] {warning}");
        }
    }
    Ok(summary)
}

/// 把一个明文分片加密写到指定物理 key（本机文件或网盘对象）。
fn write_part(
    dest: &Destination,
    root: &RootKey,
    opts: &EncryptOptions,
    key: &str,
    src: &mut std::fs::File,
    part_len: u64,
    progress: &Arc<Progress>,
) -> Result<(), String> {
    match dest {
        Destination::Local(_) => {
            let sink = std::fs::File::create(key).map_err(|e| e.to_string())?;
            let mut sink = ProgressWriter::new(sink, progress.clone());
            let mut limited = (&mut *src).take(part_len);
            encrypt_stream(&mut limited, part_len, root, opts, &mut sink)
                .map_err(|e| e.to_string())?;
            sink.flush().map_err(|e| e.to_string())
        }
        Destination::Remote { plugin, .. } => {
            let total = sealed_len(part_len, opts.chunk_size);
            let writer = plugin
                .open_write(key, total)
                .map_err(|e| e.to_string())?;
            let mut writer = ProgressWriter::new(writer, progress.clone());
            let mut limited = (&mut *src).take(part_len);
            encrypt_stream(&mut limited, part_len, root, opts, &mut writer)
                .map_err(|e| e.to_string())?;
            let base = progress.done().saturating_sub(total);
            writer
                .into_inner()
                .finish_with(progress.cancel_flag(), progress.done_counter(), base)
                .map_err(|e| e.to_string())
        }
    }
}

/// 展开后的导出计划里的单个文件。
struct ExportFile {
    /// 密文物理 key（文件首分片）。
    key: String,
    name: String,
    size: u64,
    /// 相对导出目录的上级文件夹（含用户选中的文件夹名）；顶层单文件为空。
    dirs: Vec<String>,
}

#[derive(Default)]
struct ExportPlan {
    files: Vec<ExportFile>,
    /// 需要创建的相对目录（含空目录）。
    dirs: Vec<Vec<String>>,
    /// 扫描阶段就失败的项目（如某个子目录索引损坏）。
    failed: Vec<String>,
}

fn join_rel(dirs: &[String], name: &str) -> String {
    let mut rel = dirs.join("/");
    if !rel.is_empty() {
        rel.push('/');
    }
    rel.push_str(name);
    rel
}

fn expand_local_dir(
    dir: &Path,
    dirs: &[String],
    depth: usize,
    root: &RootKey,
    plan: &mut ExportPlan,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("目录层级过深".to_string());
    }
    let idx = index::load_local(dir, root)?;
    for e in idx.entries {
        let clean = fsc_core::export_name(&e.name);
        if e.is_dir() {
            let mut child_dirs = dirs.to_vec();
            child_dirs.push(clean);
            plan.dirs.push(child_dirs.clone());
            let child = e.local_key(dir);
            if let Err(err) = expand_local_dir(&child, &child_dirs, depth + 1, root, plan) {
                plan.failed.push(format!("{}：{err}", join_rel(&child_dirs, "")));
            }
        } else {
            plan.files.push(ExportFile {
                key: e.local_key(dir).to_string_lossy().into_owned(),
                name: e.name.clone(),
                size: e.size,
                dirs: dirs.to_vec(),
            });
        }
    }
    Ok(())
}

fn expand_remote_dir(
    plugin: &Arc<Plugin>,
    cache: &Arc<Mutex<RemoteCache>>,
    dir_key: &str,
    dirs: &[String],
    depth: usize,
    root: &RootKey,
    plan: &mut ExportPlan,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("目录层级过深".to_string());
    }
    let logical = crate::remote::normalize_remote(dir_key)?;
    let real = crate::remote::resolve_dir_real(plugin, cache, root, &logical)?;
    let idx = index::load_remote_forced(plugin, cache, &real, root)?;
    for e in idx.entries {
        let clean = fsc_core::export_name(&e.name);
        if e.is_dir() {
            let mut child_dirs = dirs.to_vec();
            child_dirs.push(clean);
            plan.dirs.push(child_dirs.clone());
            let child_key = e.remote_key(&logical);
            if let Err(err) = expand_remote_dir(plugin, cache, &child_key, &child_dirs, depth + 1, root, plan) {
                plan.failed.push(format!("{}：{err}", join_rel(&child_dirs, "")));
            }
        } else {
            plan.files.push(ExportFile {
                key: e.remote_key(&logical),
                name: e.name.clone(),
                size: e.size,
                dirs: dirs.to_vec(),
            });
        }
    }
    Ok(())
}

/// 把选中的文件与文件夹展开成待导出的文件计划（文件夹递归读目录索引）。
fn build_export_plan(
    items: &[DecryptItem],
    source: &Source,
    root: &RootKey,
    progress: &Arc<Progress>,
) -> ExportPlan {
    let mut plan = ExportPlan::default();
    // 网盘递归读目录索引共用一个缓存，避免同一目录重复下载。
    let cache = Arc::new(Mutex::new(RemoteCache::default()));
    for item in items {
        if !item.is_dir {
            plan.files.push(ExportFile {
                key: item.key.clone(),
                name: item.name.clone(),
                size: item.size,
                dirs: Vec::new(),
            });
            continue;
        }
        progress.set_label(format!("正在扫描文件夹：{}…", item.name));
        let top = fsc_core::export_name(&item.name);
        let dirs = vec![top];
        plan.dirs.push(dirs.clone());
        let result = match source {
            Source::Local => expand_local_dir(Path::new(&item.key), &dirs, 1, root, &mut plan),
            Source::Remote { plugin, .. } => {
                expand_remote_dir(plugin, &cache, &item.key, &dirs, 1, root, &mut plan)
            }
        };
        if let Err(e) = result {
            plan.failed.push(format!("{}：{e}", item.name));
        }
    }
    plan
}

fn run_decrypt(
    items: &[DecryptItem],
    source: &Source,
    out_dir: &Path,
    root: &RootKey,
    progress: &Arc<Progress>,
    ckpt: &Arc<Checkpoint>,
) -> Result<String, String> {
    progress.set_label("正在扫描…");
    let plan = build_export_plan(items, source, root, progress);
    if plan.files.is_empty() && !plan.failed.is_empty() {
        return Err(format!("没有可导出的文件：{}", plan.failed.join("；")));
    }
    // 续传时跳过已完成（上次已导出）的条目，总量只算剩下的。
    let total: u64 = plan
        .files
        .iter()
        .filter(|f| !ckpt.has_finished(&f.key))
        .map(|f| f.size)
        .sum();
    progress.set_total(total);
    std::fs::create_dir_all(out_dir).map_err(|e| format!("创建导出目录失败：{e}"))?;
    // 先建目录结构（含空文件夹），写文件时父目录一定已存在。
    for rel_dirs in &plan.dirs {
        let mut path = out_dir.to_path_buf();
        for seg in rel_dirs {
            path.push(seg);
        }
        std::fs::create_dir_all(&path).map_err(|e| format!("创建导出目录失败：{e}"))?;
    }
    let count = plan.files.len();
    let already = plan
        .files
        .iter()
        .filter(|f| ckpt.has_finished(&f.key))
        .count();
    // 每个目标目录各自记录已用掉的落盘名：不同文件夹里的同名文件互不影响。
    let mut taken: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    // 顺序预分配落盘路径（避免并发改名冲突），再交给多个工作线程并行解密导出。
    let mut jobs: Vec<(usize, &ExportFile, PathBuf)> = Vec::new();
    for (index, item) in plan.files.iter().enumerate() {
        if ckpt.has_finished(&item.key) {
            continue;
        }
        let mut target_dir = out_dir.to_path_buf();
        for seg in &item.dirs {
            target_dir.push(seg);
        }
        if !item.dirs.is_empty() {
            std::fs::create_dir_all(&target_dir).map_err(|e| format!("创建导出目录失败：{e}"))?;
        }
        let taken_set = taken.entry(target_dir.clone()).or_default();
        let out_path = export_path(
            &target_dir,
            if item.name.is_empty() { &item.name } else { &item.name },
            taken_set,
        );
        jobs.push((index, item, out_path));
    }
    let remote_cache = Arc::new(Mutex::new(RemoteCache::default()));
    let failed = Mutex::new(plan.failed);
    let exported = std::sync::atomic::AtomicUsize::new(0);
    let next = std::sync::atomic::AtomicUsize::new(0);
    use std::sync::atomic::Ordering;
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(1, 4)
        .min(jobs.len().max(1));
    // 只有一个导出文件时没有文件级并行可用：多分片文件改为分片级并行拉取/解密。
    let part_parallel = jobs.len() <= 1;
    // 单个条目失败不中断整批：一个坏文件不该让剩下几十个文件都不导出。
    let work = || loop {
        if progress.cancelled() {
            break;
        }
        let i = next.fetch_add(1, Ordering::Relaxed);
        if i >= jobs.len() {
            break;
        }
        let (index, item, out_path) = &jobs[i];
        progress.set_label(format!(
            "{}{}（{}/{}）",
            join_rel(&item.dirs, ""),
            item.name,
            index + 1,
            count
        ));
        let outcome = (|| -> Result<(), String> {
            let loc = match source {
                Source::Local => {
                    let (parent, idx, pos) = index::find_local(Path::new(&item.key), root)?;
                    FileLoc::Local {
                        parent,
                        entry: idx.entries[pos].clone(),
                    }
                }
                Source::Remote { plugin, .. } => {
                    let (_parent_key, parent_real, idx, pos) =
                        crate::remote::find_entry(plugin, &remote_cache, root, &item.key)?;
                    FileLoc::Remote {
                        plugin: plugin.clone(),
                        parent: parent_real,
                        entry: idx.entries[pos].clone(),
                    }
                }
            };
            let file = loc.open(root)?;
            let written = (|| -> Result<(), String> {
                let sink = std::fs::File::create(out_path).map_err(|e| e.to_string())?;
                let mut sink = ProgressWriter::new(sink, progress.clone());
                if part_parallel {
                    file.decrypt_to_parallel(&mut sink)?;
                } else {
                    file.decrypt_to(&mut sink)?;
                }
                sink.flush().map_err(|e| e.to_string())
            })();
            if written.is_err() {
                let _ = std::fs::remove_file(out_path);
            }
            written
        })();
        match outcome {
            Ok(()) => {
                // 记为已完成并置脏：节拍线程据此把检查点写盘，重启后跳过这个文件。
                ckpt.finish(&item.key);
                exported.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                let rel = join_rel(&item.dirs, &item.name);
                eprintln!("[导出] {rel}：{e}");
                failed.lock().unwrap().push(format!("{rel}：{e}"));
            }
        }
    };
    if workers <= 1 {
        work();
    } else {
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(work);
            }
        });
    }
    if progress.cancelled() {
        return Err(CANCELLED.to_string());
    }
    let exported = already + exported.load(Ordering::Relaxed);
    let failed = failed.into_inner().unwrap();
    if failed.is_empty() {
        return Ok(format!("已导出 {exported} 个文件"));
    }
    let first = failed.first().cloned().unwrap_or_default();
    Err(format!(
        "已导出 {exported} 个，失败 {} 个（第一个：{first}）",
        failed.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsc_core::DEFAULT_CHUNK_SIZE;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fsc-transfer-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn count_part_files(dir: &Path) -> usize {
        let mut total = 0usize;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                total += count_part_files(&path);
            } else if !path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with(".fscindex"))
                .unwrap_or(false)
            {
                total += 1;
            }
        }
        total
    }



    /// 不经 Tauri 运行时直接测 run_encrypt / run_decrypt：目录索引 + 物理分块 + 只改索引改名。
    #[test]
    fn encrypt_then_decrypt_roundtrip_with_parts() {
        let src = temp_dir("rt-src");
        let out = temp_dir("rt-out");
        let export = temp_dir("rt-export");
        std::fs::create_dir_all(src.join("照片/2024")).unwrap();
        std::fs::write(src.join("照片/a.txt"), b"hello").unwrap();
        let big: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.join("照片/2024/b.bin"), &big).unwrap();

        let key = RootKey::from_bytes([9u8; 32]);
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        let progress = Progress::new();
        let ckpt = Checkpoint::new();
        let summary = run_encrypt(
            &[src.join("照片")],
            &Destination::Local(out.clone()),
            &key,
            &opts,
            2000,
            &progress,
            &ckpt,
        )
        .unwrap();
        assert_eq!(summary, "2 个文件");

        // 根目录索引里有一个「照片」目录；子目录索引里两个文件，其中 b.bin 拆成 3 个物理分片。
        let root_idx = index::load_local(&out, &key).unwrap();
        assert_eq!(root_idx.entries.len(), 1);
        assert_eq!(root_idx.entries[0].name, "照片");
        let child_dir = out.join(&root_idx.entries[0].phys);
        let child_idx = index::load_local(&child_dir, &key).unwrap();
        assert_eq!(child_idx.entries.len(), 2);
        let dir_entry = child_idx.entries.iter().find(|e| e.name == "2024").unwrap();
        let grand_dir = child_dir.join(&dir_entry.phys);
        let grand_idx = index::load_local(&grand_dir, &key).unwrap();
        let b_entry = grand_idx.entries.iter().find(|e| e.name == "b.bin").unwrap();
        assert_eq!(b_entry.parts.len(), 3);
        assert_eq!(b_entry.size, 5000);
        // 物理数据文件数 = a.txt 1 片 + b.bin 3 片 = 4（.fscindex 不计）
        assert_eq!(count_part_files(&out), 4);

        // 改名只改索引，物理 key 与分片不动。
        let b_key = b_entry.local_key(&grand_dir);
        let before_parts = b_entry.parts.clone();
        crate::ops::rename_local(&b_key, false, "改名后.bin", &key).unwrap();
        let mut idx_after = index::load_local(&grand_dir, &key).unwrap();
        let renamed = idx_after.entries.iter().find(|e| e.name == "改名后.bin").unwrap();
        assert_eq!(renamed.parts, before_parts);
        assert_eq!(count_part_files(&out), 4);

        // 改回原名，导出核对内容。
        crate::ops::rename_local(&b_key, false, "b.bin", &key).unwrap();
        idx_after = index::load_local(&grand_dir, &key).unwrap();
        let mut files: Vec<DecryptItem> = child_idx
            .entries
            .iter()
            .filter(|e| !e.is_dir())
            .map(|e| DecryptItem {
                key: e.local_key(&child_dir).to_string_lossy().into_owned(),
                name: e.name.clone(),
                size: e.size,
                is_dir: false,
            })
            .collect();
        files.extend(idx_after.entries.iter().map(|e| DecryptItem {
            key: e.local_key(&grand_dir).to_string_lossy().into_owned(),
            name: e.name.clone(),
            size: e.size,
            is_dir: false,
        }));
        let progress2 = Progress::new();
        let finished2 = Checkpoint::new();
        let summary = run_decrypt(
            &files,
            &Source::Local,
            &export,
            &key,
            &progress2,
            &finished2,
        )
        .unwrap();
        assert_eq!(summary, "已导出 2 个文件");
        // 再次上传同名条目必须报错且不产生新条目/新密文文件。
        let before = count_part_files(&out);
        let dup = run_encrypt(
            &[src.join("照片")],
            &Destination::Local(out.clone()),
            &key,
            &opts,
            2000,
            &Progress::new(),
            &Checkpoint::new(),
        );
        assert!(dup.is_err(), "重复上传应报错");
        assert!(dup.unwrap_err().contains("已存在同名条目"));
        assert_eq!(index::load_local(&out, &key).unwrap().entries.len(), 1);
        assert_eq!(count_part_files(&out), before);
        let mut names: Vec<String> = std::fs::read_dir(&export)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["a.txt", "b.bin"]);
        assert_eq!(std::fs::read(export.join("b.bin")).unwrap(), big);

        std::fs::remove_dir_all(&src).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
        std::fs::remove_dir_all(&export).unwrap();
    }

    /// 两个同名文件夹并发加密到同一目标目录：只应留下一个根条目；失败的一方要把自己建的
    /// 随机目录与密文分片清理干净（不留孤儿、不产生同名重复条目）。
    #[test]
    fn concurrent_same_name_encrypt_keeps_single_entry_without_orphans() {
        let base = temp_dir("same-name");
        let out = temp_dir("same-name-out");
        for tag in ["左", "右"] {
            let src = base.join(tag).join("同名");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(src.join(format!("{tag}.txt")), tag.as_bytes()).unwrap();
        }
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        let run = |tag: &'static str| {
            let src = base.join(tag).join("同名");
            let dir = out.clone();
            let opts = opts.clone();
            std::thread::spawn(move || {
                let key = RootKey::from_bytes([9u8; 32]);
                run_encrypt(
                    &[src],
                    &Destination::Local(dir),
                    &key,
                    &opts,
                    4096,
                    &Progress::new(),
                    &Checkpoint::new(),
                )
            })
        };
        let a = run("左");
        let b = run("右");
        let results = [a.join().unwrap(), b.join().unwrap()];
        assert_eq!(
            results.iter().filter(|r| r.is_ok()).count(),
            1,
            "应当恰好一个成功：{results:?}"
        );
        let key = RootKey::from_bytes([9u8; 32]);
        let root = index::load_local(&out, &key).unwrap();
        assert_eq!(root.entries.len(), 1, "根索引只能有一个同名条目");
        assert_eq!(root.entries[0].name, "同名");
        // 物理文件只剩赢家的：1 个文件分片（.fscindex 不计），输家的分片与随机目录已清理。
        assert_eq!(count_part_files(&out), 1);
        std::fs::remove_dir_all(&base).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    /// 两个不同名文件夹并行加密到同一目标目录：两条都要保留在根索引里，
    /// 不能出现「后完成任务的保存把先完成任务的根条目覆盖掉」（2026-12-29 蓝奏云丢条目的根因）。
    #[test]
    fn parallel_encrypt_two_folders_keeps_both_entries() {
        let base = temp_dir("parallel-two");
        let out = temp_dir("parallel-two-out");
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        for tag in ["甲", "乙"] {
            let src = base.join(tag);
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(src.join("data.bin"), &payload).unwrap();
        }
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        let run = |tag: &'static str| {
            let src = base.join(tag);
            let dir = out.clone();
            let opts = opts.clone();
            std::thread::spawn(move || {
                let key = RootKey::from_bytes([9u8; 32]);
                run_encrypt(
                    &[src],
                    &Destination::Local(dir),
                    &key,
                    &opts,
                    64 * 1024,
                    &Progress::new(),
                    &Checkpoint::new(),
                )
            })
        };
        let a = run("甲");
        let b = run("乙");
        a.join().unwrap().unwrap();
        b.join().unwrap().unwrap();
        let key = RootKey::from_bytes([9u8; 32]);
        let root = index::load_local(&out, &key).unwrap();
        let mut names: Vec<String> = root.entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["乙", "甲"], "两条根条目都必须保留");
        // 每个文件 300000 字节按 64KiB 分 5 片，共 10 个分片文件（.fscindex 不计）。
        assert_eq!(count_part_files(&out), 10);
        std::fs::remove_dir_all(&base).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    /// 导出文件夹：递归展开并保留目录层级，空目录也一并建出。
    #[test]
    fn decrypt_folder_keeps_structure_and_empty_dirs() {
        let src = temp_dir("dir-src");
        let out = temp_dir("dir-out");
        let export = temp_dir("dir-export");
        std::fs::create_dir_all(src.join("资料/子目录/空目录")).unwrap();
        std::fs::write(src.join("资料/说明.txt"), b"readme").unwrap();
        let data: Vec<u8> = (0..3000u32).map(|i| (i % 253) as u8).collect();
        std::fs::write(src.join("资料/子目录/data.bin"), &data).unwrap();

        let key = RootKey::from_bytes([11u8; 32]);
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        run_encrypt(
            &[src.join("资料")],
            &Destination::Local(out.clone()),
            &key,
            &opts,
            0,
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();

        let root_idx = index::load_local(&out, &key).unwrap();
        let dir_entry = &root_idx.entries[0];
        assert!(dir_entry.is_dir());
        let items = vec![DecryptItem {
            key: dir_entry.local_key(&out).to_string_lossy().into_owned(),
            name: dir_entry.name.clone(),
            size: 0,
            is_dir: true,
        }];
        let progress = Progress::new();
        let finished = Checkpoint::new();
        let summary = run_decrypt(&items, &Source::Local, &export, &key, &progress, &finished).unwrap();
        assert_eq!(summary, "已导出 2 个文件");
        assert_eq!(std::fs::read(export.join("资料/说明.txt")).unwrap(), b"readme");
        assert_eq!(std::fs::read(export.join("资料/子目录/data.bin")).unwrap(), data);
        assert!(export.join("资料/子目录/空目录").is_dir());

        for d in [src, out, export] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// 真实蓝奏云账号端到端：本机→网盘复制（经中转）、同账号移动（只改索引，含文件夹）、
    /// 同账号复制（独立副本）、删除源后副本仍可用，以及目录清理。
    #[test]
    #[ignore = "需要真实蓝奏云账号 bin/data/lanzou-session.json 与网络"]
    fn lanzou_copy_move_end_to_end() {
        let session_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../bin/data/lanzou-session.json");
        let session: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&session_path).unwrap()).unwrap();
        let ylogin = session["ylogin"].as_str().unwrap().to_string();
        let info = session["phpdisk_info"].as_str().unwrap().to_string();
        let exe = Path::new(env!("CARGO_MANIFEST_DIR")).join("../bin/plugins/fsc-lanzou.exe");
        let plugin = fsc_plugin::Plugin::spawn(&exe).expect("spawn lanzou");
        plugin
            .connect(&format!("lanzou://{ylogin}"), &ylogin, &info)
            .expect("connect lanzou");
        let key = fsc_core::builtin_root_key();
        let indices = Arc::new(Mutex::new(RemoteCache::default()));
        let work_dir = crate::remote::ensure_work_dir(&plugin).unwrap();
        let tag = format!("fsc-copytest-{}", std::process::id());
        let src_name = format!("{tag}-src");
        let dst_name = format!("{tag}-dst");
        let base = temp_dir("lz-e2e");

        let cleanup = |name: &str| {
            let entries = crate::remote::list_remote(&plugin, &indices, &key, &work_dir)
                .unwrap_or_default();
            if let Some(e) = entries.iter().find(|e| e.is_dir() && e.name == name) {
                let k = e.remote_key(&work_dir);
                let _ = crate::remote::delete_remote(&plugin, &indices, &key, &[(k, true)]);
            }
        };
        cleanup(&src_name);
        cleanup(&dst_name);

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::remote::create_dir_remote(&plugin, &indices, &key, &work_dir, &src_name).unwrap();
            crate::remote::create_dir_remote(&plugin, &indices, &key, &work_dir, &dst_name).unwrap();
            let root_list = crate::remote::list_remote(&plugin, &indices, &key, &work_dir).unwrap();
            let src_key = root_list
                .iter()
                .find(|e| e.is_dir() && e.name == src_name)
                .unwrap()
                .remote_key(&work_dir);
            let dst_key = root_list
                .iter()
                .find(|e| e.is_dir() && e.name == dst_name)
                .unwrap()
                .remote_key(&work_dir);

            // 本机密文目录：照片/a.txt + 照片/2024/b.bin
            let out = base.join("out");
            std::fs::create_dir_all(base.join("src/照片/2024")).unwrap();
            std::fs::write(base.join("src/照片/a.txt"), b"hello-copy").unwrap();
            let big: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
            std::fs::write(base.join("src/照片/2024/b.bin"), &big).unwrap();
            let opts = EncryptOptions {
                chunk_size: DEFAULT_CHUNK_SIZE,
            };
            run_encrypt(
                &[base.join("src/照片")],
                &Destination::Local(out.clone()),
                &key,
                &opts,
                0,
                &Progress::new(),
                &Checkpoint::new(),
            )
            .unwrap();
            let local_idx = index::load_local(&out, &key).unwrap();
            let photo = &local_idx.entries[0];
            let relay = base.join("relay");
            let item = crate::copy::RelayItem {
                key: photo.local_key(&out).to_string_lossy().into_owned(),
                name: photo.name.clone(),
                size: 0,
                is_dir: true,
            };

            // 1) 本机 → 网盘：密文经中转复制
            let spec = crate::copy::RelaySpec {
                source: crate::copy::RelaySource::Local,
                dest: crate::copy::RelayDest::Remote {
                    url: "test://plugin".to_string(),
                    plugin: plugin.clone(),
                    dir_key: dst_key.clone(),
                    indices: indices.clone(),
                },
                items: vec![item],
                mode: crate::copy::CopyMode::Copy,
                relay_dir: relay.clone(),
                root: key.duplicate(),
            };
            let progress = Progress::new();
            let ckpt = Checkpoint::new();
            let summary = crate::copy::run_relay_copy(&spec, &progress, &ckpt).unwrap();
            assert_eq!(summary, "已复制 2 个文件");

            let read_remote = |key_str: &str| -> Vec<u8> {
                let (_pk, parent_real, idx, pos) =
                    crate::remote::find_entry(&plugin, &indices, &key, key_str).unwrap();
                let loc = FileLoc::Remote {
                    plugin: plugin.clone(),
                    parent: parent_real,
                    entry: idx.entries[pos].clone(),
                };
                let file = loc.open(&key).unwrap();
                let mut buf = Vec::new();
                file.decrypt_to(&mut buf).unwrap();
                buf
            };
            let dst_list = crate::remote::list_remote(&plugin, &indices, &key, &dst_key).unwrap();
            assert_eq!(dst_list.len(), 1);
            assert_eq!(dst_list[0].name, "照片");
            let folder_key = dst_list[0].remote_key(&dst_key);
            let inner = crate::remote::list_remote(&plugin, &indices, &key, &folder_key).unwrap();
            let a_entry = inner.iter().find(|e| !e.is_dir() && e.name == "a.txt").unwrap();
            assert_eq!(read_remote(&a_entry.remote_key(&folder_key)), b"hello-copy");

            // 2) 同账号剪切（移动）：只改索引，把「照片」从 dst 移到 src
            let msg = crate::copy::move_remote_items(
                &plugin,
                &indices,
                &key,
                &[crate::copy::RelayItem {
                    key: folder_key.clone(),
                    name: "照片".to_string(),
                    size: 0,
                    is_dir: true,
                }],
                &src_key,
            )
            .unwrap();
            assert_eq!(msg, "已移动 1 项");
            assert!(crate::remote::list_remote(&plugin, &indices, &key, &dst_key)
                .unwrap()
                .is_empty());
            let src_list = crate::remote::list_remote(&plugin, &indices, &key, &src_key).unwrap();
            assert_eq!(src_list.len(), 1);
            let moved_key = src_list[0].remote_key(&src_key);
            assert_eq!(
                crate::remote::display_path(&plugin, &indices, &key, &moved_key),
                format!("/云上时光/{src_name}/照片")
            );
            let moved_inner = crate::remote::list_remote(&plugin, &indices, &key, &moved_key).unwrap();
            let a_moved = moved_inner.iter().find(|e| !e.is_dir() && e.name == "a.txt").unwrap();
            assert_eq!(read_remote(&a_moved.remote_key(&moved_key)), b"hello-copy");
            let sub_dir = moved_inner.iter().find(|e| e.is_dir() && e.name == "2024").unwrap();
            let sub_key = sub_dir.remote_key(&moved_key);
            let sub_inner = crate::remote::list_remote(&plugin, &indices, &key, &sub_key).unwrap();
            let b_entry = sub_inner.iter().find(|e| !e.is_dir() && e.name == "b.bin").unwrap();
            assert_eq!(read_remote(&b_entry.remote_key(&sub_key)), big);

            // 3) 同账号复制：独立副本从 src 复制回 dst
            let spec2 = crate::copy::RelaySpec {
                source: crate::copy::RelaySource::Remote {
                    url: "test://plugin".to_string(),
                    plugin: plugin.clone(),
                    indices: indices.clone(),
                },
                dest: crate::copy::RelayDest::Remote {
                    url: "test://plugin".to_string(),
                    plugin: plugin.clone(),
                    dir_key: dst_key.clone(),
                    indices: indices.clone(),
                },
                items: vec![crate::copy::RelayItem {
                    key: moved_key.clone(),
                    name: "照片".to_string(),
                    size: 0,
                    is_dir: true,
                }],
                mode: crate::copy::CopyMode::Copy,
                relay_dir: relay.clone(),
                root: key.duplicate(),
            };
            let p2 = Progress::new();
            let ckpt2 = Checkpoint::new();
            let summary2 = crate::copy::run_relay_copy(&spec2, &p2, &ckpt2).unwrap();
            assert_eq!(summary2, "已复制 2 个文件");

            // 4) 网盘 → 本机：复制到 localA
            let dst_list2 = crate::remote::list_remote(&plugin, &indices, &key, &dst_key).unwrap();
            assert_eq!(dst_list2.len(), 1);
            let copy_key = dst_list2[0].remote_key(&dst_key);
            let local_a = base.join("localA");
            let spec3 = crate::copy::RelaySpec {
                source: crate::copy::RelaySource::Remote {
                    url: "test://plugin".to_string(),
                    plugin: plugin.clone(),
                    indices: indices.clone(),
                },
                dest: crate::copy::RelayDest::Local { dir: local_a.clone() },
                items: vec![crate::copy::RelayItem {
                    key: copy_key.clone(),
                    name: "照片".to_string(),
                    size: 0,
                    is_dir: true,
                }],
                mode: crate::copy::CopyMode::Copy,
                relay_dir: relay.clone(),
                root: key.duplicate(),
            };
            let s3 = crate::copy::run_relay_copy(
                &spec3,
                &Progress::new(),
                &Checkpoint::new(),
            )
            .unwrap();
            assert_eq!(s3, "已复制 2 个文件");
            let read_local = |dir: &Path, name: &str| -> Vec<u8> {
                let idx = index::load_local(dir, &key).unwrap();
                let e = idx.entries.iter().find(|e| e.name == name).unwrap();
                let f = FileLoc::Local {
                    parent: dir.to_path_buf(),
                    entry: e.clone(),
                }
                .open(&key)
                .unwrap();
                let mut buf = Vec::new();
                f.decrypt_to(&mut buf).unwrap();
                buf
            };
            let local_a_idx = index::load_local(&local_a, &key).unwrap();
            assert_eq!(local_a_idx.entries.len(), 1);
            assert_eq!(local_a_idx.entries[0].name, "照片");
            let local_a_folder = local_a.join(&local_a_idx.entries[0].phys);
            assert_eq!(read_local(&local_a_folder, "a.txt"), b"hello-copy");
            // 复制模式下网盘副本仍在
            assert_eq!(
                crate::remote::list_remote(&plugin, &indices, &key, &dst_key)
                    .unwrap()
                    .len(),
                1
            );

            // 5) 网盘 → 本机：剪切到 localB，网盘来源条目被删除
            let local_b = base.join("localB");
            let spec4 = crate::copy::RelaySpec {
                source: crate::copy::RelaySource::Remote {
                    url: "test://plugin".to_string(),
                    plugin: plugin.clone(),
                    indices: indices.clone(),
                },
                dest: crate::copy::RelayDest::Local { dir: local_b.clone() },
                items: vec![crate::copy::RelayItem {
                    key: copy_key.clone(),
                    name: "照片".to_string(),
                    size: 0,
                    is_dir: true,
                }],
                mode: crate::copy::CopyMode::Cut,
                relay_dir: relay.clone(),
                root: key.duplicate(),
            };
            let s4 = crate::copy::run_relay_copy(
                &spec4,
                &Progress::new(),
                &Checkpoint::new(),
            )
            .unwrap();
            assert_eq!(s4, "已移动 2 个文件");
            assert!(crate::remote::list_remote(&plugin, &indices, &key, &dst_key)
                .unwrap()
                .is_empty());
            let local_b_idx = index::load_local(&local_b, &key).unwrap();
            assert_eq!(local_b_idx.entries.len(), 1);
            let local_b_folder = local_b.join(&local_b_idx.entries[0].phys);
            assert_eq!(read_local(&local_b_folder, "a.txt"), b"hello-copy");

            // 6) 删除源目录（包含移动过来的原「照片」），本机副本 localA/localB 均应完整保留
            crate::remote::delete_remote(&plugin, &indices, &key, &[(src_key.clone(), true)])
                .unwrap();
            assert_eq!(read_local(&local_a_folder, "a.txt"), b"hello-copy");
            assert_eq!(read_local(&local_b_folder, "a.txt"), b"hello-copy");
        }));

        // 无论成败都清理测试目录
        cleanup(&src_name);
        cleanup(&dst_name);
        let _ = std::fs::remove_dir_all(&base);
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
        let root_after = crate::remote::list_remote(&plugin, &indices, &key, &work_dir).unwrap();
        assert!(!root_after.iter().any(|e| e.name.starts_with(&tag)));
    }

    /// 本机 → 本机粘贴（复制/剪切）：经中转任务搬运密文本机目录，复制不改源、剪切成功后删源。
    #[test]
    fn relay_copy_and_cut_between_local_dirs() {
        let base = temp_dir("relay-local");
        let src = base.join("src");
        let dst1 = base.join("dst1");
        let dst2 = base.join("dst2");
        let input = base.join("input");
        std::fs::create_dir_all(input.join("照片/2024")).unwrap();
        std::fs::write(input.join("照片/a.txt"), b"local-copy").unwrap();
        let big: Vec<u8> = (0..2000u32).map(|i| (i % 249) as u8).collect();
        std::fs::write(input.join("照片/2024/b.bin"), &big).unwrap();
        let key = RootKey::from_bytes([31u8; 32]);
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        run_encrypt(
            &[input.join("照片")],
            &Destination::Local(src.clone()),
            &key,
            &opts,
            0,
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();
        let src_idx = index::load_local(&src, &key).unwrap();
        let photo = &src_idx.entries[0];
        let item = crate::copy::RelayItem {
            key: photo.local_key(&src).to_string_lossy().into_owned(),
            name: photo.name.clone(),
            size: 0,
            is_dir: true,
        };
        let read_file = |dir: &Path, name: &str| -> Vec<u8> {
            let idx = index::load_local(dir, &key).unwrap();
            let e = idx.entries.iter().find(|e| e.name == name).unwrap();
            let file = FileLoc::Local {
                parent: dir.to_path_buf(),
                entry: e.clone(),
            }
            .open(&key)
            .unwrap();
            let mut buf = Vec::new();
            file.decrypt_to(&mut buf).unwrap();
            buf
        };

        // 复制到 dst1
        let spec = crate::copy::RelaySpec {
            source: crate::copy::RelaySource::Local,
            dest: crate::copy::RelayDest::Local { dir: dst1.clone() },
            items: vec![item.clone()],
            mode: crate::copy::CopyMode::Copy,
            relay_dir: base.join("relay"),
            root: key.duplicate(),
        };
        let summary =
            crate::copy::run_relay_copy(&spec, &Progress::new(), &Checkpoint::new())
                .unwrap();
        assert_eq!(summary, "已复制 2 个文件");
        let dst1_idx = index::load_local(&dst1, &key).unwrap();
        assert_eq!(dst1_idx.entries.len(), 1);
        assert_eq!(dst1_idx.entries[0].name, "照片");
        let folder1 = dst1.join(&dst1_idx.entries[0].phys);
        assert_eq!(read_file(&folder1, "a.txt"), b"local-copy");
        assert_eq!(index::load_local(&src, &key).unwrap().entries.len(), 1);

        // 剪切到 dst2：源目录条目与密文被删除，目标可读
        let spec2 = crate::copy::RelaySpec {
            source: crate::copy::RelaySource::Local,
            dest: crate::copy::RelayDest::Local { dir: dst2.clone() },
            items: vec![item],
            mode: crate::copy::CopyMode::Cut,
            relay_dir: base.join("relay"),
            root: key.duplicate(),
        };
        let summary2 =
            crate::copy::run_relay_copy(&spec2, &Progress::new(), &Checkpoint::new())
                .unwrap();
        assert_eq!(summary2, "已移动 2 个文件");
        assert!(index::load_local(&src, &key).unwrap().entries.is_empty());
        let dst2_idx = index::load_local(&dst2, &key).unwrap();
        assert_eq!(dst2_idx.entries.len(), 1);
        let folder2 = dst2.join(&dst2_idx.entries[0].phys);
        assert_eq!(read_file(&folder2, "a.txt"), b"local-copy");
        let inner = index::load_local(&folder2, &key).unwrap();
        let sub = inner.entries.iter().find(|e| e.is_dir() && e.name == "2024").unwrap();
        assert_eq!(read_file(&folder2.join(&sub.phys), "b.bin"), big);

        std::fs::remove_dir_all(&base).unwrap();
    }

    /// 删除目录树里全部 .fscindex / .fscindex.bak，模拟「加密完成但目录索引还没合并落盘时程序退出」。
    fn strip_indexes(dir: &Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                strip_indexes(&path);
            } else {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name.starts_with(".fscindex") {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }

    /// 加密续传：模拟程序在索引合并落盘前退出（检查点里有目录/已完成条目，磁盘上有已建目录与分片）。
    /// 重启后续跑：跳过已完成条目、清掉半截登记分片、补齐未完成文件并合并写入索引，无重复条目/孤儿。
    #[test]
    fn encrypt_resume_from_checkpoint_after_interrupt() {
        let src = temp_dir("resume-src");
        let out = temp_dir("resume-out");
        let export = temp_dir("resume-export");
        std::fs::create_dir_all(src.join("包/子")).unwrap();
        std::fs::write(src.join("包/a.txt"), b"alpha").unwrap();
        std::fs::write(src.join("包/子/b.txt"), b"beta").unwrap();
        let key = RootKey::from_bytes([21u8; 32]);
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };

        // 第一次运行拿到「中断前」的检查点快照与磁盘产物
        let ckpt1 = Checkpoint::new();
        let first = run_encrypt(
            &[src.join("包")],
            &Destination::Local(out.clone()),
            &key,
            &opts,
            0,
            &Progress::new(),
            &ckpt1,
        )
        .unwrap();
        assert_eq!(first, "2 个文件");
        let finished: HashSet<String> = ckpt1.finished.lock().unwrap().clone();
        for rel in ["包", "包/a.txt", "包/子", "包/子/b.txt"] {
            assert!(finished.contains(rel), "检查点应记录已完成条目 {rel}");
        }
        let part_count_before = count_part_files(&out);

        // 模拟崩溃现场①：目录索引还没合并落盘（磁盘上的索引全部抹掉，物理目录与分片保留）
        strip_indexes(&out);
        // 模拟崩溃现场②：b.txt 还没完成——从检查点里撤掉它的完成记录与条目，删掉它的分片
        let mut snapshot = ckpt1.encrypt.lock().unwrap().clone();
        let sub_dir = snapshot.dirs.get("包/子").cloned().unwrap();
        let sub_idx = snapshot.indices.get_mut("包/子").unwrap();
        let pos = sub_idx.entries.iter().position(|e| e.name == "b.txt").unwrap();
        let b_entry = sub_idx.entries.remove(pos);
        let b_part = Path::new(&sub_dir).join(&b_entry.parts[0]);
        std::fs::remove_file(&b_part).unwrap();
        let mut finished: HashSet<String> = finished;
        finished.remove("包/子/b.txt");
        // 模拟崩溃现场③：留一个「正在写但未登记」的半截分片
        let pending_part = out.join("pending-half.bin");
        std::fs::write(&pending_part, b"half-written").unwrap();
        snapshot.pending_parts.push(pending_part.to_string_lossy().into_owned());

        // 重启：用检查点恢复的 Checkpoint 续跑
        let ckpt2 = Checkpoint::from_parts(finished, snapshot);
        let summary = run_encrypt(
            &[src.join("包")],
            &Destination::Local(out.clone()),
            &key,
            &opts,
            0,
            &Progress::new(),
            &ckpt2,
        )
        .unwrap();
        assert_eq!(summary, "2 个文件");
        assert!(!pending_part.exists(), "半截分片应被清掉");

        // 目录索引结构完整、无重复条目；分片数不变（b.txt 的旧分片删了，续传新建 1 片）
        let root = index::load_local(&out, &key).unwrap();
        assert_eq!(root.entries.len(), 1);
        assert_eq!(root.entries[0].name, "包");
        assert_eq!(count_part_files(&out), part_count_before);
        let folder = out.join(&root.entries[0].phys);
        let folder_idx = index::load_local(&folder, &key).unwrap();
        assert_eq!(folder_idx.entries.len(), 2, "目录里应是 a.txt + 子目录");
        assert!(folder_idx.entries.iter().any(|e| e.name == "a.txt"));
        // 全部导出核对内容（续传补齐的 b.txt 与保留下来的 a.txt 都可解密）
        let items = vec![DecryptItem {
            key: folder.to_string_lossy().into_owned(),
            name: "包".to_string(),
            size: 0,
            is_dir: true,
        }];
        let ckpt3 = Checkpoint::new();
        let summary = run_decrypt(&items, &Source::Local, &export, &key, &Progress::new(), &ckpt3)
            .unwrap();
        assert_eq!(summary, "已导出 2 个文件");
        assert_eq!(std::fs::read(export.join("包/a.txt")).unwrap(), b"alpha");
        assert_eq!(std::fs::read(export.join("包/子/b.txt")).unwrap(), b"beta");

        for d in [src, out, export] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// 导出续传：检查点里记为已完成的文件直接跳过（不重新导出、不覆盖已落盘文件），只导剩下的。
    #[test]
    fn decrypt_resume_skips_finished_files() {
        let src = temp_dir("dresume-src");
        let out = temp_dir("dresume-out");
        let export = temp_dir("dresume-export");
        std::fs::write(src.join("a.txt"), b"alpha").unwrap();
        std::fs::write(src.join("b.txt"), b"beta").unwrap();
        let key = RootKey::from_bytes([22u8; 32]);
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        run_encrypt(
            &[src.join("a.txt"), src.join("b.txt")],
            &Destination::Local(out.clone()),
            &key,
            &opts,
            0,
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();
        let idx = index::load_local(&out, &key).unwrap();
        let items: Vec<DecryptItem> = idx
            .entries
            .iter()
            .map(|e| DecryptItem {
                key: e.local_key(&out).to_string_lossy().into_owned(),
                name: e.name.clone(),
                size: e.size,
                is_dir: false,
            })
            .collect();
        let a_key = items.iter().find(|i| i.name == "a.txt").unwrap().key.clone();
        // 上次已经导出过 a.txt：落盘文件在，检查点里记着它已完成
        std::fs::create_dir_all(&export).unwrap();
        std::fs::write(export.join("a.txt"), b"alpha").unwrap();
        let ckpt = Checkpoint::new();
        ckpt.finish(&a_key);
        let summary = run_decrypt(&items, &Source::Local, &export, &key, &Progress::new(), &ckpt)
            .unwrap();
        assert_eq!(summary, "已导出 2 个文件");
        let b_key = items.iter().find(|i| i.name == "b.txt").unwrap().key.clone();
        assert!(ckpt.has_finished(&a_key));
        assert!(ckpt.has_finished(&b_key));
        let mut names: Vec<String> = std::fs::read_dir(&export)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["a.txt", "b.txt"], "已完成的 a.txt 不应被重复导出成副本");
        assert_eq!(std::fs::read(export.join("b.txt")).unwrap(), b"beta");

        for d in [src, out, export] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// 持久化的任务参数：JSON 往返不变形；能取出任务依赖的网盘空间 url；运行中参数可转成持久化形式。
    #[test]
    fn stored_spec_roundtrip_and_mapping() {
        let remote = StoredSpec::Encrypt {
            inputs: vec!["C:/资料/照片".to_string()],
            dest: StoredDest::Remote {
                url: "quark://alice".to_string(),
                dir: "/云上时光".to_string(),
            },
            chunk_size: 1024 * 1024,
            part_size: 100 * 1024 * 1024,
        };
        let text = serde_json::to_string(&remote).unwrap();
        let back: StoredSpec = serde_json::from_str(&text).unwrap();
        assert_eq!(back.remote_urls(), vec!["quark://alice"]);
        match back {
            StoredSpec::Encrypt {
                inputs,
                dest: StoredDest::Remote { url, dir },
                chunk_size,
                part_size,
            } => {
                assert_eq!(inputs, ["C:/资料/照片"]);
                assert_eq!(url, "quark://alice");
                assert_eq!(dir, "/云上时光");
                assert_eq!((chunk_size, part_size), (1024 * 1024, 100 * 1024 * 1024));
            }
            other => panic!("不应变成其它形态：{other:?}"),
        }
        let local_decrypt = StoredSpec::Decrypt {
            files: vec![StoredItem {
                key: "C:/密文/a".to_string(),
                name: "a.txt".to_string(),
                size: 5,
                is_dir: false,
            }],
            source: StoredSource::Local,
            out_dir: "C:/导出".to_string(),
        };
        assert!(local_decrypt.remote_urls().is_empty());

        // 运行中的本机加密任务 → 持久化参数（远端落点不可用时返回 None 的路径由 Copy 覆盖）
        let kind = JobKind::Encrypt {
            inputs: vec![PathBuf::from("C:/资料/照片")],
            dest: Destination::Local(PathBuf::from("C:/目标")),
            root: RootKey::from_bytes([3u8; 32]),
            opts: EncryptOptions {
                chunk_size: DEFAULT_CHUNK_SIZE,
            },
            part_size: 4096,
        };
        let mapped = stored_spec_of(Some(&JobSpec::Ready(Arc::new(kind)))).unwrap();
        assert!(mapped.remote_urls().is_empty());
        match mapped {
            StoredSpec::Encrypt {
                dest: StoredDest::Local { dir },
                part_size,
                ..
            } => {
                assert_eq!(dir, "C:/目标");
                assert_eq!(part_size, 4096);
            }
            other => panic!("不应变成其它形态：{other:?}"),
        }
        assert!(stored_spec_of(None).is_none());
    }

    fn dummy_job(id: u64, state: JobState) -> Job {
        Job {
            id,
            title: String::new(),
            kind: "encrypt".to_string(),
            target: String::new(),
            spec: None,
            state,
            progress: Progress::new(),
            speed: 0.0,
            sample: None,
            message: None,
            at: 0,
            ckpt: Checkpoint::new(),
        }
    }

    /// 队列内存裁剪：最多 200 条，优先淘汰最老的已结束条目，保留活动任务。
    #[test]
    fn queue_trim_caps_at_200_and_keeps_active() {
        let mut jobs: Vec<Job> = (1..=250).map(|id| dummy_job(id, JobState::Done)).collect();
        trim_jobs(&mut jobs);
        assert_eq!(jobs.len(), 200);
        assert_eq!(jobs.first().unwrap().id, 51);
        assert_eq!(jobs.last().unwrap().id, 250);

        let mut jobs: Vec<Job> = (1..=200).map(|id| dummy_job(id, JobState::Done)).collect();
        jobs.push(dummy_job(201, JobState::Queued));
        trim_jobs(&mut jobs);
        assert_eq!(jobs.len(), 200);
        assert!(jobs.iter().any(|j| j.id == 201 && j.state == JobState::Queued));
        assert!(!jobs.iter().any(|j| j.id == 1));

        // 极端：全部是排队任务时丢最老的排队任务
        let mut jobs: Vec<Job> = (1..=205).map(|id| dummy_job(id, JobState::Queued)).collect();
        trim_jobs(&mut jobs);
        assert_eq!(jobs.len(), 200);
        assert_eq!(jobs.first().unwrap().id, 6);
    }

    /// Copy 任务参数持久化：JSON 往返不变形；依赖的网盘空间 url 可取出（跨网盘搬运两个都要）。
    #[test]
    fn stored_spec_copy_roundtrip_and_job_mapping() {
        use crate::copy::{CopyMode, RelayDest, RelayItem, RelaySource, RelaySpec};
        let stored = StoredSpec::Copy {
            source: StoredSource::Remote {
                url: "quark://alice".to_string(),
            },
            dest: StoredDest::Remote {
                url: "baidu://bob".to_string(),
                dir: "/云上时光/dir".to_string(),
            },
            items: vec![StoredItem {
                key: "/云上时光/a".to_string(),
                name: "照片".to_string(),
                size: 0,
                is_dir: true,
            }],
            mode: CopyMode::Cut,
            relay_dir: "C:/tmp/relay".to_string(),
        };
        let text = serde_json::to_string(&stored).unwrap();
        let back: StoredSpec = serde_json::from_str(&text).unwrap();
        assert_eq!(back.remote_urls(), vec!["quark://alice", "baidu://bob"]);
        match back {
            StoredSpec::Copy {
                source,
                dest,
                items,
                mode,
                relay_dir,
            } => {
                assert!(matches!(source, StoredSource::Remote { ref url } if url == "quark://alice"));
                assert!(matches!(dest, StoredDest::Remote { ref url, ref dir } if url == "baidu://bob" && dir == "/云上时光/dir"));
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].name, "照片");
                assert_eq!(mode, CopyMode::Cut);
                assert_eq!(relay_dir, "C:/tmp/relay");
            }
            other => panic!("不应变成其它形态：{other:?}"),
        }
        // 同空间源=目标时 url 去重
        let same = StoredSpec::Copy {
            source: StoredSource::Remote {
                url: "quark://alice".to_string(),
            },
            dest: StoredDest::Remote {
                url: "quark://alice".to_string(),
                dir: "/云上时光".to_string(),
            },
            items: Vec::new(),
            mode: CopyMode::Copy,
            relay_dir: "C:/r".to_string(),
        };
        assert_eq!(same.remote_urls(), vec!["quark://alice"]);

        // 本机→本机 Copy 不依赖网盘；运行中的 Copy 参数能转成可持久化形式（含条目与 mode）
        let dir = temp_dir("copy-spec");
        let dest = dir.join("dst");
        std::fs::create_dir_all(&dest).unwrap();
        let expected_key = dir.join("src/item").to_string_lossy().into_owned();
        let expected_dest = dest.to_string_lossy().into_owned();
        let spec = RelaySpec {
            source: RelaySource::Local,
            dest: RelayDest::Local { dir: dest.clone() },
            items: vec![RelayItem {
                key: expected_key.clone(),
                name: "item.txt".to_string(),
                size: 12,
                is_dir: false,
            }],
            mode: CopyMode::Copy,
            relay_dir: dir.join("relay"),
            root: RootKey::from_bytes([5u8; 32]),
        };
        let kind = JobKind::Copy {
            spec: Arc::new(spec),
        };
        let mapped = stored_spec_of(Some(&JobSpec::Ready(Arc::new(kind)))).expect("Copy 应能持久化");
        assert!(mapped.remote_urls().is_empty());
        match mapped {
            StoredSpec::Copy {
                source,
                dest: StoredDest::Local { dir },
                items,
                mode,
                ..
            } => {
                assert!(matches!(source, StoredSource::Local));
                assert_eq!(dir, expected_dest);
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].key, expected_key);
                assert_eq!(items[0].name, "item.txt");
                assert_eq!(mode, CopyMode::Copy);
            }
            other => panic!("不应变成其它形态：{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Copy 跨重启续传：检查点里已完成（finished）的顶层条目跳过，只搬运未完成条目；
    /// 全部已完成时补做剪切来源清理并按成功结束。
    #[test]
    fn copy_resume_skips_finished_items_and_cleans_cut_source() {
        use crate::copy::{CopyMode, RelayDest, RelayItem, RelaySource, RelaySpec};
        let base = temp_dir("copy-resume");
        let input = base.join("input");
        std::fs::create_dir_all(input.join("一")).unwrap();
        std::fs::create_dir_all(input.join("二")).unwrap();
        std::fs::write(input.join("一/a.txt"), b"first-item").unwrap();
        std::fs::write(input.join("二/b.txt"), b"second-item").unwrap();
        let key = RootKey::from_bytes([41u8; 32]);
        let opts = EncryptOptions {
            chunk_size: DEFAULT_CHUNK_SIZE,
        };
        let src = base.join("src");
        run_encrypt(
            &[input.join("一"), input.join("二")],
            &Destination::Local(src.clone()),
            &key,
            &opts,
            0,
            &Progress::new(),
            &Checkpoint::new(),
        )
        .unwrap();
        let src_idx = index::load_local(&src, &key).unwrap();
        assert_eq!(src_idx.entries.len(), 2);
        let items: Vec<RelayItem> = src_idx
            .entries
            .iter()
            .map(|e| RelayItem {
                key: e.local_key(&src).to_string_lossy().into_owned(),
                name: e.name.clone(),
                size: 0,
                is_dir: e.is_dir(),
            })
            .collect();
        let dest = base.join("dst");
        std::fs::create_dir_all(&dest).unwrap();
        // 第一次运行只搬第一个条目（模拟上一轮已完成「一」）
        let ckpt = Checkpoint::new();
        let spec1 = RelaySpec {
            source: RelaySource::Local,
            dest: RelayDest::Local { dir: dest.clone() },
            items: vec![items[0].clone()],
            mode: CopyMode::Copy,
            relay_dir: base.join("relay"),
            root: key.duplicate(),
        };
        crate::copy::run_relay_copy(&spec1, &Progress::new(), &ckpt).unwrap();
        assert!(ckpt.has_finished(&items[0].key), "完成的顶层条目应记录到检查点");
        assert_eq!(index::load_local(&dest, &key).unwrap().entries.len(), 1);

        // 第二次运行（重启续传）：两个条目都传，但已完成的第一项被跳过，只补第二项
        let spec2 = RelaySpec {
            source: RelaySource::Local,
            dest: RelayDest::Local { dir: dest.clone() },
            items: items.clone(),
            mode: CopyMode::Copy,
            relay_dir: base.join("relay"),
            root: key.duplicate(),
        };
        let summary = crate::copy::run_relay_copy(&spec2, &Progress::new(), &ckpt).unwrap();
        assert_eq!(summary, "已复制 1 个文件");
        assert!(ckpt.has_finished(&items[1].key));
        let dst_idx = index::load_local(&dest, &key).unwrap();
        let mut names: Vec<String> = dst_idx.entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["一".to_string(), "二".to_string()], "已完成项不应重复复制产生（2）");
        assert_eq!(index::load_local(&src, &key).unwrap().entries.len(), 2, "复制模式源保持不动");

        // 全部已完成但剪切来源仍在（目标已提交后、删源前被中断）：续传只补删来源并成功结束
        let ckpt_cut = Checkpoint::new();
        ckpt_cut.finish(&items[0].key);
        let dest_cut = base.join("dst-cut");
        std::fs::create_dir_all(&dest_cut).unwrap();
        let spec_cut = RelaySpec {
            source: RelaySource::Local,
            dest: RelayDest::Local { dir: dest_cut.clone() },
            items: vec![items[0].clone()],
            mode: CopyMode::Cut,
            relay_dir: base.join("relay"),
            root: key.duplicate(),
        };
        let summary_cut = crate::copy::run_relay_copy(&spec_cut, &Progress::new(), &ckpt_cut).unwrap();
        assert!(summary_cut.contains("此前已全部完成"), "{summary_cut}");
        let after_src = index::load_local(&src, &key).unwrap();
        assert_eq!(after_src.entries.len(), 1, "已完成的剪切来源应被补删");
        assert_eq!(after_src.entries[0].name, "二");
        assert!(index::load_local(&dest_cut, &key).unwrap().entries.is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }
}
