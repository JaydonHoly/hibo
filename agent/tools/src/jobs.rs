//! 后台 job：进程内 manager + 独立子进程。
//!
//! 所有权在 app 进程：turn 结束 job 继续，app 退出 job 结束。
//! 一个 job 一个目录，目录名由幂等键算出。状态只追加，终态只写一次。

use crate::ids::sanitize_id;
use crate::process::{capture, shell_argv, spawn, CaptureStatus};
use agent_core::ToolError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
use crate::winjob;

const DEFAULT_TTL: Duration = Duration::from_secs(60 * 60);
const MAX_TTL: Duration = Duration::from_secs(8 * 60 * 60);
const JOB_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const DEFAULT_LOG_BYTES: u64 = 32 * 1024 * 1024;
const DEFAULT_CONCURRENCY: usize = 16;
const DEFAULT_PER_SESSION: usize = 8;
const MAX_CHUNK: u64 = 48 * 1024;
const DEFAULT_CHUNK: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct JobLimits {
    pub concurrency: usize,
    pub per_session: usize,
    pub log_bytes: u64,
    pub ttl_default: Duration,
    pub ttl_max: Duration,
}

impl Default for JobLimits {
    fn default() -> Self {
        Self {
            concurrency: DEFAULT_CONCURRENCY,
            per_session: DEFAULT_PER_SESSION,
            log_bytes: DEFAULT_LOG_BYTES,
            ttl_default: DEFAULT_TTL,
            ttl_max: MAX_TTL,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobSpec {
    pub command: String,
    pub cwd: PathBuf,
    pub turn: String,
    pub session: String,
    pub step: u32,
    pub call_id: String,
    pub ttl_s: u64,
    pub created_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Running,
    Succeeded,
    Failed,
    Timeout,
    Cancelled,
    Lost,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::Lost => "lost",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }

    fn parse(value: &str) -> Self {
        match value {
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "timeout" => Self::Timeout,
            "cancelled" => Self::Cancelled,
            _ => Self::Lost,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum JobEvent {
    Running {
        pid: u32,
        at_ms: u64,
    },
    Finished {
        state: String,
        exit_code: Option<i32>,
        at_ms: u64,
    },
}

struct RunningJob {
    token: CancellationToken,
    session: String,
}

pub struct JobManager {
    root: PathBuf,
    limits: JobLimits,
    permits: Arc<Semaphore>,
    running: Arc<Mutex<HashMap<String, RunningJob>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    #[cfg(windows)]
    job: Option<Arc<winjob::JobObject>>,
}

impl JobManager {
    pub fn new(root: impl Into<PathBuf>, limits: JobLimits) -> std::io::Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        #[cfg(windows)]
        let job = winjob::JobObject::new().ok().map(Arc::new);
        let manager = Self {
            root,
            limits,
            permits: Arc::new(Semaphore::new(limits.concurrency)),
            running: Arc::new(Mutex::new(HashMap::new())),
            tasks: Mutex::new(Vec::new()),
            #[cfg(windows)]
            job,
        };
        manager.reconcile();
        let _ = manager.cleanup(JOB_TTL);
        Ok(manager)
    }

    pub fn limits(&self) -> JobLimits {
        self.limits
    }

    /// 提交后台命令。同一幂等键只产生一个 job。
    pub fn submit(&self, idem_key: &str, spec: JobSpec) -> Result<Value, ToolError> {
        let id = sanitize_id(idem_key);
        let dir = self.root.join(&id);

        let mut running = self.running.lock().unwrap();
        if running.contains_key(&id) {
            return Ok(json!({ "job_id": id, "state": "running" }));
        }
        if let Some((state, exit_code)) = read_state(&dir) {
            if state.is_terminal() {
                return Ok(handle(&id, state, exit_code));
            }
            finish(&dir, JobState::Lost, None);
            return Ok(handle(&id, JobState::Lost, None));
        }

        let active_for_session = running
            .values()
            .filter(|job| job.session == spec.session)
            .count();
        if active_for_session >= self.limits.per_session {
            return Err(ToolError::busy(format!(
                "session {} already has {} background jobs (limit {}); cancel one first",
                spec.session, active_for_session, self.limits.per_session
            )));
        }

        let permit = self.permits.clone().try_acquire_owned().map_err(|_| {
            ToolError::busy(format!(
                "too many background jobs (limit {}); cancel one or run it in the foreground",
                self.limits.concurrency
            ))
        })?;

        std::fs::create_dir_all(&dir).map_err(|error| ToolError::io(error.to_string()))?;
        let text =
            serde_json::to_vec_pretty(&spec).map_err(|error| ToolError::io(error.to_string()))?;
        std::fs::write(dir.join("spec.json"), text)
            .map_err(|error| ToolError::io(error.to_string()))?;

        let token = CancellationToken::new();
        running.insert(
            id.clone(),
            RunningJob {
                token: token.clone(),
                session: spec.session.clone(),
            },
        );
        drop(running);

        let root = self.root.clone();
        let limits = self.limits;
        let running_map = self.running.clone();
        let task_id = id.clone();
        #[cfg(windows)]
        let job = self.job.clone();
        let handle = tokio::spawn(async move {
            run_job(
                root,
                limits,
                task_id,
                spec,
                token,
                permit,
                running_map,
                #[cfg(windows)]
                job,
            )
            .await;
        });
        self.tasks.lock().unwrap().push(handle);
        Ok(json!({ "job_id": id, "state": "running" }))
    }

    /// 读取一段输出与当前状态。终态时标记已读，供唤醒判断使用。
    pub fn output(&self, id: &str, offset: u64, limit: u64) -> Result<Value, ToolError> {
        let id = sanitize_id(id);
        let dir = self.root.join(&id);
        let (state, exit_code) = match read_state(&dir) {
            Some(found) => found,
            // 刚提交、task 还没写 running 事件时，目录里只有 spec。
            None if dir.join("spec.json").exists() => (JobState::Running, None),
            None => return Err(ToolError::not_found(format!("job not found: {id}"))),
        };
        let log = dir.join("log");
        let size = std::fs::metadata(&log).map(|meta| meta.len()).unwrap_or(0);
        let offset = offset.min(size);
        let take = limit.min(MAX_CHUNK).min(size - offset);

        let mut chunk = Vec::new();
        if take > 0 {
            let mut file =
                std::fs::File::open(&log).map_err(|error| ToolError::io(error.to_string()))?;
            file.seek(SeekFrom::Start(offset))
                .map_err(|error| ToolError::io(error.to_string()))?;
            chunk.resize(take as usize, 0);
            file.read_exact(&mut chunk)
                .map_err(|error| ToolError::io(error.to_string()))?;
        }
        if state.is_terminal() {
            let _ = std::fs::write(dir.join("notified"), b"1");
        }

        Ok(json!({
            "job_id": id,
            "state": state.as_str(),
            "exit_code": exit_code,
            "offset": offset,
            "next_offset": offset + take,
            "eof": offset + take >= size,
            "chunk": String::from_utf8_lossy(&chunk),
            "truncated": size >= self.limits.log_bytes
        }))
    }

    /// 取消一个运行中的 job。已经结束时返回当前状态。
    pub fn cancel(&self, id: &str) -> Result<Value, ToolError> {
        let id = sanitize_id(id);
        if let Some(job) = self.running.lock().unwrap().get(&id) {
            job.token.cancel();
            return Ok(json!({ "job_id": id, "state": "cancelling" }));
        }
        let dir = self.root.join(&id);
        let (state, exit_code) =
            read_state(&dir).ok_or_else(|| ToolError::not_found(format!("job not found: {id}")))?;
        Ok(handle(&id, state, exit_code))
    }

    /// 取消全部 job 并等待它们收尾。应用退出前调用。
    pub async fn shutdown(&self) {
        let tokens: Vec<CancellationToken> = self
            .running
            .lock()
            .unwrap()
            .values()
            .map(|job| job.token.clone())
            .collect();
        for token in tokens {
            token.cancel();
        }
        let handles: Vec<JoinHandle<()>> = self.tasks.lock().unwrap().drain(..).collect();
        let deadline = Instant::now() + Duration::from_secs(2);
        for handle in handles {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let _ = tokio::time::timeout(left, handle).await;
        }
    }

    /// 清理超过保留期的终态 job。启动时与周期任务都调用。
    pub fn cleanup_expired(&self) -> std::io::Result<usize> {
        self.cleanup(JOB_TTL)
    }

    /// 启动对账：上次进程留下的非终态 job 标 `lost`。
    fn reconcile(&self) {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                continue;
            }
            let dir = entry.path();
            match read_state(&dir) {
                Some((state, _)) if state.is_terminal() => {}
                _ => finish(&dir, JobState::Lost, None),
            }
        }
    }

    fn cleanup(&self, max_age: Duration) -> std::io::Result<usize> {
        let now = SystemTime::now();
        let mut removed = 0;
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let modified = match entry.metadata().and_then(|meta| meta.modified()) {
                Ok(modified) => modified,
                Err(_) => continue,
            };
            if now
                .duration_since(modified)
                .map(|age| age > max_age)
                .unwrap_or(false)
                && read_state(&entry.path())
                    .map(|(state, _)| state.is_terminal())
                    .unwrap_or(false)
            {
                if std::fs::remove_dir_all(entry.path()).is_ok() {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }
}

impl Drop for JobManager {
    fn drop(&mut self) {
        for job in self.running.lock().unwrap().values() {
            job.token.cancel();
        }
    }
}

async fn run_job(
    root: PathBuf,
    limits: JobLimits,
    id: String,
    spec: JobSpec,
    token: CancellationToken,
    _permit: tokio::sync::OwnedSemaphorePermit,
    running: Arc<Mutex<HashMap<String, RunningJob>>>,
    #[cfg(windows)] job: Option<Arc<winjob::JobObject>>,
) {
    let dir = root.join(&id);
    let log = dir.join("log");

    let (program, argv) = shell_argv(&spec.command);
    let child = match spawn(&program, &argv, &spec.cwd) {
        Ok(child) => child,
        Err(error) => {
            finish_message(&dir, JobState::Failed, None, Some(error.to_string()));
            running.lock().unwrap().remove(&id);
            return;
        }
    };

    #[cfg(windows)]
    if let Some(job) = &job {
        let _ = job.assign(&child);
    }

    if let Some(pid) = child.id() {
        append_event(
            &dir,
            &JobEvent::Running {
                pid,
                at_ms: now_ms(),
            },
        );
    }

    let ttl = Duration::from_secs(spec.ttl_s)
        .min(limits.ttl_max)
        .max(Duration::from_secs(1));
    match capture(child, &log, limits.log_bytes, ttl, &token, None).await {
        Ok(capture) => {
            let state = match capture.status {
                CaptureStatus::Exited if capture.exit_code == Some(0) => JobState::Succeeded,
                CaptureStatus::Exited => JobState::Failed,
                CaptureStatus::TimedOut => JobState::Timeout,
                CaptureStatus::Cancelled => JobState::Cancelled,
            };
            finish(&dir, state, capture.exit_code);
        }
        Err(error) => finish_message(&dir, JobState::Failed, None, Some(error.to_string())),
    }
    running.lock().unwrap().remove(&id);
}

fn handle(id: &str, state: JobState, exit_code: Option<i32>) -> Value {
    json!({
        "job_id": id,
        "state": state.as_str(),
        "exit_code": exit_code
    })
}

fn read_state(dir: &Path) -> Option<(JobState, Option<i32>)> {
    let text = std::fs::read_to_string(dir.join("events.jsonl")).ok()?;
    let mut state = None;
    let mut exit_code = None;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(event) = serde_json::from_str::<JobEvent>(line) else {
            continue;
        };
        match event {
            JobEvent::Running { .. } => state = Some(JobState::Running),
            JobEvent::Finished {
                state: finished,
                exit_code: code,
                ..
            } => {
                state = Some(JobState::parse(&finished));
                exit_code = code;
            }
        }
    }
    state.map(|state| (state, exit_code))
}

fn finish(dir: &Path, state: JobState, exit_code: Option<i32>) {
    finish_message(dir, state, exit_code, None);
}

fn finish_message(dir: &Path, state: JobState, exit_code: Option<i32>, message: Option<String>) {
    if read_state(dir)
        .map(|(state, _)| state.is_terminal())
        .unwrap_or(false)
    {
        return;
    }
    append_event(
        dir,
        &JobEvent::Finished {
            state: state.as_str().to_owned(),
            exit_code,
            at_ms: now_ms(),
        },
    );
    if let Some(message) = message {
        let _ = std::fs::write(dir.join("error"), message);
    }
    let _ = std::fs::write(
        dir.join("exit"),
        exit_code.map(|code| code.to_string()).unwrap_or_default(),
    );
}

fn append_event(dir: &Path, event: &JobEvent) {
    let Ok(line) = serde_json::to_string(event) else {
        return;
    };
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("events.jsonl"))
    else {
        return;
    };
    let _ = writeln!(file, "{line}");
    let _ = file.sync_data();
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 输出分页默认值，供工具层使用。
pub const OUTPUT_CHUNK: u64 = DEFAULT_CHUNK;
