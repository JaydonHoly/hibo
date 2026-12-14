//! 后台 job 集成测试：状态、分页、取消、并发上限、对账。

use agent_core::ToolErrorCode;
use agent_tools::{JobLimits, JobManager, JobSpec};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

fn root(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("agent-jobs-api-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn limits(concurrency: usize, log_bytes: u64) -> JobLimits {
    JobLimits {
        concurrency,
        per_session: 8,
        log_bytes,
        ttl_default: Duration::from_secs(30),
        ttl_max: Duration::from_secs(60),
    }
}

fn spec(command: &str) -> JobSpec {
    JobSpec {
        command: command.to_owned(),
        cwd: std::env::temp_dir(),
        turn: "t1".to_owned(),
        session: "s1".to_owned(),
        step: 0,
        call_id: "c1".to_owned(),
        ttl_s: 30,
        created_ms: 0,
    }
}

fn long_command() -> &'static str {
    if cfg!(windows) {
        "ping -n 30 127.0.0.1"
    } else {
        "sleep 30"
    }
}

async fn wait_terminal(jobs: &JobManager, id: &str) -> Value {
    for _ in 0..100 {
        let output = jobs.output(id, 0, 1024).unwrap();
        if output["state"] != "running" {
            return output;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("job {id} did not reach a terminal state");
}

#[tokio::test]
async fn background_job_reaches_terminal_state_with_output() {
    let root = root("roundtrip");
    let jobs = JobManager::new(root.join("jobs"), limits(2, 1024 * 1024)).unwrap();

    let handle = jobs.submit("job1", spec("echo bg-ok")).unwrap();
    assert_eq!(handle["state"], "running");
    let output = wait_terminal(&jobs, "job1").await;
    assert_eq!(output["state"], "succeeded");
    assert_eq!(output["exit_code"], 0);
    assert!(output["chunk"].as_str().unwrap().contains("bg-ok"));
    jobs.shutdown().await;
}

#[tokio::test]
async fn repeated_submit_reuses_the_same_job() {
    let root = root("idempotent");
    let jobs = JobManager::new(root.join("jobs"), limits(2, 1024)).unwrap();

    let first = jobs.submit("same", spec("echo one")).unwrap();
    let second = jobs.submit("same", spec("echo one")).unwrap();
    assert_eq!(first["job_id"], second["job_id"]);

    let dirs = std::fs::read_dir(root.join("jobs")).unwrap().count();
    assert_eq!(dirs, 1);
    jobs.shutdown().await;
}

#[tokio::test]
async fn concurrency_limit_rejects_with_busy() {
    let root = root("busy");
    let jobs = JobManager::new(root.join("jobs"), limits(1, 1024)).unwrap();

    jobs.submit("long", spec(long_command())).unwrap();
    let error = jobs.submit("second", spec("echo x")).unwrap_err();
    assert_eq!(error.code, ToolErrorCode::Busy);

    jobs.shutdown().await;
}

#[tokio::test]
async fn per_session_limit_rejects_with_busy() {
    let root = root("per-session");
    let jobs = JobManager::new(
        root.join("jobs"),
        JobLimits {
            concurrency: 8,
            per_session: 1,
            log_bytes: 1024,
            ttl_default: Duration::from_secs(30),
            ttl_max: Duration::from_secs(60),
        },
    )
    .unwrap();

    let mut first = spec(long_command());
    first.session = "s1".to_owned();
    jobs.submit("s1-job", first).unwrap();

    let mut second = spec("echo x");
    second.session = "s1".to_owned();
    let error = jobs.submit("s1-second", second).unwrap_err();
    assert_eq!(error.code, ToolErrorCode::Busy);

    let mut other = spec("echo x");
    other.session = "s2".to_owned();
    assert!(jobs.submit("s2-job", other).is_ok());

    jobs.shutdown().await;
}

#[tokio::test]
async fn cancel_kills_the_job() {
    let root = root("cancel");
    let jobs = JobManager::new(root.join("jobs"), limits(2, 1024)).unwrap();

    jobs.submit("long", spec(long_command())).unwrap();
    jobs.cancel("long").unwrap();
    let output = wait_terminal(&jobs, "long").await;
    assert_eq!(output["state"], "cancelled");
    jobs.shutdown().await;
}

#[tokio::test]
async fn output_is_paged_and_capped() {
    let root = root("paging");
    let jobs = JobManager::new(root.join("jobs"), limits(2, 16)).unwrap();

    let command = if cfg!(windows) {
        "echo aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    } else {
        "printf 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"
    };
    jobs.submit("page", spec(command)).unwrap();
    let first = wait_terminal(&jobs, "page").await;
    let first_len = first["chunk"].as_str().unwrap().len();
    assert!(first_len <= 16);
    assert_eq!(first["next_offset"], first_len as u64);
    assert_eq!(first["truncated"], true);

    let second = jobs.output("page", first_len as u64, 16).unwrap();
    assert_eq!(second["offset"], first_len as u64);
    jobs.shutdown().await;
}

#[tokio::test]
async fn startup_marks_unfinished_jobs_as_lost() {
    let root = root("reconcile");
    let jobs_root = root.join("jobs");
    let dir = jobs_root.join("stale");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("events.jsonl"),
        "{\"type\":\"running\",\"pid\":1,\"at_ms\":0}\n",
    )
    .unwrap();

    let jobs = JobManager::new(&jobs_root, limits(1, 1024)).unwrap();
    let output = jobs.output("stale", 0, 16).unwrap();
    assert_eq!(output["state"], "lost");
    jobs.shutdown().await;
}

#[tokio::test]
async fn shutdown_cancels_running_jobs() {
    let root = root("shutdown");
    let jobs = JobManager::new(root.join("jobs"), limits(2, 1024)).unwrap();

    jobs.submit("long", spec(long_command())).unwrap();
    jobs.shutdown().await;
    let output = jobs.output("long", 0, 16).unwrap();
    assert_eq!(output["state"], "cancelled");
}
