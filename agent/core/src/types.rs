use crate::{ToolOutput, ToolOutputSink, ToolOutputStream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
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

impl Outcome {
    /// 工具观察进入模型上下文时的文本。协议映射与上下文估算共用这一份渲染。
    pub fn text(&self) -> String {
        match self {
            Self::Ok(value) => value.to_string(),
            Self::Err(message) => message.clone(),
            Self::Timeout => "tool timed out".to_owned(),
            Self::Cancelled => "tool cancelled".to_owned(),
        }
    }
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

/// 用户消息里的非文本内容。这里保存规范化后的表示，原始文件在 artifact。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Image {
        media_type: String,
        data: String,
        #[serde(default)]
        artifact: String,
    },
    Audio {
        media_type: String,
        data: String,
        #[serde(default)]
        artifact: String,
    },
    File {
        name: String,
        text: String,
        #[serde(default)]
        artifact: String,
    },
    Unsupported {
        name: String,
        kind: String,
        reason: String,
        #[serde(default)]
        artifact: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    User {
        text: String,
        attachments: Vec<ContentPart>,
    },
    /// 由会话摘要、记忆或压缩产生的上下文块。按用户角色发送，不是系统指令。
    Context(String),
    /// 激活的 Skill 指令。按用户角色发送，但属于操作者指令。
    Skill(String),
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

/// 模型交付响应时的语义终态。`agent-model` 负责把供应商结束原因归一化到这里。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishKind {
    Normal,
    Truncated,
}

/// 触发一次上下文压缩的原因。只有 `OverflowRetry` 消耗该 step 的超窗重试机会。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTrigger {
    Budget,
    OverflowRetry,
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
    /// 语义化结束状态。core 只按该字段分流，不解析供应商原串。
    pub finish: FinishKind,
    /// 供应商报告的 token 用量。供应商没有返回时为 `None`。
    #[serde(default)]
    pub usage: Option<Usage>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lease {
    pub session: String,
    pub owner: String,
    /// 每次获取生成的唯一标识，防止同一 owner 的旧进程沿用新租约。
    pub token: String,
}

/// 只读查询得到的租约状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseState {
    /// owner 与 token 匹配且未过期。
    Held,
    /// owner 与 token 匹配但已过期。
    Expired,
    /// 租约不存在、内容损坏或 owner/token 不匹配。
    Lost,
}

/// turn 的终止原因。写入后 turn 终止：续跑直接返回，不再调模型或执行工具。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// 最终回答完整。
    Complete,
    /// 输出被上限截断：改写候选仍截断，或改写失败后交付原截断回答。
    Truncated,
    /// 达到工具批数上限。模型收尾后终止。
    StepLimit,
    /// 上下文压缩后仍超限。写入终止语，不再自动续跑。
    ContextExhausted,
}

/// 会话输入投递语义。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Steer,
    Interrupt,
    NextTurn,
}

/// Turn 的持久终态。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TurnEnd {
    Completed { reason: EndReason, text: String },
    Canceled { text: String },
    Failed {
        code: String,
        message: String,
        text: String,
    },
}

impl TurnEnd {
    pub fn status(&self) -> TurnStatus {
        match self {
            Self::Completed { .. } => TurnStatus::Completed,
            Self::Canceled { .. } => TurnStatus::Canceled,
            Self::Failed { .. } => TurnStatus::Failed,
        }
    }

    pub fn text(&self) -> &str {
        match self {
            Self::Completed { text, .. }
            | Self::Canceled { text }
            | Self::Failed { text, .. } => text,
        }
    }

