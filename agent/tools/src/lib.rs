//! 工具集合、进程执行与后台 job。
//!
//! 运行时不做权限审查：路径、命令都按给定值执行。执行层只保证时限、取消、
//! 进程树、原子写与有界输出。需要判断的事情由模型决定。
//!
//! 状态所有权：job 记录与 artifact 文件归本 crate；turn transcript 归 `agent-store`。

mod args;
mod artifacts;
mod files;
mod grep;
mod ids;
mod jobs;
mod process;
mod shell;

#[cfg(windows)]
mod winjob;

pub use artifacts::{Artifacts, ARTIFACT_TTL};
pub use files::{EditFile, ReadFile, WriteFile};
pub use grep::Grep;
pub use jobs::{JobLimits, JobManager, JobSpec, JobState};
pub use shell::{JobCancel, JobOutput, Shell};

use agent_core::{ExecClass, Tool, ToolAccess, ToolCall, ToolCtx, ToolError, ToolSpec, Toolbox};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// 观察里内联的工具输出上限。超过则落 artifact，只回引用与预览。
///
/// 按 JSON 序列化后的字节计算。换行和反斜杠会翻倍，所以留出高于单页 48 KiB 的余量。
const INLINE_OUTPUT_BYTES: usize = 128 * 1024;
const PREVIEW_BYTES: usize = 4 * 1024;
const CLEANUP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

struct OutputPolicy {
    artifacts: Arc<Artifacts>,
    inline_bytes: usize,
    preview_bytes: usize,
}

impl OutputPolicy {
    async fn shape(&self, ctx: &ToolCtx<'_>, value: Value) -> Result<Value, ToolError> {
        let bytes = serde_json::to_vec(&value)
            .map_err(|error| ToolError::io(format!("cannot serialize tool output: {error}")))?;
        if bytes.len() <= self.inline_bytes {
            return Ok(value);
        }
        let path = self.artifacts.reserve_json(&ctx.idem_key());
        tokio::fs::write(&path, &bytes)
            .await
            .map_err(|error| ToolError::io(format!("cannot store tool output: {error}")))?;
        let preview =
            String::from_utf8_lossy(&bytes[..bytes.len().min(self.preview_bytes)]).into_owned();
        Ok(json!({
            "artifact": path.display().to_string(),
            "bytes": bytes.len(),
            "preview": preview,
            "truncated": true
        }))
    }
}

struct ToolEntry {
    tool: Arc<dyn Tool>,
    access: ToolAccess,
}

#[derive(Default)]
pub struct Registry {
    tools: HashMap<String, ToolEntry>,
    output: Option<OutputPolicy>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册工具。名字必须匹配 `^[A-Za-z0-9_-]{1,64}$`，且不能重名。
    /// 访问级别取 `Tool::access()` 的返回值，组装时可用 `set_accesses` 覆盖。
    pub fn add(&mut self, tool: Arc<dyn Tool>) -> Result<&mut Self, ToolError> {
        let name = tool.name().to_owned();
        if !valid_tool_name(&name) {
            return Err(ToolError::invalid_args(format!(
                "invalid tool name {name:?}; use 1-64 characters from [A-Za-z0-9_-]"
            )));
        }
        if self.tools.contains_key(&name) {
            return Err(ToolError::invalid_args(format!(
                "duplicate tool name: {name}"
            )));
        }
        let access = tool.access();
        self.tools.insert(name, ToolEntry { tool, access });
        Ok(self)
    }

    /// 为所有工具启用输出整形。超过内联上限的结果写入 artifact。
    pub fn set_artifacts(&mut self, artifacts: Arc<Artifacts>) -> &mut Self {
        self.output = Some(OutputPolicy {
            artifacts,
            inline_bytes: INLINE_OUTPUT_BYTES,
            preview_bytes: PREVIEW_BYTES,
        });
        self
    }

    /// 在组装期覆盖访问级别。名字未注册时返回错误，且不部分生效。
    pub fn set_accesses(
        &mut self,
        overrides: &BTreeMap<String, ToolAccess>,
    ) -> Result<(), ToolError> {
        for name in overrides.keys() {
            if !self.tools.contains_key(name) {
                return Err(ToolError::not_found(format!("unknown tool: {name}")));
            }
        }
        for (name, access) in overrides {
            self.tools.get_mut(name).expect("validated above").access = *access;
        }
        Ok(())
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        let selected: Vec<Arc<dyn Tool>> = self
            .tools
            .values()
            .filter(|entry| entry.access == ToolAccess::Model)
            .map(|entry| entry.tool.clone())
            .collect();
        let mut specs: Vec<ToolSpec> = selected
            .into_iter()
            .map(|tool| ToolSpec {
                name: tool.name().to_owned(),
                description: tool.description().to_owned(),
                parameters: tool.parameters(),
            })
            .collect();
        specs.sort_by(|left, right| left.name.cmp(&right.name));
        specs
    }

