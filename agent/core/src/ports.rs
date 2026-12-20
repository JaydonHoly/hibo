use crate::{
    ActiveSkill, CompactionTrigger, EndReason, ExecClass, Lease, LeaseState, MemoryRecord,
    MemoryWrite, Message, ModelResponse, Observation, SessionView, ToolAccess, ToolCall, ToolCtx,
    ToolError, TurnState, Usage,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// 模型调用失败的分类。调用方用它决定重试和 HTTP 状态码。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelErrorKind {
    /// 凭据缺失、无效或被拒绝。
    Auth,
    /// 供应商限流。
    RateLimited,
    /// 超过 `timeout_s`。
    Timeout,
    /// 连接、DNS 或传输失败。
    Network,
    /// 流在终止事件前结束。
    Incomplete,
    /// 供应商 5xx。
    Server,
    /// 请求无效或响应不符合协议。
    Protocol,
    /// 请求体超过 `max_request_body_bytes`。调用方应先压缩上下文再重试。
    ContextTooLarge,
    /// 调用被取消。
    Cancelled,
}

impl ModelErrorKind {
    /// 只有同一请求原样重发可能成功的错误才可重试。
    pub fn retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::Network | Self::Incomplete | Self::Server
        )
    }

    /// 稳定的事件码。写入日志与脚本匹配，不随文案变化。
    pub fn code(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::RateLimited => "rate_limited",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::Incomplete => "incomplete",
            Self::Server => "server",
            Self::Protocol => "protocol",
            Self::ContextTooLarge => "context_too_large",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelError {
    pub kind: ModelErrorKind,
    pub message: String,
}

impl ModelError {
    pub fn new(kind: ModelErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ModelError {}

/// 模型可见的工具声明。`parameters` 是 JSON Schema 对象。
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// 模型调用的诊断用途标签。只用于日志与计量，不改变模型请求语义。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelCallPurpose {
    Step,
    TruncatedRewrite,
    WrapUp,
    Summary,
    /// 不进入 Turn 的一次性模型调用。
    Utility,
}

impl ModelCallPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Step => "step",
            Self::TruncatedRewrite => "rewrite",
            Self::WrapUp => "wrap_up",
            Self::Summary => "summary",
            Self::Utility => "utility",
        }
    }
}

/// 一次模型调用的完整输入。
///
/// `system` 是调用方已确定的最终系统提示词；空串表示不发送 system。
/// `thinking` 覆盖模型的默认级别；`None` 使用模型默认值，`Some("off")` 关闭。
/// `turn_id` 用于诊断关联和确定性退避抖动，不进入供应商请求体。
/// 返回的 `tool_calls` 必须带唯一 `id`：观察按 `id` 关联，重复 id 会让两个调用塌成一个。
#[derive(Clone, Copy)]
pub struct ModelRequest<'a> {
    pub turn_id: &'a str,
    pub step: u32,
    pub purpose: ModelCallPurpose,
    pub system: &'a str,
    pub thinking: Option<&'a str>,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    pub cancel: &'a CancellationToken,
}

/// 模型流式增量。只用于实时进度，不进入持久状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelDelta {
    pub text: Option<String>,
    pub reasoning: Option<String>,
}

/// 模型增量接收方。实现必须非阻塞；失败或缓慢不得影响模型调用。
pub trait ModelDeltaSink: Send + Sync {
    /// 新的尝试开始，之前的未完成片段失效。
    fn attempt_started(&self, turn_id: &str, step: u32, attempt: u32);
    fn delta(&self, turn_id: &str, step: u32, attempt: u32, delta: ModelDelta);
}

/// 工具输出流。事件里用 snake_case 名称区分。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutputStream {
    Stdout,
    Stderr,
}

