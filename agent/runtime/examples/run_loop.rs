//! 进程内跑完一个 turn：脚本模型 + JSONL 存储 + 一个工具。
//! 运行：cargo run -p agent-runtime --example run_loop
use agent_core::{
    ExecClass, Limits, Message, Model, ModelError, ModelRequest, ModelResponse, Outcome, Store,
    Tool, ToolCall, ToolCtx, ToolError, TurnCtx, TurnError, DEFAULT_SYSTEM_PROMPT,
};
use agent_runtime::Runtime;
use agent_store::JsonlStore;
use agent_tools::Registry;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

struct Echo;

#[async_trait]
impl Tool for Echo {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Echo the arguments back."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, _ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError> {
        Ok(json!({ "echo": args }))
    }
}

struct Scripted {
    step: Mutex<u32>,
}

#[async_trait]
impl Model for Scripted {
    async fn complete(&self, request: ModelRequest<'_>) -> Result<ModelResponse, ModelError> {
        let mut step = self.step.lock().unwrap();
        *step += 1;

        if *step == 1 {
            return Ok(ModelResponse {
                text: String::new(),
                reasoning: None,
                thinking: Vec::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".to_owned(),
                    name: "echo".to_owned(),
                    args: json!({ "hi": true }),
                    invalid: None,
                }],
                finish: agent_core::FinishKind::Normal,
                usage: None,
            });
        }

        let last = request
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Tool {
                    outcome: Outcome::Ok(value),
                    ..
                } => Some(value.clone()),
                _ => None,
            });
        Ok(ModelResponse {
            text: format!("received {last:?}"),
            reasoning: None,
            thinking: Vec::new(),
            tool_calls: Vec::new(),
            finish: agent_core::FinishKind::Normal,
            usage: None,
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), TurnError> {
    let root = std::env::temp_dir().join("agent-runtime-demo");
    let _ = std::fs::remove_dir_all(&root);
    let store =
        Arc::new(JsonlStore::open(&root).map_err(|error| TurnError::Store(error.to_string()))?);
    store
        .seed("t1", "s1", "echo something")
        .map_err(TurnError::Store)?;

    let mut registry = Registry::new();
    registry.add(Arc::new(Echo)).unwrap();

    let runtime = Runtime::new(
        store.clone(),
        Arc::new(Scripted {
            step: Mutex::new(0),
        }),
        Arc::new(registry),
        Limits {
            parallel: 4,
            heavy: 1,
            in_flight: 8,
        },
        Duration::from_secs(2),
    );

    let ctx = TurnCtx {
        turn: "t1".to_owned(),
        session: "s1".to_owned(),
        owner: "demo".to_owned(),
        cancel: CancellationToken::new(),
        budget: Duration::from_secs(5),
        call_timeout: Duration::from_secs(2),
        max_steps: 8,
        workspace: root.clone(),
        thinking: None,
        context: Default::default(),
        system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
        system_tokens: 0,
    };

    runtime.run_turn(&ctx).await?;

    let state = store.load("t1").await.unwrap();
    for message in &state.messages {
        match message {
            Message::User { text, .. } => println!("user: {text}"),
            Message::Context(text) => println!("context: {text}"),
            Message::Skill(text) => println!("skill: {text}"),
            Message::Assistant {
                text, tool_calls, ..
            } => {
                println!("assistant: {text:?} calls={tool_calls:?}")
            }
            Message::Tool { call_id, outcome } => println!("tool {call_id}: {outcome:?}"),
        }
    }
    println!("final: {:?}", state.final_text);
    Ok(())
}
