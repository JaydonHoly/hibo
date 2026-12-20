//! 子进程原语：启动、并发采集输出、杀进程树。
//!
//! 前台调用与后台 job 共用 [`spawn`] 和 [`capture`]。
//! 输出边读边写文件，超过上限后继续排空但不写，避免子进程被管道阻塞。

use agent_core::{ToolOutput, ToolOutputStream};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// 子进程退出后，等待输出管道排空的宽限。
const DRAIN_GRACE: Duration = Duration::from_millis(500);

const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// 平台 shell。命令串原样交给它，行为和终端一致。
pub fn shell_argv(command: &str) -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        let program = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_owned());
        (program, vec!["/C".to_owned(), command.to_owned()])
    }
    #[cfg(not(windows))]
    {
        let program = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned());
        (program, vec!["-c".to_owned(), command.to_owned()])
    }
}

/// 启动子进程。stdin 为空，stdout/stderr 走管道，独立进程组。
pub fn spawn(program: &str, args: &[String], cwd: &Path) -> std::io::Result<Child> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);

    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(CREATE_NEW_PROCESS_GROUP);

    command.spawn()
}

/// 采集结果。
pub struct Capture {
    pub status: CaptureStatus,
    pub exit_code: Option<i32>,
    pub total_bytes: u64,
    pub truncated: bool,
    pub duration: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureStatus {
    Exited,
    TimedOut,
    Cancelled,
}

/// 读取子进程输出，写入 `log`，直到退出、超时或取消。
///
/// 提供 `output` 时，边读边发送 stdout/stderr 的实时增量。
/// 只发送实际写入 `log` 的字节；超过 `limit` 的输出继续排空但不写入也不发送。
/// 后置：返回时直接子进程已退出，进程树在超时或取消时被杀。
pub async fn capture(
    mut child: Child,
    log: &Path,
    limit: u64,
    timeout: Duration,
    cancel: &CancellationToken,
    output: Option<ToolOutput>,
) -> std::io::Result<Capture> {
    let pid = child.id();
    #[cfg(windows)]
    let job = match crate::winjob::JobObject::new() {
        Ok(job) if job.assign(&child).is_ok() => Some(job),
        _ => None,
    };
    let mut guard = KillGuard {
        pid,
        armed: pid.is_some(),
        #[cfg(windows)]
        job,
    };

    let file = tokio::fs::File::create(log).await?;
    let writer = Arc::new(Mutex::new(LogWriter::new(file, limit)));

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("child stdout is not piped"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("child stderr is not piped"))?;

    let out_task = tokio::spawn(pump(
        stdout,
        writer.clone(),
        ToolOutputStream::Stdout,
        output.clone(),
    ));
    let err_task = tokio::spawn(pump(
        stderr,
        writer.clone(),
        ToolOutputStream::Stderr,
        output,
    ));
    let started = Instant::now();

    let stop = tokio::select! {
        biased;
        _ = cancel.cancelled() => Stop::Cancelled,
        _ = tokio::time::sleep(timeout) => Stop::TimedOut,
        status = child.wait() => Stop::Exited(status?),
    };

    let status = match stop {
        Stop::Exited(status) => {
            guard.armed = false;
            status
        }
        Stop::Cancelled | Stop::TimedOut => {
            #[cfg(windows)]
            if !guard.kill() {
                kill_tree(guard.pid).await;
            }
            #[cfg(unix)]
            kill_tree(guard.pid).await;
            guard.armed = false;
            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
            let status = if matches!(stop, Stop::Cancelled) {
                CaptureStatus::Cancelled
            } else {
                CaptureStatus::TimedOut
            };
            return finish(writer, out_task, err_task, status, None, started).await;
        }
    };

    finish(
        writer,
        out_task,
        err_task,
        CaptureStatus::Exited,
        status.code(),
        started,
    )
    .await
}

enum Stop {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
}

async fn finish(
    writer: Arc<Mutex<LogWriter>>,
    out_task: tokio::task::JoinHandle<()>,
    err_task: tokio::task::JoinHandle<()>,
    status: CaptureStatus,
    exit_code: Option<i32>,
    started: Instant,
) -> std::io::Result<Capture> {
    for mut task in [out_task, err_task] {
        if tokio::time::timeout(DRAIN_GRACE, &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
        }
    }
    {
        let mut writer = writer.lock().await;
        writer.flush().await?;
    }
    let writer = writer.lock().await;
    Ok(Capture {
        status,
        exit_code,
        total_bytes: writer.total,
        truncated: writer.total > writer.limit,
        duration: started.elapsed(),
    })
}

struct LogWriter {
    file: tokio::fs::File,
    written: u64,
    total: u64,
    limit: u64,
}

impl LogWriter {
    fn new(file: tokio::fs::File, limit: u64) -> Self {
        Self {
            file,
            written: 0,
            total: 0,
            limit,
        }
    }

