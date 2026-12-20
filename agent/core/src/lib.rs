//! Agent 领域内核：类型、端口、批量执行器与 Turn 循环。
//!
//! 本 crate 不做 I/O。持久化、模型客户端、工具实现都在外层 crate。
//! 依赖方向：本 crate 不依赖包内其他 crate。

pub mod context;
mod executor;
mod model_call;
mod ports;
mod session;
mod turn;
mod types;

pub use context::{
    context_pressure, estimate_message, estimate_messages, estimate_payload_bytes, estimate_tokens,
    estimate_tools, plan_kept_step, render_skill, summary_prompt, truncate_tokens, ContextMeter,
    ContextPressure, DEFAULT_SYSTEM_PROMPT, SUMMARY_SYSTEM_PROMPT,
};
pub use executor::{Executor, KeyedLock, Limits};
pub use ports::{
    resolve_path, AcquireError, Memory, Model, ModelCallPurpose, ModelDelta, ModelDeltaSink,
    ModelError, ModelErrorKind, ModelRequest, SkillCatalog, Store, Tool, ToolOutput,
    ToolOutputSink, ToolOutputStream, ToolSpec, Toolbox,
};
pub use turn::TurnError as TurnRunError;
pub use turn::{run_turn, Deps, HookDecision, TurnCtx, TurnError, TurnHook};
pub use types::{
    ActiveSkill, Compaction, CompactionTrigger, ContentPart, ContextLimits, Delivery, EndReason,
    ExecClass, FinishKind, Lease, LeaseState, MemoryRecord, MemoryWrite, Message, ModelResponse,
    Observation, Outcome, SessionTurn, SessionView, ThinkingBlock, ToolAccess, ToolCall, ToolCtx,
    ToolError, ToolErrorCode, TurnEnd, TurnState, TurnStatus, Usage,
};
