use crate::{ExecClass, Lease, Message, ModelResponse, Observation, ToolCall, TurnState};
use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub struct ModelError(pub String);

/// 模型端口。实现方负责流式累积、重试与供应商协议。
#[async_trait]
pub trait Model: Send + Sync {
    async fn complete(
        &self,
        messages: &[Message],
        tools: &[String],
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
    fn class(&self, args: &Value) -> ExecClass;
    async fn call(&self, args: &Value) -> Result<Value, String>;
}

/// 工具集合端口。Turn 循环只从这里取名、取执行类、执行。
#[async_trait]
pub trait Toolbox: Send + Sync {
    fn names(&self) -> Vec<String>;
    fn class_of(&self, call: &ToolCall) -> ExecClass;
    async fn run(&self, call: ToolCall) -> Result<Value, String>;
}