    pub fn reason(&self) -> Option<EndReason> {
        match self {
            Self::Completed { reason, .. } => Some(*reason),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Running,
    Completed,
    Canceled,
    Failed,
}

/// 最近一次上下文压缩。原始消息仍保留在事件日志里。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Compaction {
    /// 从该 step 起保留原始消息；更早的 step 只由 `summary` 表示。
    pub kept_from_step: u32,
    pub summary: String,
    pub tokens_before: u64,
    #[serde(default)]
    pub usage: Option<Usage>,
}

#[derive(Clone, Debug)]
pub struct TurnState {
    pub session: String,
    pub step: u32,
    pub messages: Vec<Message>,
    /// 每个已冻结 step 的 assistant 消息在 `messages` 中的起始下标。
    pub step_starts: Vec<usize>,
    /// 最近一次压缩。`view_messages` 用它构造模型视图。
    pub compaction: Option<Compaction>,
    /// 最近一次冻结模型响应的 token 用量；跨多次调用的校准由共享 `ContextMeter` 负责。
    pub last_usage: Option<Usage>,
    /// 已因供应商 `ContextTooLarge` 压缩并重试过的 step。跨恢复保留。
    pub overflow_retried_step: Option<u32>,
    /// 当前 turn 是否已认领 turn 入口会话维护。
    pub session_maintained: bool,
    pub frozen: Option<ModelResponse>,
    pub done: Vec<Observation>,
    /// 本步已登记执行、结果可能未知的 `call_id`。恢复时这些调用只报可能已开始，不自动重跑。
    pub attempts: Vec<String>,
    /// 给用户看的结束语。与 `end` 同时写入：终止时为 `Some`，未终止时为 `None`。
    pub final_text: Option<String>,
    /// 终止原因。`None` 表示 turn 未终止。终止时 `final_text` 一定已写入。
    pub end: Option<EndReason>,
    /// 完整终态，包含 Canceled 与 Failed。
    pub turn_end: Option<TurnEnd>,
    /// 已并入本 turn 的用户消息 id，用于输入幂等与消费去重。
    pub user_message_ids: Vec<String>,
}

impl TurnState {
    /// 模型可见的消息视图：最近一条用户输入、压缩摘要、保留 step 的原始消息。
    pub fn view_messages(&self) -> Vec<Message> {
        let Some(compaction) = &self.compaction else {
            return self.messages.clone();
        };
        let boundary = self
            .step_starts
            .get(compaction.kept_from_step as usize)
            .copied()
            .unwrap_or(self.messages.len())
            .min(self.messages.len());
        let pinned = self.messages[..boundary]
            .iter()
            .rev()
            .find(|message| matches!(message, Message::User { .. }))
            .or_else(|| self.messages.first());
        let Some(user) = pinned else {
            return self.messages.clone();
        };
        let mut view = Vec::with_capacity(self.messages.len() - boundary + 2);
        view.push(user.clone());
        view.push(Message::Context(compaction.summary.clone()));
        view.extend_from_slice(&self.messages[boundary..]);
        view
    }

    pub fn status(&self) -> TurnStatus {
        self.turn_end
            .as_ref()
            .map(TurnEnd::status)
            .unwrap_or(TurnStatus::Running)
    }

    pub fn is_terminal(&self) -> bool {
        self.turn_end.is_some() || self.end.is_some()
    }

    /// 最近一条用户消息文本，用于记忆检索。
    pub fn latest_user_text(&self) -> String {
        self.messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::User { text, .. } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }
}

/// 上下文预算与压缩参数。由组合根从配置填入。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContextLimits {
    pub window_tokens: u64,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
    pub session_keep_turns: usize,
    pub memory_top_k: usize,
    pub soft_percent: u8,
    /// 单次摘要生成与注入的最大 token。
    pub summary_max_tokens: u64,
    /// 注入记忆命中的总 token 上限。
    pub memory_max_tokens: u64,
    /// Skill 目录文本的 token 上限。
    pub skill_catalog_max_tokens: u64,
    /// 当前会话激活 Skill 正文的总 token 上限。
    pub active_skills_max_tokens: u64,
    /// 会话近期 turn 保持原文的总 token 上限。
    pub session_history_max_tokens: u64,
    /// 模型请求体的字节上限。用于限制会话前缀中的附件负载。
    pub max_request_body_bytes: u64,
}

impl Default for ContextLimits {
    fn default() -> Self {
        Self {
            window_tokens: 128_000,
            reserve_tokens: 4_096,
            keep_recent_tokens: 20_000,
            session_keep_turns: 4,
            memory_top_k: 5,
            soft_percent: 80,
            summary_max_tokens: 8_000,
            memory_max_tokens: 4_000,
            skill_catalog_max_tokens: 4_000,
            active_skills_max_tokens: 12_000,
            session_history_max_tokens: 24_000,
            max_request_body_bytes: 8 * 1024 * 1024,
        }
    }
}

/// 已激活的 Skill 快照。正文随激活事件保存，文件变化不影响已开始的会话。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActiveSkill {
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub hash: String,
    pub body: String,
    #[serde(default)]
    pub path: String,
}

#[derive(Clone, Debug)]
pub struct SessionTurn {
    pub turn: String,
    pub messages: Vec<Message>,
}

/// 会话级上下文视图：摘要、未摘要的近期轮次、激活的 Skill。
#[derive(Clone, Debug, Default)]
pub struct SessionView {
    pub summary: Option<String>,
    pub covered_turns: Vec<String>,
    pub turns: Vec<SessionTurn>,
    pub active_skills: Vec<ActiveSkill>,
}