impl ToolOutputStream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// 工具实时输出接收方。只用于实时进度，不进入持久状态。
/// 实现必须非阻塞；失败或缓慢不得影响工具执行。
/// 每次发送一个增量块；接收方按 `session`、`turn_id`、`step`、`call_id` 归属。
pub trait ToolOutputSink: Send + Sync {
    fn delta(
        &self,
        session: &str,
        turn_id: &str,
        step: u32,
        call_id: &str,
        stream: ToolOutputStream,
        text: &str,
    );
}

/// 一次工具调用的输出句柄。工具实现把它交给异步管道或子任务。
/// 句柄固定本次调用的 `session`、`turn_id`、`step` 与 `call_id`。
#[derive(Clone)]
pub struct ToolOutput {
    sink: Arc<dyn ToolOutputSink>,
    session: String,
    turn_id: String,
    step: u32,
    call_id: String,
}

impl ToolOutput {
    pub fn new(
        sink: Arc<dyn ToolOutputSink>,
        session: &str,
        turn_id: &str,
        step: u32,
        call_id: &str,
    ) -> Self {
        Self {
            sink,
            session: session.to_owned(),
            turn_id: turn_id.to_owned(),
            step,
            call_id: call_id.to_owned(),
        }
    }

    /// 发送一段输出。空文本不发送。
    pub fn emit(&self, stream: ToolOutputStream, text: &str) {
        if text.is_empty() {
            return;
        }
        self.sink.delta(
            &self.session,
            &self.turn_id,
            self.step,
            &self.call_id,
            stream,
            text,
        );
    }
}

/// 模型端口。实现方负责供应商协议、流式累积、重试、取消与 usage 提取。
///
/// 实现方必须返回符合 `ModelResponse` 合同的值：
/// - `tool_calls` 的 `id` 与 `name` 非空且 `id` 在响应内唯一；
/// - 被供应商过滤的响应返回 `ModelErrorKind::Protocol`，不得作为正常交付；
/// - `finish` 已按语义归一化。
#[async_trait]
pub trait Model: Send + Sync {
    async fn complete(&self, request: ModelRequest<'_>) -> Result<ModelResponse, ModelError>;

    /// 流式调用。默认退化为一次性 `complete`，不产生增量。
    async fn complete_stream(
        &self,
        request: ModelRequest<'_>,
        sink: &dyn ModelDeltaSink,
    ) -> Result<ModelResponse, ModelError> {
        let _ = sink;
        self.complete(request).await
    }
}

/// 获取会话租约失败的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcquireError {
    /// 会话已有未过期的持有者，值为持有者 owner。
    Held(String),
    /// 输入校验、存储或文件错误。
    Store(String),
}

