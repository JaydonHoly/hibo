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
    ExecClass, Lease, Limits, Message, Model, ModelError, ModelResponse, Observation, Outcome,
    Store, Tool, ToolCall, Toolbox, TurnState,
};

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