/// 一条长期记忆。`superseded_by` 非空表示被更新的事实取代。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: String,
    pub scope: String,
    pub kind: String,
    #[serde(default)]
    pub key: Option<String>,
    pub text: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default = "default_confidence")]
    pub confidence: f32,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub superseded_by: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// 作用域归属：session scope 为会话 id，project scope 为 workspace 路径。
    /// user scope 为空，对所有会话可见。
    #[serde(default)]
    pub scope_ref: Option<String>,
}

fn default_confidence() -> f32 {
    1.0
}

/// 写入一条记忆的输入。`ttl_s` 为 `None` 表示不过期。
#[derive(Clone, Debug)]
pub struct MemoryWrite {
    pub scope: String,
    pub kind: String,
    pub key: Option<String>,
    pub text: String,
    pub source: String,
    pub ttl_s: Option<u64>,
    pub tags: Vec<String>,
    pub confidence: f32,
    pub scope_ref: Option<String>,
}

/// 一次工具调用可用的上下文。由 Turn 构造，工具只读。
///
/// `workspace` 只是默认目录：相对路径的基准、`shell` 的 cwd。
/// 它不是权限边界，工具不检查路径。
///
/// `lease` 是本次 turn 持有的会话租约。写 Store 状态的工具必须转交它，
/// 由 Store 校验写权限。
pub struct ToolCtx<'a> {
    pub turn: &'a str,
    pub session: &'a str,
    pub step: u32,
    pub call_id: &'a str,
    pub workspace: &'a Path,
    pub lease: &'a Lease,
    pub cancel: &'a CancellationToken,
    pub deadline: Instant,
    /// 单次调用上限。工具取它与剩余批预算的较小值。
    pub call_timeout: Duration,
    /// 本次调用的实时输出通道。为 `None` 时不发送增量。
    pub output: Option<Arc<dyn ToolOutputSink>>,
}

impl ToolCtx<'_> {
    /// 调用身份。后台 job 目录与 artifact 文件用它做幂等键。
    ///
    /// 规范编码包含各字段长度并用稳定摘要收尾，字段含分隔符或 `-` 时也不会撞身份。
    pub fn idem_key(&self) -> String {
        let canonical = format!(
            "{}:{}:{}:{}",
            self.turn.len(),
            self.turn,
            self.step,
            self.call_id
        );
        format!(
            "{}-{}-{}-{:032x}",
            self.turn,
            self.step,
            self.call_id,
            stable_hash(canonical.as_bytes())
        )
    }

    /// 距批墙钟的剩余时间。已经到点时为 0。
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// 发送一段实时输出。空文本不发送；没有输出通道时忽略。
    pub fn emit_output(&self, stream: ToolOutputStream, text: &str) {
        if let Some(sink) = &self.output {
            if !text.is_empty() {
                sink.delta(
                    self.session,
                    self.turn,
                    self.step,
                    self.call_id,
                    stream,
                    text,
                );
            }
        }
    }

    /// 固定本次调用身份的输出句柄，可交给异步管道或子任务持有。
    pub fn output_handle(&self) -> Option<ToolOutput> {
        self.output.as_ref().map(|sink| {
            ToolOutput::new(
                sink.clone(),
                self.session,
                self.turn,
                self.step,
                self.call_id,
            )
        })
    }
}

fn stable_hash(bytes: &[u8]) -> u128 {
    let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for byte in bytes {
        hash ^= u128::from(*byte);
        hash = hash.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    hash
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
    /// 进程停止前调用可能已开始、结果未知。恢复时使用，不自动重跑。
    Uncertain,
    /// 资源或预算上限。改变参数或先释放资源后重试。
    Limit,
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
            Self::Limit => "limit",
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

    pub fn limit(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::Limit, message)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn idem_key(turn: &str, step: u32, call_id: &str) -> String {
        let lease = Lease {
            session: "s".to_owned(),
            owner: "o".to_owned(),
            token: "t".to_owned(),
        };
        let cancel = CancellationToken::new();
        let ctx = ToolCtx {
            turn,
            session: "s",
            step,
            call_id,
            workspace: Path::new("."),
            lease: &lease,
            cancel: &cancel,
            deadline: Instant::now(),
            call_timeout: Duration::from_secs(1),
            output: None,
        };
        ctx.idem_key()
    }

    #[test]
    fn idem_key_does_not_collide_across_field_boundaries() {
        assert_eq!(idem_key("t", 1, "c"), idem_key("t", 1, "c"));
        assert_ne!(idem_key("t", 1, "2-x"), idem_key("t-1", 2, "x"));
        assert_ne!(idem_key("t", 1, "c"), idem_key("t", 1, "d"));
        assert_ne!(idem_key("a:b", 0, "c"), idem_key("a", 0, "b:c"));
    }
}
