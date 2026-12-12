use std::path::Path;
use std::process::Stdio;
use tokio::process::{Child, Command};

/// 启动子进程，把 stdout 与 stderr 追加到 `log`。
///
/// 子进程进入独立进程组，取消调用方不会连带杀掉它。进程退出不自动回收日志。
pub fn spawn_logged(
    program: &str,
    args: &[String],
    cwd: &Path,
    log: &Path,
) -> std::io::Result<Child> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?;

    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::from(file))
        .kill_on_drop(false);

    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x0000_0200);

    command.spawn()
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

    #[tokio::test]
    async fn logs_output_and_exit_code() {
        let root = dir("spawn");
        let log = root.join("job.log");
        let (program, args) = if cfg!(windows) {
            (
                "cmd",
                vec!["/C".to_owned(), "echo hello-job & exit 7".to_owned()],
            )
        } else {
            (
                "sh",
                vec!["-c".to_owned(), "echo hello-job; exit 7".to_owned()],
            )
        };

        let mut child = spawn_logged(program, &args, &root, &log).unwrap();
        let status = child.wait().await.unwrap();
        assert_eq!(status.code(), Some(7));
        tokio::time::sleep(Duration::from_millis(50)).await;

        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("hello-job"), "log was: {text:?}");
    }
}