    /// 非模型调用入口。`Model` 与 `Hidden` 可调用，`Off` 返回 `unavailable`。
    ///
    /// 不经过执行器的配额、时限与 panic 隔离。调用方提供 `ToolCtx`，并保证
    /// 同一逻辑调用的 `idem_key` 唯一：artifact 与后台 job 按它幂等。
    pub async fn invoke(&self, ctx: &ToolCtx<'_>, call: ToolCall) -> Result<Value, ToolError> {
        let tool = self.select(&call.name, false)?;
        self.execute(ctx, tool, &call.args).await
    }

    fn select(&self, name: &str, for_model: bool) -> Result<Arc<dyn Tool>, ToolError> {
        let Some(entry) = self.tools.get(name) else {
            return Err(ToolError::not_found(format!("unknown tool: {name}")));
        };
        match (for_model, entry.access) {
            (true, ToolAccess::Model)
            | (false, ToolAccess::Model)
            | (false, ToolAccess::Hidden) => Ok(entry.tool.clone()),
            (true, _) => Err(ToolError::not_found(format!("unknown tool: {name}"))),
            (false, ToolAccess::Off) => {
                Err(ToolError::unavailable(format!("tool is disabled: {name}")))
            }
        }
    }

    async fn execute(
        &self,
        ctx: &ToolCtx<'_>,
        tool: Arc<dyn Tool>,
        args: &Value,
    ) -> Result<Value, ToolError> {
        let value = tool.call(ctx, args).await?;
        match &self.output {
            Some(policy) => policy.shape(ctx, value).await,
            None => Ok(value),
        }
    }
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
}

#[async_trait]
impl Toolbox for Registry {
    fn specs(&self) -> Vec<ToolSpec> {
        Registry::specs(self)
    }

    fn class_of(&self, call: &ToolCall, ctx: &ToolCtx<'_>) -> ExecClass {
        let tool = self
            .tools
            .get(&call.name)
            .filter(|entry| entry.access == ToolAccess::Model)
            .map(|entry| entry.tool.clone());
        match tool {
            Some(tool) => tool.class(&call.args, ctx),
            None => ExecClass::Parallel,
        }
    }

    async fn run(&self, ctx: &ToolCtx<'_>, call: ToolCall) -> Result<Value, ToolError> {
        let tool = self.select(&call.name, true)?;
        self.execute(ctx, tool, &call.args).await
    }

    async fn invoke(&self, ctx: &ToolCtx<'_>, call: ToolCall) -> Result<Value, ToolError> {
        Registry::invoke(self, ctx, call).await
    }
}

/// 标准工具箱与后台 job manager。调用方在退出前 `shutdown().await`。
pub struct StandardTools {
    pub toolbox: Arc<Registry>,
    pub jobs: Arc<JobManager>,
    cleanup: CancellationToken,
}

impl StandardTools {
    /// 停止周期清理并取消后台 job。
    pub async fn shutdown(&self) {
        self.cleanup.cancel();
        self.jobs.shutdown().await;
    }
}

impl Drop for StandardTools {
    fn drop(&mut self) {
        self.cleanup.cancel();
    }
}

/// 在 `data_root` 下组装 artifact、job 目录与全部内置工具。
pub fn standard(data_root: &Path) -> std::io::Result<StandardTools> {
    standard_with(data_root, JobLimits::default())
}

pub fn standard_with(data_root: &Path, limits: JobLimits) -> std::io::Result<StandardTools> {
    standard_with_tools(data_root, limits, Vec::new(), &BTreeMap::new())
}

