//! 组装存储、模型、工具与执行器，驱动 Turn 循环。
//!
//! 本 crate 是组合根。调度、队列、API 与页面由后续 crate 接入。
//! 状态所有者是存储 crate；本 crate 只持有进程内的执行器。

pub mod config;

use agent_core::{run_turn, Deps, Executor, TurnCtx, TurnError};
use std::sync::Arc;
use std::time::Duration;

pub use config::Config;

pub use agent_core::{
    EndReason, ExecClass, Lease, Limits, Message, Model, ModelError, ModelResponse, Observation,
    Outcome, Store, Tool, ToolAccess, ToolCall, ToolCtx, ToolError, ToolErrorCode, Toolbox,
    TurnState,
};

/// 用配置中选中的模型条目构造客户端。系统提示词为空时使用内置指令。
pub fn build_model(config: &Config) -> Result<agent_model::Client, ModelError> {
    agent_model::Client::new(config.model().clone(), config.system_prompt())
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
            },
        }
    }

    /// 跑完一个 turn。进入前拿会话租约，退出时释放。
    pub async fn run_turn(&self, ctx: &TurnCtx) -> Result<(), TurnError> {
        run_turn(ctx, &self.deps).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let client = build_model(&config).unwrap();
        assert_eq!(client.system_prompt(), "be brief");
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
            build_model(&default_config).unwrap().system_prompt(),
            agent_model::DEFAULT_SYSTEM_PROMPT
        );
    }
}
