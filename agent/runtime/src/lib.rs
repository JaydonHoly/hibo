//! 组装存储、模型、工具与执行器，驱动 Turn 循环。
//!
//! 本 crate 是组合根。调度、队列、API 与页面由后续 crate 接入。
//! 状态所有者是存储、记忆、附件与 Skill crate；本 crate 只持有进程内的执行器。

pub mod sdk;

use agent_core::{run_turn, Deps, Executor};
use std::sync::Arc;
use std::time::Duration;

pub use sdk::{
    Agent, AgentConfig, AgentError, AttachmentRecord, BlockedInfo, CompletionRequest, LiveEvent,
    MessageReceipt, ModelConfig, SessionRun, SessionSnapshot, SkillsAgentConfig, TurnSnapshot,
    TurnSummary, UserInput,
};

pub use agent_core::{
    AcquireError, ActiveSkill, Compaction, CompactionTrigger, ContentPart, ContextLimits,
    ContextMeter, ContextPressure, Delivery, EndReason, ExecClass, FinishKind, Lease, LeaseState,
    Limits, Memory, MemoryRecord, MemoryWrite, Message, Model, ModelError, ModelErrorKind,
    ModelResponse, Observation, Outcome, SessionView, SkillCatalog, Store, Tool, ToolAccess,
    ToolCall, ToolCtx, ToolError, ToolErrorCode, ToolOutput, ToolOutputSink, ToolOutputStream,
    Toolbox, TurnCtx, TurnError, TurnState, TurnStatus, Usage,
};

pub struct Runtime {
    deps: Deps,
}

impl Runtime {
    /// 组装运行所需端口。`call_timeout` 是单次工具调用的自限时，执行器持有唯一一份。
    pub fn new(
        store: Arc<dyn Store>,
        model: Arc<dyn Model>,
        tools: Arc<dyn Toolbox>,
        limits: Limits,
        call_timeout: Duration,
    ) -> Self {
        Self {
            deps: Deps {
                store,
                model,
                tools,
                executor: Executor::new(limits, call_timeout),
                memory: None,
                skills: None,
                meter: Arc::new(ContextMeter::new()),
                hook: None,
                delta: None,
                tool_output: None,
            },
        }
    }

    /// 挂接长期记忆端口。
    pub fn with_memory(mut self, memory: Arc<dyn Memory>) -> Self {
        self.deps.memory = Some(memory);
        self
    }

    /// 挂接 Skill 目录端口。
    pub fn with_skills(mut self, skills: Arc<dyn SkillCatalog>) -> Self {
        self.deps.skills = Some(skills);
        self
    }

    /// 挂接模型调用前的执行层钩子。
    pub fn with_hook(mut self, hook: Arc<dyn agent_core::TurnHook>) -> Self {
        self.deps.hook = Some(hook);
        self
    }

    /// 挂接模型实时增量接收方。
    pub fn with_delta(mut self, delta: Arc<dyn agent_core::ModelDeltaSink>) -> Self {
        self.deps.delta = Some(delta);
        self
    }

    /// 挂接工具实时输出接收方。
    pub fn with_tool_output(mut self, output: Arc<dyn agent_core::ToolOutputSink>) -> Self {
        self.deps.tool_output = Some(output);
        self
    }

    /// 跑完一个 turn。进入前拿会话租约，退出时释放。
    pub async fn run_turn(&self, ctx: &agent_core::TurnCtx) -> Result<(), agent_core::TurnError> {
        run_turn(ctx, &self.deps).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[tokio::test]
    async fn rewrite_and_wrap_up_usage_update_the_shared_meter() {
        use agent_core::{
            ModelRequest, ModelResponse, ToolCall, TurnCtx, Usage, DEFAULT_SYSTEM_PROMPT,
        };
        use agent_store::JsonlStore;
        use agent_tools::Registry;
        use async_trait::async_trait;
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};
        use tokio_util::sync::CancellationToken;

        struct Scripted(Mutex<VecDeque<ModelResponse>>);

        #[async_trait]
        impl Model for Scripted {
            async fn complete(
                &self,
                _request: ModelRequest<'_>,
            ) -> Result<ModelResponse, ModelError> {
                Ok(self.0.lock().unwrap().pop_front().unwrap())
            }
        }

        fn response(
            text: &str,
            finish: agent_core::FinishKind,
            tool_calls: Vec<ToolCall>,
            usage: Option<Usage>,
        ) -> ModelResponse {
            ModelResponse {
                text: text.to_owned(),
                reasoning: None,
                thinking: Vec::new(),
                tool_calls,
                finish,
                usage,
            }
        }

        fn turn_ctx(root: &Path, max_steps: u32) -> TurnCtx {
            TurnCtx {
                turn: "t1".to_owned(),
                session: "s1".to_owned(),
                owner: "test".to_owned(),
                cancel: CancellationToken::new(),
                budget: Duration::from_secs(2),
                max_steps,
                workspace: root.to_path_buf(),
                thinking: None,
                context: ContextLimits::default(),
                system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
                system_tokens: 0,
            }
        }

        let usage = Some(Usage {
            input_tokens: 1000,
            output_tokens: 5,
        });
        let rewrite_root = std::env::temp_dir().join(format!(
            "agent-runtime-meter-rewrite-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&rewrite_root);
        let store = Arc::new(JsonlStore::open(&rewrite_root).unwrap());
        store.seed("t1", "s1", "hi").unwrap();
        let model = Arc::new(Scripted(Mutex::new(VecDeque::from([
            response("cut", agent_core::FinishKind::Truncated, Vec::new(), None),
            response(
                "complete",
                agent_core::FinishKind::Normal,
                Vec::new(),
                usage,
            ),
        ]))));
        let runtime = Runtime::new(
            store,
            model,
            Arc::new(Registry::new()),
            Limits {
                parallel: 1,
                heavy: 1,
                in_flight: 2,
            },
            Duration::from_secs(1),
        );
        runtime.run_turn(&turn_ctx(&rewrite_root, 8)).await.unwrap();
        assert!(
            runtime.deps.meter.ratio() > 1.0,
            "rewrite usage must calibrate the shared meter"
        );

        let wrap_root =
            std::env::temp_dir().join(format!("agent-runtime-meter-wrap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&wrap_root);
        let store = Arc::new(JsonlStore::open(&wrap_root).unwrap());
        store.seed("t1", "s1", "hi").unwrap();
        let model = Arc::new(Scripted(Mutex::new(VecDeque::from([
            response(
                "",
                agent_core::FinishKind::Normal,
                vec![ToolCall {
                    id: "c1".to_owned(),
                    name: "echo".to_owned(),
                    args: serde_json::json!({}),
                    invalid: None,
                }],
                None,
            ),
            response("closing", agent_core::FinishKind::Normal, Vec::new(), usage),
        ]))));
        let runtime = Runtime::new(
            store,
            model,
            Arc::new(Registry::new()),
            Limits {
                parallel: 1,
                heavy: 1,
                in_flight: 2,
            },
            Duration::from_secs(1),
        );
        runtime.run_turn(&turn_ctx(&wrap_root, 0)).await.unwrap();
        assert!(
            runtime.deps.meter.ratio() > 1.0,
            "wrap-up usage must calibrate the shared meter"
        );
    }
}
