use serde::{Deserialize, Serialize};
use serde_json::Value;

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

#[derive(Clone, Debug)]
pub struct TurnState {
    pub session: String,
    pub step: u32,
    pub messages: Vec<Message>,
    pub frozen: Option<ModelResponse>,
    pub done: Vec<Observation>,
    pub final_text: Option<String>,
}
