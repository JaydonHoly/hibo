//! 组装存储、模型、工具与执行器，驱动 Turn 循环。
//!
//! 本 crate 是组合根。调度、队列、API 与页面由后续 crate 接入。
//! 状态所有者是存储、记忆、附件与 Skill crate；本 crate 只持有进程内的执行器。

pub mod config;

use agent_core::{estimate_tokens, run_turn, Deps, Executor};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub use config::Config;

pub use agent_core::{
    ActiveSkill, Compaction, CompactionTrigger, ContentPart, ContextLimits, ContextMeter,
    ContextPressure, EndReason, ExecClass, FinishKind, Lease, Limits, Memory, MemoryRecord,
    MemoryWrite, Message, Model, ModelError, ModelErrorKind, ModelResponse, Observation, Outcome,
    SessionView, SkillCatalog, Store, Tool, ToolAccess, ToolCall, ToolCtx, ToolError,
    ToolErrorCode, Toolbox, TurnCtx, TurnError, TurnState, Usage,
};

/// 用配置中选中的模型条目构造客户端。系统提示词由调用方在请求中传入。
pub fn build_model(config: &Config) -> Result<agent_model::Client, ModelError> {
    agent_model::Client::new(config.model().client_settings())
}

/// 系统提示词的 token 估算，用于上下文预算。
pub fn system_tokens(config: &Config) -> u64 {
    estimate_tokens(config.system_prompt_or_default())
}

/// 按配置组装标准工具箱。`[tools]` 覆盖在组装时生效；未知工具名报错。
pub fn build_tools(config: &Config) -> std::io::Result<agent_tools::StandardTools> {
    agent_tools::standard_with_tools(
        &config.data_root(),
        agent_tools::JobLimits::default(),
        Vec::new(),
        &config.tools,
    )
}

/// 组装带记忆与 Skill 工具的工具箱。`store` 用于 Skill 激活事件。
pub fn build_tools_with(
    config: &Config,
    store: Arc<dyn Store>,
    memory: Option<Arc<dyn Memory>>,
    skills: Option<Arc<dyn SkillCatalog>>,
) -> std::io::Result<agent_tools::StandardTools> {
    let mut extra: Vec<Arc<dyn Tool>> = Vec::new();
    if let Some(skills) = skills {
        let limits = config.context_limits();
        extra.push(Arc::new(agent_skills::LoadSkillTool::new(
            skills,
            store.clone(),
            config.skills.max_active,
            limits.active_skills_max_tokens,
        )));
        extra.push(Arc::new(agent_skills::UnloadSkillTool::new(store)));
    }
    if let Some(memory) = memory {
        extra.push(Arc::new(agent_memory::RememberTool::new(memory.clone())));
        extra.push(Arc::new(agent_memory::ForgetTool::new(memory)));
    }
    agent_tools::standard_with_tools(
        &config.data_root(),
        agent_tools::JobLimits::default(),
        extra,
        &config.tools,
    )
}

/// 打开 `<data>/memory` 下的长期记忆存储。
pub fn build_memory(config: &Config) -> std::io::Result<Arc<agent_memory::JsonlMemory>> {
    agent_memory::JsonlMemory::open(config.data_root().join("memory")).map(Arc::new)
}

/// 加载配置中的 Skill 目录。不存在的目录跳过。
pub fn build_skills(
    config: &Config,
    workspace: &Path,
) -> Result<Arc<agent_skills::Skills>, String> {
    agent_skills::Skills::load_roots_with_disabled(
        &config.skill_roots(workspace),
        &config.skills.disabled,
    )
    .map(Arc::new)
}

/// 按模型能力与请求体上限生成附件接入上限。base64 会膨胀约 4/3，
/// 单条附件限制在请求体预算的一半以内。
pub fn build_media_caps(config: &Config) -> agent_media::MediaCaps {
    let model = config.model();
    let defaults = agent_media::MediaCaps::default();
    let budget = config.model().max_request_body_bytes as usize;
    let inline = (budget.saturating_sub(64 * 1024) / 2).max(1024);
    // 非 ASCII 字符按 1 字符 1 token 估算；最坏 2 字节 UTF-8 字符对应 1 token。
    // 3/2 倍窗口字节留出四分之一给系统提示、工具声明与对话文本。
    let context_text_bytes = usize::try_from(model.context_window.saturating_mul(3) / 2)
        .unwrap_or(usize::MAX)
        .min(defaults.max_text_bytes);
    agent_media::MediaCaps {
        image: model.accepts("image"),
        audio: model.accepts("audio"),
        max_image_bytes: defaults.max_image_bytes.min(inline),
        max_audio_bytes: defaults.max_audio_bytes.min(inline),
        max_text_bytes: context_text_bytes.min(inline),
        ..defaults
    }
}

/// 打开 `<data>/attachments` 下的附件存储。
pub fn build_media(config: &Config) -> std::io::Result<agent_media::MediaStore> {
    agent_media::MediaStore::open(config.data_root().join("attachments"))
}

pub struct Runtime {
    deps: Deps,
}

impl Runtime {
    /// 组装运行所需端口。`call_timeout` 是单次工具调用的基础超时。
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

    /// 跑完一个 turn。进入前拿会话租约，退出时释放。
    pub async fn run_turn(&self, ctx: &agent_core::TurnCtx) -> Result<(), agent_core::TurnError> {
        run_turn(ctx, &self.deps).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_caps_follow_context_window() {
        let config = Config::parse(
            r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
context_window = 100
max_request_body_bytes = 8388608
"#,
            std::env::temp_dir().join("agent-runtime-media-caps"),
        )
        .unwrap();
        let caps = build_media_caps(&config);
        assert!(caps.max_text_bytes <= 150, "{}", caps.max_text_bytes);
    }

    #[test]
    fn build_model_uses_the_selected_entry_and_hides_the_key() {
        let config = Config::parse(
            r#"
[agent]
model = "m"
system_prompt = "be brief"

[model.m]
base_url = "https://example.com"
model = "m"
api_key = "sk-secret"
"#,
            std::env::temp_dir().join("agent-runtime-build-model"),
        )
        .unwrap();

        assert_eq!(config.system_prompt_or_default(), "be brief");
        let client = build_model(&config).unwrap();
        let text = format!("{client:?}");
        assert!(text.contains("openai-compatible"), "{text}");
        assert!(text.contains("\"m\""), "{text}");
        assert!(!text.contains("sk-secret"), "{text}");

        let default_config = Config::parse(
            r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
"#,
            std::env::temp_dir().join("agent-runtime-build-model-default"),
        )
        .unwrap();
        assert_eq!(
            default_config.system_prompt_or_default(),
            agent_core::DEFAULT_SYSTEM_PROMPT
        );
    }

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
                call_timeout: Duration::from_secs(1),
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
