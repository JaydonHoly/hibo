use agent_core::{
    ExecClass, Limits, Message, Model, ModelError, ModelErrorKind, ModelResponse, Observation,
    Outcome, Store, Tool, ToolCall, ToolSpec, TurnCtx, TurnError,
};
use agent_runtime::Runtime;
use agent_store::JsonlStore;
use agent_tools::Registry;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

async fn run(ctx: &TurnCtx, runtime: &Runtime) -> Result<(), TurnError> {
    runtime.run_turn(ctx).await
}
struct Scripted {
    queue: Mutex<VecDeque<ModelResponse>>,
    calls: AtomicUsize,
    specs: Mutex<Vec<ToolSpec>>,
}

impl Scripted {
    fn new(responses: Vec<ModelResponse>) -> Self {
        Self {
            queue: Mutex::new(responses.into()),
            calls: AtomicUsize::new(0),
            specs: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn specs(&self) -> Vec<ToolSpec> {
        self.specs.lock().unwrap().clone()
    }
}

#[async_trait]
impl Model for Scripted {
    async fn complete(
        &self,
        _messages: &[Message],
        tools: &[ToolSpec],
        _cancel: &CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        *self.specs.lock().unwrap() = tools.to_vec();
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut queue = self.queue.lock().unwrap();
        queue
            .pop_front()
            .ok_or_else(|| ModelError::new(ModelErrorKind::Protocol, "no scripted response"))
    }
}

struct Cancelling;

#[async_trait]
impl Model for Cancelling {
    async fn complete(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _cancel: &CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        Err(ModelError::new(
            ModelErrorKind::Cancelled,
            "model call cancelled",
        ))
    }
}

struct Delayed {
    name: String,
    delay: Duration,
    result: Result<Value, String>,
    runs: Arc<AtomicUsize>,
}

impl Delayed {
    fn new(name: &str, ms: u64, result: Result<Value, String>) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_owned(),
            delay: Duration::from_millis(ms),
            result,
            runs: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Tool for Delayed {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Run a delayed tool."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn class(&self, _args: &Value) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, _args: &Value) -> Result<Value, String> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        self.result.clone()
    }
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        args: json!({}),
    }
}

fn batch(calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        text: String::new(),
        tool_calls: calls,
    }
}

fn answer(text: &str) -> ModelResponse {
    ModelResponse {
        text: text.to_owned(),
        tool_calls: Vec::new(),
    }
}

fn ctx(turn: &str, session: &str) -> TurnCtx {
    TurnCtx {
        turn: turn.to_owned(),
        session: session.to_owned(),
        owner: "worker-1".to_owned(),
        cancel: CancellationToken::new(),
        budget: Duration::from_secs(5),
    }
}

fn fresh_store() -> Arc<JsonlStore> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!("agent-runtime-turn-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    Arc::new(JsonlStore::open(root).unwrap())
}

fn runtime(store: Arc<JsonlStore>, model: Arc<dyn Model>, tools: Vec<Arc<dyn Tool>>) -> Runtime {
    let mut registry = Registry::new();
    for tool in tools {
        registry.add(tool);
    }
    Runtime::new(
        store,
        model,
        Arc::new(registry),
        Limits {
            parallel: 8,
            heavy: 2,
            in_flight: 16,
        },
        Duration::from_secs(2),
    )
}
#[tokio::test]
async fn multi_step_turn_runs_to_final_answer() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Scripted::new(vec![
        batch(vec![call("c1", "a"), call("c2", "b")]),
        answer("done"),
    ]));
    let tools: Vec<Arc<dyn Tool>> = vec![
        Delayed::new("a", 10, Ok(json!(1))),
        Delayed::new("b", 10, Ok(json!(2))),
    ];

    run(
        &ctx("t1", "s1"),
        &runtime(store.clone(), model.clone(), tools),
    )
    .await
    .unwrap();

    let state = store.load("t1").await.unwrap();
    assert_eq!(state.final_text.as_deref(), Some("done"));
    assert_eq!(
        state.step, 1,
        "one tool batch completed; the final answer is not a step"
    );
    assert_eq!(model.calls(), 2);

    let specs = model.specs();
    let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
    assert_eq!(names, ["a", "b"]);
    assert_eq!(specs[0].description, "Run a delayed tool.");
    assert_eq!(specs[0].parameters, json!({ "type": "object" }));

    let tool_ids: Vec<String> = state
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::Tool { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_ids, vec!["c1", "c2"]);
}

