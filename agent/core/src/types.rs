use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecClass {
    Parallel,
    Exclusive(String),
    Heavy,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value")]
pub enum Outcome {
    Ok(Value),
    Err(String),
    Timeout,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
    /// 参数无法解析时的原因。`Some` 表示该调用不可执行；
    /// Turn 不调用工具，而是把原因作为错误观察写回给模型。
    #[serde(default)]
    pub invalid: Option<String>,
}

/// Anthropic extended thinking 的内容块。回放时必须保持顺序和 signature。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThinkingBlock {
    Thinking {
        thinking: String,
        signature: String,
    },
    #[serde(rename = "redacted_thinking")]
    Redacted {
        data: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    User(String),
    Assistant {
        text: String,
        /// OpenAI 兼容的 `reasoning_content`。DeepSeek 在带 `tools` 的请求中要求把它回传。
        reasoning: Option<String>,
        /// Anthropic extended thinking 块，按原始顺序回放。
        thinking: Vec<ThinkingBlock>,
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        call_id: String,
        outcome: Outcome,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Observation {
    pub call_id: String,
    pub outcome: Outcome,
}

/// 供应商报告的 token 用量。费用需要模型价格表，不在本结构里。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub text: String,
    /// OpenAI 兼容端点的思维内容（DeepSeek 的 `reasoning_content`）。
    /// 带 `tools` 的请求需要随 assistant 消息回传。
    #[serde(default)]
    pub reasoning: Option<String>,
    /// Anthropic extended thinking 块，按原始顺序回放。
    #[serde(default)]
    pub thinking: Vec<ThinkingBlock>,
    pub tool_calls: Vec<ToolCall>,
    /// 供应商的原始结束原因：OpenAI 的 `finish_reason`，Anthropic 的 `stop_reason`。
    /// `length` / `max_tokens` 表示回答被截断；`content_filter` / `refusal` 表示被过滤。
    #[serde(default)]
    pub stop_reason: Option<String>,
    /// 供应商报告的 token 用量。供应商没有返回时为 `None`。
    #[serde(default)]
    pub usage: Option<Usage>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lease {
    pub session: String,
    pub owner: String,
}

/// turn 的终止原因。写入后 turn 终止：续跑直接返回，不再调模型或执行工具。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// 最终回答完整。
    Complete,
    /// 重写一次后仍被输出上限截断。
    Truncated,
    /// 达到工具批数上限。模型收尾后终止。
    StepLimit,
}

#[derive(Clone, Debug)]
pub struct TurnState {
    pub session: String,
    pub step: u32,
    pub messages: Vec<Message>,
    pub frozen: Option<ModelResponse>,
    pub done: Vec<Observation>,
    /// 本步已开始执行、结果未知的 `call_id`。恢复时这些调用不自动重跑。
    pub attempts: Vec<String>,
    pub final_text: Option<String>,
    /// 终止原因。`None` 表示 turn 未终止。终止时 `final_text` 一定已写入。
    pub end: Option<EndReason>,
}

/// 一次工具调用可用的上下文。由 Turn 构造，工具只读。
///
/// `workspace` 只是默认目录：相对路径的基准、`shell` 的 cwd。
/// 它不是权限边界，工具不检查路径。
pub struct ToolCtx<'a> {
    pub turn: &'a str,
    pub session: &'a str,
    pub step: u32,
    pub call_id: &'a str,
    pub workspace: &'a Path,
    pub cancel: &'a CancellationToken,
    pub deadline: Instant,
    /// 单次调用上限。工具取它与剩余批预算的较小值。
    pub call_timeout: Duration,
}

impl ToolCtx<'_> {
    /// 调用身份。后台 job 目录与 artifact 文件用它做幂等键。
    pub fn idem_key(&self) -> String {
        format!("{}-{}-{}", self.turn, self.step, self.call_id)
    }

    /// 距批墙钟的剩余时间。已经到点时为 0。
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
}

/// 工具失败分类。调用方按 `code` 决定提示与重试。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolErrorCode {
    InvalidArgs,
    NotFound,
    Io,
    Timeout,
    Cancelled,
    Busy,
    Crash,
    Unavailable,
    /// 进程停止前调用已开始、结果未知。恢复时使用，不自动重跑。
    Uncertain,
}

impl ToolErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgs => "invalid_args",
            Self::NotFound => "not_found",
            Self::Io => "io",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::Busy => "busy",
            Self::Crash => "crash",
            Self::Unavailable => "unavailable",
            Self::Uncertain => "uncertain",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolError {
    pub code: ToolErrorCode,
    pub message: String,
    /// 同一调用原样重试可能成功的标记。执行器不自动重试。
    pub retryable: bool,
}

impl ToolError {
    pub fn new(code: ToolErrorCode, message: impl Into<String>) -> Self {
        let retryable = matches!(
            code,
            ToolErrorCode::Timeout | ToolErrorCode::Busy | ToolErrorCode::Unavailable
        );
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }

    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::InvalidArgs, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::NotFound, message)
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::Io, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::Timeout, message)
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::Cancelled, message)
    }

    pub fn busy(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::Busy, message)
    }

    pub fn crash(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::Crash, message)
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::Unavailable, message)
    }

    pub fn uncertain(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::Uncertain, message)
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ToolError {}

/// 工具对模型开放的程度。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolAccess {
    /// 模型可见可调用；其他调用方也可调用。默认。
    Model,
    /// 模型看不到、调不到；其他调用方仍可调用。
    Hidden,
    /// 关闭：模型和其他调用方都调不到。
    Off,
}