    /// 追加到日志，返回实际写入的字节数。超过上限的字节被丢弃。
    async fn push(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.total = self.total.saturating_add(bytes.len() as u64);
        let mut written = 0;
        if self.written < self.limit {
            let room = (self.limit - self.written) as usize;
            let take = room.min(bytes.len());
            self.file.write_all(&bytes[..take]).await?;
            self.written += take as u64;
            written = take;
        }
        Ok(written)
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush().await
    }
}

async fn pump<R: AsyncRead + Unpin>(
    mut reader: R,
    writer: Arc<Mutex<LogWriter>>,
    stream: ToolOutputStream,
    output: Option<ToolOutput>,
) {
    let mut buffer = [0u8; 16 * 1024];
    let mut decoder = Utf8Decoder::default();
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let mut guard = writer.lock().await;
                let written = match guard.push(&buffer[..read]).await {
                    Ok(written) => written,
                    Err(_) => break,
                };
                if written > 0 {
                    if let Some(output) = &output {
                        let text = decoder.push(&buffer[..written]);
                        output.emit(stream, &text);
                    }
                }
            }
        }
    }
    if let Some(output) = &output {
        let tail = decoder.finish();
        if !tail.is_empty() {
            output.emit(stream, &tail);
        }
    }
}

/// 按 UTF-8 增量解码，跨块保留未完成的多字节序列。非法字节替换为 U+FFFD。
#[derive(Default)]
struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => {
                    text.push_str(valid);
                    self.pending.clear();
                    break;
                }
                Err(error) => {
                    let valid_up_to = error.valid_up_to();
                    if valid_up_to > 0 {
                        text.push_str(
                            std::str::from_utf8(&self.pending[..valid_up_to])
                                .expect("validated prefix"),
                        );
                    }
                    match error.error_len() {
                        Some(invalid_len) => {
                            text.push('\u{FFFD}');
                            let consumed = valid_up_to + invalid_len;
                            self.pending.drain(..consumed);
                            if self.pending.is_empty() {
                                break;
                            }
                        }
                        None => {
                            if valid_up_to > 0 {
                                self.pending.drain(..valid_up_to);
                            }
                            break;
                        }
                    }
                }
            }
        }
        text
    }

    fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        text
    }
}

/// 杀进程树。超时或取消时使用。
pub async fn kill_tree(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(unix)]
    {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGTERM);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
}

/// 采集 future 被 drop 时兜底杀树，避免 executor 提前放弃后留下进程。
struct KillGuard {
    pid: Option<u32>,
    armed: bool,
    #[cfg(windows)]
    job: Option<crate::winjob::JobObject>,
}

impl KillGuard {
    /// 立即杀掉整棵树。Windows 走 Job Object，其他平台走进程组。
    /// 返回是否由 Job Object 处理。
    fn kill(&mut self) -> bool {
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            // 关闭句柄触发 KILL_ON_JOB_CLOSE，内核终止整棵树。
            drop(job);
            self.armed = false;
            return true;
        }
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            self.armed = false;
            return true;
        }
        false
    }
}

impl Drop for KillGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        #[cfg(windows)]
        if self.job.is_none() {
            // Windows 没有信号，Job Object 不可用时用 taskkill 同步兜底。
            if let Some(pid) = self.pid {
                let _ = std::process::Command::new("taskkill")
                    .args(["/T", "/F", "/PID", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            self.armed = false;
            return;
        }
        let _ = self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn dir(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("agent-tools-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[cfg(windows)]
    fn process_alive(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
        use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};
        unsafe {
            let handle = OpenProcess(SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return false;
            }
            let wait = WaitForSingleObject(handle, 0);
            CloseHandle(handle);
            wait == WAIT_TIMEOUT
        }
    }

    #[cfg(unix)]
    fn process_alive(pid: u32) -> bool {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    #[tokio::test]
    async fn captures_output_and_exit_code() {
        let root = dir("capture");
        let log = root.join("out.log");
        let command = if cfg!(windows) {
            "echo hello-capture & exit 7"
        } else {
            "echo hello-capture; exit 7"
        };
        let (program, args) = shell_argv(command);
        let child = spawn(&program, &args, &root).unwrap();
        let capture = capture(
            child,
            &log,
            1024,
            Duration::from_secs(5),
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(capture.status, CaptureStatus::Exited);
        assert_eq!(capture.exit_code, Some(7));
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("hello-capture"), "{text:?}");
    }

    #[tokio::test]
    async fn timeout_kills_the_child() {
        let root = dir("timeout");
        let log = root.join("out.log");
        let command = if cfg!(windows) {
            "ping -n 30 127.0.0.1"
        } else {
            "sleep 30"
        };
        let (program, args) = shell_argv(command);
        let child = spawn(&program, &args, &root).unwrap();
        let started = Instant::now();
        let capture = capture(
            child,
            &log,
            1024,
            Duration::from_millis(100),
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(capture.status, CaptureStatus::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn capture_setup_failure_kills_the_spawned_child() {
        let root = dir("setup-failure");
        let blocked_log = root.join("blocked-log");
        std::fs::create_dir_all(&blocked_log).unwrap();
        let command = if cfg!(windows) {
            "ping -n 30 127.0.0.1"
        } else {
            "sleep 30"
        };
        let (program, args) = shell_argv(command);
        let child = spawn(&program, &args, &root).unwrap();
        let pid = child.id().unwrap();
        let error = capture(
            child,
            &blocked_log,
            1024,
            Duration::from_secs(5),
            &CancellationToken::new(),
            None,
        )
        .await;
        assert!(error.is_err());

        for _ in 0..20 {
            if !process_alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("capture setup failure left child process {pid} running");
    }
}