#[tokio::test]
async fn observations_keep_model_order() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Scripted::new(vec![
        batch(vec![call("c1", "a"), call("c2", "b"), call("c3", "c")]),
        answer("done"),
    ]));
    let tools: Vec<Arc<dyn Tool>> = vec![
        Delayed::new("a", 50, Ok(json!(1))),
        Delayed::new("b", 5, Ok(json!(2))),
        Delayed::new("c", 30, Ok(json!(3))),
    ];

    run(&ctx("t1", "s1"), &runtime(store.clone(), model, tools))
        .await
        .unwrap();

    let state = store.load("t1").await.unwrap();
    let tool_ids: Vec<String> = state
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::Tool { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_ids, vec!["c1", "c2", "c3"]);
}

#[tokio::test]
async fn tool_error_is_an_observation() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Scripted::new(vec![
        batch(vec![call("c1", "bad")]),
        answer("recovered"),
    ]));
    let tools: Vec<Arc<dyn Tool>> = vec![Delayed::new("bad", 5, Err("boom".into()))];

    run(&ctx("t1", "s1"), &runtime(store.clone(), model, tools))
        .await
        .unwrap();

    let state = store.load("t1").await.unwrap();
    let failed = state.messages.iter().any(|message| {
        matches!(
            message,
            Message::Tool {
                outcome: Outcome::Err(message),
                ..
            } if message == "boom"
        )
    });
    assert!(failed, "error must reach the transcript");
    assert_eq!(state.final_text.as_deref(), Some("recovered"));
}

#[tokio::test]
async fn cancel_stops_the_turn() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Scripted::new(vec![batch(vec![call("c1", "slow")])]));
    let tools: Vec<Arc<dyn Tool>> = vec![Delayed::new("slow", 5_000, Ok(json!(1)))];

    let cancel = CancellationToken::new();
    let mut ctx = ctx("t1", "s1");
    ctx.cancel = cancel.clone();

    let runtime = runtime(store.clone(), model, tools);
    let handle = tokio::spawn(async move { run(&ctx, &runtime).await });

    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel.cancel();

    let outcome = handle.await.unwrap();
    assert!(matches!(outcome, Err(TurnError::Cancelled)));
}

#[tokio::test]
async fn cancellation_during_the_model_call_ends_the_turn_as_cancelled() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let outcome = run(
        &ctx("t1", "s1"),
        &runtime(store.clone(), Arc::new(Cancelling), Vec::new()),
    )
    .await;

    assert!(matches!(outcome, Err(TurnError::Cancelled)));
    assert!(store.load("t1").await.unwrap().final_text.is_none());
}

#[tokio::test]
async fn second_turn_on_same_session_is_rejected() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    store.acquire("s1", "other-worker").await.unwrap();

    let model = Arc::new(Scripted::new(Vec::new()));
    let outcome = run(&ctx("t1", "s1"), &runtime(store.clone(), model, Vec::new())).await;

    assert!(matches!(outcome, Err(TurnError::Busy(_))));
}

#[tokio::test]
async fn resume_reuses_frozen_step_and_skips_done_calls() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    store
        .freeze("t1", 0, &batch(vec![call("c1", "a"), call("c2", "b")]))
        .await
        .unwrap();
    store
        .append(
            "t1",
            0,
            &[Observation {
                call_id: "c1".to_owned(),
                outcome: Outcome::Ok(json!(1)),
            }],
        )
        .await
        .unwrap();

    let model = Arc::new(Scripted::new(vec![answer("done")]));
    let a = Delayed::new("a", 5, Ok(json!(1)));
    let b = Delayed::new("b", 5, Ok(json!(2)));
    let tools: Vec<Arc<dyn Tool>> = vec![a.clone(), b.clone()];

    run(
        &ctx("t1", "s1"),
        &runtime(store.clone(), model.clone(), tools),
    )
    .await
    .unwrap();

    assert_eq!(
        model.calls(),
        1,
        "frozen step must not call the model again"
    );
    assert_eq!(a.runs(), 0, "completed call must not run again");
    assert_eq!(b.runs(), 1, "missing call must run");

    let state = store.load("t1").await.unwrap();
    assert_eq!(state.final_text.as_deref(), Some("done"));
}
