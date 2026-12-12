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
}

#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    User(String),
    Assistant {
        text: String,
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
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