/// 内置工具加调用方提供的工具。工具名重复或非法时拒绝。
/// `access` 按名字覆盖访问级别；出现未注册的工具名时拒绝。
pub fn standard_with_tools(
    data_root: &Path,
    limits: JobLimits,
    extra: Vec<Arc<dyn Tool>>,
    access: &BTreeMap<String, ToolAccess>,
) -> std::io::Result<StandardTools> {
    let artifacts = Arc::new(Artifacts::new(data_root.join("artifacts"))?);
    let _ = artifacts.cleanup(ARTIFACT_TTL);
    let jobs = Arc::new(JobManager::new(data_root.join("jobs"), limits)?);

    let mut registry = Registry::new();
    registry.set_artifacts(artifacts.clone());
    registry
        .add(Arc::new(Shell::new(artifacts.clone(), jobs.clone())))
        .map_err(io_from_tool)?;
    for tool in [
        Arc::new(ReadFile) as Arc<dyn Tool>,
        Arc::new(WriteFile),
        Arc::new(EditFile),
        Arc::new(Grep),
        Arc::new(JobOutput::new(jobs.clone())),
        Arc::new(JobCancel::new(jobs.clone())),
    ] {
        registry.add(tool).map_err(io_from_tool)?;
    }
    for tool in extra {
        registry.add(tool).map_err(io_from_tool)?;
    }
    registry.set_accesses(access).map_err(io_from_tool)?;

    let cleanup = CancellationToken::new();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let token = cleanup.clone();
        let cleanup_artifacts = artifacts.clone();
        let cleanup_jobs = jobs.clone();
        handle.spawn(async move {
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = tokio::time::sleep(CLEANUP_INTERVAL) => {}
                }
                let _ = cleanup_artifacts.cleanup(ARTIFACT_TTL);
                let _ = cleanup_jobs.cleanup_expired();
            }
        });
    }

    Ok(StandardTools {
        toolbox: Arc::new(registry),
        jobs,
        cleanup,
    })
}

fn io_from_tool(error: ToolError) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{resolve_path, Tool};
    use serde_json::json;
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        fn name(&self) -> &str {
            "echo"
        }

        fn description(&self) -> &str {
            "Echo the arguments back."
        }

        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": { "x": { "type": "number" } },
                "required": ["x"]
            })
        }

        fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
            ExecClass::Exclusive("echo".to_owned())
        }

        async fn call(&self, _ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError> {
            Ok(args.clone())
        }
    }

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall {
            id: "c1".to_owned(),
            name: name.to_owned(),
            args,
            invalid: None,
        }
    }

    fn context(root: &std::path::Path) -> (CancellationToken, Instant, std::path::PathBuf) {
        (
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(5),
            root.to_path_buf(),
        )
    }

    fn ctx<'a>(
        workspace: &'a std::path::Path,
        lease: &'a agent_core::Lease,
        cancel: &'a CancellationToken,
        deadline: Instant,
    ) -> ToolCtx<'a> {
        ToolCtx {
            turn: "t1",
            session: "s1",
            step: 0,
            call_id: "c1",
            workspace,
            lease,
            cancel,
            deadline,
            call_timeout: Duration::from_secs(2),
            output: None,
        }
    }

    #[tokio::test]
    async fn registry_dispatches_by_name() {
        let mut registry = Registry::new();
        registry.add(Arc::new(Echo)).unwrap();

        let root = std::env::temp_dir();
        let (cancel, deadline, workspace) = context(&root);
        let lease = agent_core::Lease {
            session: "s1".to_owned(),
            owner: "w1".to_owned(),
            token: "t1".to_owned(),
        };
        let ctx = ctx(&workspace, &lease, &cancel, deadline);

        let specs = registry.specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "echo");
        assert_eq!(specs[0].description, "Echo the arguments back.");
        assert_eq!(specs[0].parameters["required"], json!(["x"]));
        assert_eq!(
            registry.class_of(&call("echo", json!({})), &ctx),
            ExecClass::Exclusive("echo".to_owned())
        );
        assert_eq!(
            registry
                .run(&ctx, call("echo", json!({"x": 1})))
                .await
                .unwrap(),
            json!({"x": 1})
        );
    }

    #[tokio::test]
    async fn unknown_tool_is_an_error() {
        let registry = Registry::new();
        let root = std::env::temp_dir();
        let (cancel, deadline, workspace) = context(&root);
        let lease = agent_core::Lease {
            session: "s1".to_owned(),
            owner: "w1".to_owned(),
            token: "t2".to_owned(),
        };
        let ctx = ctx(&workspace, &lease, &cancel, deadline);
        let error = registry
            .run(&ctx, call("missing", json!({})))
            .await
            .unwrap_err();
        assert_eq!(error.code, agent_core::ToolErrorCode::NotFound);
        assert!(error.message.contains("unknown tool"));
    }

    #[test]
    fn relative_paths_resolve_against_the_workspace() {
        let workspace = std::path::Path::new("D:/work/project");
        assert_eq!(
            resolve_path(workspace, "src/main.rs"),
            std::path::PathBuf::from("D:/work/project/src/main.rs")
        );
        assert_eq!(
            resolve_path(workspace, "C:/other/x"),
            std::path::PathBuf::from("C:/other/x")
        );
    }
}