impl fmt::Display for AcquireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Held(owner) => write!(f, "held by {owner}"),
            Self::Store(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for AcquireError {}

/// Turn 状态的唯一所有者。实现方负责持久化、租约与恢复。
///
/// 所有会修改 turn 或会话记录的方法都接收调用方持有的 `lease`。
/// 实现方必须在写入前校验该租约仍属于调用方（session、owner、token 匹配且未过期）；
/// 租约不匹配时不得写入任何状态。turn 创建入口不在本 trait 上，不受租约约束。
#[async_trait]
pub trait Store: Send + Sync {
    /// 获取会话租约。会话被未过期的持有者占用时返回 `AcquireError::Held`；
    /// 其他输入、存储或文件错误返回 `AcquireError::Store`。
    async fn acquire(&self, session: &str, owner: &str) -> Result<Lease, AcquireError>;
    /// 续租。租约不存在、已过期、owner/token 不匹配或文件读写失败时返回 `Err`。
    /// 过期租约不会因续租恢复有效。
    async fn renew(&self, lease: &Lease) -> Result<(), String>;
    /// 只读检查租约状态。租约文件不存在、内容损坏或 owner/token 不匹配返回 `Lost`；
    /// 其他读取失败返回 `Err`。
    async fn lease_state(&self, lease: &Lease) -> Result<LeaseState, String>;
    /// 租约有效期。调用方按它的三分之一续租。
    fn lease_ttl(&self) -> Duration;
    async fn release(&self, lease: &Lease) -> Result<(), String>;
    /// 回放 turn 日志得到状态。不需要租约。
    /// 成功返回完整回放状态。未知 turn、缺失或空文件、非法 id、损坏事件行与 I/O 错误返回 `Err`。
    /// 实现采用 fail-closed，不跳过损坏行。
    async fn load(&self, turn: &str) -> Result<TurnState, String>;
    async fn freeze(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        response: &ModelResponse,
    ) -> Result<(), String>;
    /// 在执行前登记本批将要执行的调用。恢复时这些调用视为“可能已执行”。
    async fn attempt(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        calls: &[String],
    ) -> Result<(), String>;
    /// 追加本 step 的工具观察。
    /// 前置：租约有效；`step` 是当前 step；调用方保证 observations 属于本 step 的冻结批次。
    /// 按输入顺序逐条写入，跳过已存在于 done 的 `call_id`。每条观察单独持久化并 sync，
    /// 不是整批事务；失败时已写入的前缀保留。实现方不校验 `call_id` 归属。
    async fn append(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        observations: &[Observation],
    ) -> Result<(), String>;
    /// 观察齐备时推进 step。
    /// 前置：租约有效；`step` 是当前 step；`expected` 是本 step 冻结批次的调用数。
    /// 返回 `Ok(false)` 表示观察数不等于 `expected`，不写状态。
    /// step 不匹配、租约无效或 I/O 失败返回 `Err`。
    /// 后置（返回 `Ok(true)`）：step 加一，清空 frozen、attempts、done 与 overflow_retried_step。
    /// 观察数按 done 计数，不校验 `call_id` 是否属于冻结批次。
    async fn advance(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        expected: usize,
    ) -> Result<bool, String>;
    /// 写入终止标记。`text` 是给用户看的结束语，不追加为对话消息。终止后 turn 不再推进。
    /// 必须先在会话日志写入 `turn_ended` 索引，再写 turn 终止标记。
    /// 后置（成功）：turn 日志有终止标记，会话日志有对应索引。
    /// 重复调用保留第一次的原因与文字。
    async fn end(
        &self,
        lease: &Lease,
        turn: &str,
        reason: EndReason,
        text: &str,
    ) -> Result<(), String>;
    /// 追加一次压缩。原始消息保留；后续模型视图使用摘要加保留 step。
    async fn compact(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        kept_from_step: u32,
        summary: &str,
        tokens_before: u64,
        usage: Option<Usage>,
        trigger: CompactionTrigger,
    ) -> Result<(), String>;
    /// 认领当前 turn 的入口会话维护。先写标记再执行；同一 turn 恢复时不再执行。
    async fn mark_session_maintained(&self, lease: &Lease, turn: &str) -> Result<(), String>;
    /// 会话视图：最新摘要、未摘要的已结束轮次、激活的 Skill。
    /// `turns` 只包含会话日志已结束且 turn 日志已有终止标记的轮次。
    /// 每轮消息取 turn 的 `TurnState::view_messages()`，不从 `final_text` 合成消息。
    /// 会话日志或 `turns` 需要加载的 turn 日志损坏时返回 `Err`（fail-closed）。
    async fn session_view(&self, session: &str) -> Result<SessionView, String>;
    /// 保存会话摘要。`covered_turns` 是累计被覆盖的 turn。
    async fn save_session_summary(
        &self,
        lease: &Lease,
        session: &str,
        summary: &str,
        covered_turns: &[String],
        tokens_before: u64,
        usage: Option<Usage>,
    ) -> Result<(), String>;
    async fn activate_skill(
        &self,
        lease: &Lease,
        session: &str,
        skill: &ActiveSkill,
    ) -> Result<(), String>;
    async fn deactivate_skill(
        &self,
        lease: &Lease,
        session: &str,
        name: &str,
    ) -> Result<(), String>;
}

/// 长期记忆端口。实现方负责持久化、冲突与过期判断。
#[async_trait]
pub trait Memory: Send + Sync {
    /// 返回与查询相关且未过期、未被取代的记忆，按相关度排序。
    /// `session` 与 `project` 用于隔离 session/project 作用域；user 作用域全局可见。
    async fn recall(
        &self,
        query: &str,
        session: &str,
        project: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, String>;
    async fn remember(&self, write: MemoryWrite) -> Result<MemoryRecord, String>;
    async fn forget(&self, id: &str) -> Result<bool, String>;
}

/// Skill 目录端口。`load` 返回正文快照，供会话激活事件保存。
#[async_trait]
pub trait SkillCatalog: Send + Sync {
    /// 常驻的 Skill 目录文本。没有 Skill 时返回空串。
    fn catalog_prompt(&self) -> String;
    async fn load(&self, name: &str) -> Result<ActiveSkill, String>;
    /// Skill 是否被配置禁用。禁用属于静态状态，目录不列出，加载被拒绝。
    fn is_disabled(&self, _name: &str) -> bool {
        false
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    /// 给模型看的一句话说明。
    fn description(&self) -> &str;
    /// 参数 JSON Schema。没有参数时返回 `{"type":"object"}`。
    fn parameters(&self) -> Value;
    /// 模型能不能看到并调用这个工具。默认 `Model`。
    fn access(&self) -> ToolAccess {
        ToolAccess::Model
    }
    fn class(&self, args: &Value, ctx: &ToolCtx<'_>) -> ExecClass;
    async fn call(&self, ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError>;
}

/// 面向模型的工具视图。只列出并执行对模型公开的工具。
#[async_trait]
pub trait Toolbox: Send + Sync {
    /// 模型可见的工具声明，按名字排序。
    fn specs(&self) -> Vec<ToolSpec>;
    fn class_of(&self, call: &ToolCall, ctx: &ToolCtx<'_>) -> ExecClass;
    /// 只接受模型可见的调用。模型不可见的工具按未知工具拒绝。
    /// `ToolCall.invalid` 为 `Some` 时调用方应先写错误观察。
    async fn run(&self, ctx: &ToolCtx<'_>, call: ToolCall) -> Result<Value, ToolError>;

    /// 非模型调用入口。默认退化为模型调用入口；支持 Hidden 的实现应覆盖。
    async fn invoke(&self, ctx: &ToolCtx<'_>, call: ToolCall) -> Result<Value, ToolError> {
        self.run(ctx, call).await
    }
}

/// 默认目录解析：相对路径按 `workspace` 拼接，绝对路径原样返回。
/// 这是工具共用的约定，不是权限检查。
pub fn resolve_path(workspace: &Path, path: &str) -> std::path::PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn error_codes_are_stable_and_unique() {
        let kinds = [
            ModelErrorKind::Auth,
            ModelErrorKind::RateLimited,
            ModelErrorKind::Timeout,
            ModelErrorKind::Network,
            ModelErrorKind::Incomplete,
            ModelErrorKind::Server,
            ModelErrorKind::Protocol,
            ModelErrorKind::ContextTooLarge,
            ModelErrorKind::Cancelled,
        ];
        let mut codes = BTreeSet::new();
        for kind in kinds {
            assert!(codes.insert(kind.code()), "duplicate code for {kind:?}");
        }
        assert_eq!(ModelErrorKind::RateLimited.code(), "rate_limited");
        assert_eq!(ModelErrorKind::ContextTooLarge.code(), "context_too_large");
    }

    #[test]
    fn only_recoverable_kinds_are_retryable() {
        assert!(ModelErrorKind::RateLimited.retryable());
        assert!(!ModelErrorKind::ContextTooLarge.retryable());
        assert!(!ModelErrorKind::Protocol.retryable());
        assert!(!ModelErrorKind::Cancelled.retryable());
    }
}
