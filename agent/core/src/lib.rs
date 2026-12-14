//! Agent 领域内核：类型、端口、批量执行器与 Turn 循环。
//!
//! 本 crate 不做 I/O。持久化、模型客户端、工具实现都在外层 crate。
//! 依赖方向：本 crate 不依赖包内其他 crate。

mod executor;
mod ports;
mod turn;
mod types;

pub use executor::{Executor, KeyedLock, Limits};
pub use ports::{resolve_path, Model, ModelError, ModelErrorKind, Store, Tool, ToolSpec, Toolbox};
pub use turn::{run_turn, Deps, TurnCtx, TurnError};
pub use types::{
    EndReason, ExecClass, Lease, Message, ModelResponse, Observation, Outcome, ThinkingBlock,
    ToolAccess, ToolCall, ToolCtx, ToolError, ToolErrorCode, TurnState, Usage,
};
