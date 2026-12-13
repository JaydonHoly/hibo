use crate::{ExecClass, Lease, Message, ModelResponse, Observation, ToolCall, TurnState};
use async_trait::async_trait;
use serde_json::Value;
use std::fmt;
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

/// 模型端口。实现方负责供应商协议、流式累积、重试与取消。
#[async_trait]
pub trait Model: Send + Sync {
    async fn complete(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        cancel: &CancellationToken,
    ) -> Result<ModelResponse, ModelError>;
}

/// Turn 状态的唯一所有者。实现方负责持久化、租约与恢复。
#[async_trait]
pub trait Store: Send + Sync {
    async fn acquire(&self, session: &str, owner: &str) -> Result<Lease, String>;
    async fn release(&self, lease: &Lease) -> Result<(), String>;
    async fn load(&self, turn: &str) -> Result<TurnState, String>;
    async fn freeze(&self, turn: &str, step: u32, response: &ModelResponse) -> Result<(), String>;
    async fn append(
        &self,
        turn: &str,
        step: u32,
        observations: &[Observation],
    ) -> Result<(), String>;
    async fn advance(&self, turn: &str, step: u32, expected: usize) -> Result<bool, String>;
    async fn finish(&self, turn: &str, text: &str) -> Result<(), String>;
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    /// 给模型看的一句话说明。
    fn description(&self) -> &str;
    /// 参数 JSON Schema。没有参数时返回 `{"type":"object"}`。
    fn parameters(&self) -> Value;
    fn class(&self, args: &Value) -> ExecClass;
    async fn call(&self, args: &Value) -> Result<Value, String>;
}

/// 工具集合端口。Turn 循环只从这里取声明、取执行类、执行。
#[async_trait]
pub trait Toolbox: Send + Sync {
    /// 当前可用的工具声明，按名字排序。
    fn specs(&self) -> Vec<ToolSpec>;
    fn class_of(&self, call: &ToolCall) -> ExecClass;
    async fn run(&self, call: ToolCall) -> Result<Value, String>;
}
