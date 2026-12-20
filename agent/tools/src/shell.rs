//! `shell` 与后台 job 控制工具。

use crate::args;
use crate::artifacts::{self, Artifacts};
use crate::jobs::{JobManager, JobSpec, OUTPUT_CHUNK};
use crate::process::{capture, shell_argv, spawn};
use agent_core::{resolve_path, ExecClass, Tool, ToolCtx, ToolError};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const FOREGROUND_LOG_BYTES: u64 = 8 * 1024 * 1024;
const PREVIEW_BYTES: usize = 4 * 1024;

pub struct Shell {
    artifacts: Arc<Artifacts>,
    jobs: Arc<JobManager>,
}

impl Shell {
    pub fn new(artifacts: Arc<Artifacts>, jobs: Arc<JobManager>) -> Self {
        Self { artifacts, jobs }
    }
}

#[async_trait]
impl Tool for Shell {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Run a command in the platform shell. Commands execute for real. \
         Use background true for long jobs; they keep running after the turn ends, until the app exits."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Command line passed to the platform shell." },
                "cwd": { "type": "string", "description": "Working directory; relative paths use the session directory." },
                "background": { "type": "boolean", "description": "Return a job handle immediately." },
                "ttl_s": { "type": "integer", "minimum": 1, "maximum": 28800, "description": "Background only. Defaults to one hour." }
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Heavy
    }

    async fn call(&self, ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError> {
        let args = args::object(args)?;
        args::reject_unknown(args, &["command", "cwd", "background", "ttl_s"])?;
        let command = args::required_str(args, "command")?;
        if command.trim().is_empty() {
            return Err(ToolError::invalid_args("command must not be empty"));
        }
        let cwd = match args::optional_str(args, "cwd")? {
            Some(path) => resolve_path(ctx.workspace, path),
            None => ctx.workspace.to_path_buf(),
        };
        if !cwd.is_dir() {
            return Err(ToolError::not_found(format!(
                "working directory does not exist: {}",
                cwd.display()
            )));
        }

        if args::optional_bool(args, "background", false)? {
            let limits = self.jobs.limits();
            let ttl = args::optional_u64(
                args,
                "ttl_s",
                limits.ttl_default.as_secs(),
                1,
                limits.ttl_max.as_secs(),
            )?;
            let spec = JobSpec {
                command: command.to_owned(),
                cwd,
                turn: ctx.turn.to_owned(),
                session: ctx.session.to_owned(),
                step: ctx.step,
                call_id: ctx.call_id.to_owned(),
                ttl_s: ttl,
                created_ms: now_ms(),
            };
            return self.jobs.submit(&ctx.idem_key(), spec);
        }

        if args.get("ttl_s").is_some() {
            return Err(ToolError::invalid_args(
                "ttl_s only applies to background jobs",
            ));
        }

        let timeout = ctx.call_timeout.min(ctx.remaining());
        if timeout.is_zero() {
            return Err(ToolError::timeout("batch budget is exhausted"));
        }

        let log = self.artifacts.reserve(&ctx.idem_key());
        let (program, argv) = shell_argv(command);
        let child = spawn(&program, &argv, &cwd)
            .map_err(|error| ToolError::io(format!("failed to start {program}: {error}")))?;
        let capture = capture(
            child,
            &log,
            FOREGROUND_LOG_BYTES,
            timeout,
            ctx.cancel,
            ctx.output_handle(),
        )
        .await
        .map_err(|error| ToolError::io(format!("failed to capture output: {error}")))?;
        let (preview, total) = artifacts::preview(&log, PREVIEW_BYTES)
            .await
            .map_err(|error| ToolError::io(format!("failed to read output: {error}")))?;

        Ok(json!({
            "status": match capture.status {
                crate::process::CaptureStatus::Exited => "exited",
                crate::process::CaptureStatus::TimedOut => "timeout",
                crate::process::CaptureStatus::Cancelled => "cancelled",
            },
            "exit_code": capture.exit_code,
            "duration_ms": capture.duration.as_millis() as u64,
            "output": {
                "path": log.display().to_string(),
                "bytes": capture.total_bytes.max(total),
                "truncated": capture.truncated,
                "preview": preview
            }
        }))
    }
}

pub struct JobOutput {
    jobs: Arc<JobManager>,
}

impl JobOutput {
    pub fn new(jobs: Arc<JobManager>) -> Self {
        Self { jobs }
    }
}

#[async_trait]
impl Tool for JobOutput {
    fn name(&self) -> &str {
        "job_output"
    }

    fn description(&self) -> &str {
        "Read the status and output of a background job. Page with offset and limit."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "job_id": { "type": "string" },
                "offset": { "type": "integer", "minimum": 0 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 49152 }
            },
            "required": ["job_id"],
            "additionalProperties": false
        })
    }

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, _ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError> {
        let args = args::object(args)?;
        args::reject_unknown(args, &["job_id", "offset", "limit"])?;
        let job_id = args::required_str(args, "job_id")?;
        let offset = args::optional_u64(args, "offset", 0, 0, u64::MAX)?;
        let limit = args::optional_u64(args, "limit", OUTPUT_CHUNK, 1, 49152)?;
        self.jobs.output(job_id, offset, limit)
    }
}

pub struct JobCancel {
    jobs: Arc<JobManager>,
}

impl JobCancel {
    pub fn new(jobs: Arc<JobManager>) -> Self {
        Self { jobs }
    }
}

#[async_trait]
impl Tool for JobCancel {
    fn name(&self) -> &str {
        "job_cancel"
    }

    fn description(&self) -> &str {
        "Cancel a background job and kill its process tree."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "job_id": { "type": "string" }
            },
            "required": ["job_id"],
            "additionalProperties": false
        })
    }

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, _ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError> {
        let args = args::object(args)?;
        args::reject_unknown(args, &["job_id"])?;
        self.jobs.cancel(args::required_str(args, "job_id")?)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}
