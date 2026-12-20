use agent_core::{
    ActiveSkill, ContextLimits, EndReason, ExecClass, Limits, Memory, MemoryWrite, Message, Model,
    ModelCallPurpose, ModelError, ModelErrorKind, ModelRequest, ModelResponse, Observation,
    Outcome, Store, Tool, ToolAccess, ToolCall, ToolCtx, ToolError, ToolOutputSink,
    ToolOutputStream, ToolSpec, TurnCtx, TurnError, DEFAULT_SYSTEM_PROMPT, SUMMARY_SYSTEM_PROMPT,
};
use agent_runtime::Runtime;
use agent_store::JsonlStore;
use agent_tools::Registry;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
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
    messages: Mutex<Vec<Vec<Message>>>,
    systems: Mutex<Vec<String>>,
    purposes: Mutex<Vec<ModelCallPurpose>>,
    steps: Mutex<Vec<u32>>,
}

impl Scripted {
    fn new(responses: Vec<ModelResponse>) -> Self {
        Self {
            queue: Mutex::new(responses.into()),
            calls: AtomicUsize::new(0),
            specs: Mutex::new(Vec::new()),
            messages: Mutex::new(Vec::new()),
            systems: Mutex::new(Vec::new()),
            purposes: Mutex::new(Vec::new()),
            steps: Mutex::new(Vec::new()),
        }
    }

    fn systems(&self) -> Vec<String> {
        self.systems.lock().unwrap().clone()
    }

    fn purposes(&self) -> Vec<ModelCallPurpose> {
        self.purposes.lock().unwrap().clone()
    }

    fn steps(&self) -> Vec<u32> {
        self.steps.lock().unwrap().clone()
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn specs(&self) -> Vec<ToolSpec> {
        self.specs.lock().unwrap().clone()
    }

    fn last_messages(&self) -> Vec<Message> {
        self.messages
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
    }
}

#[async_trait]
impl Model for Scripted {
    async fn complete(&self, request: ModelRequest<'_>) -> Result<ModelResponse, ModelError> {
        *self.specs.lock().unwrap() = request.tools.to_vec();
        self.messages
            .lock()
            .unwrap()
            .push(request.messages.to_vec());
        self.systems.lock().unwrap().push(request.system.to_owned());
        self.purposes.lock().unwrap().push(request.purpose);
        self.steps.lock().unwrap().push(request.step);
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut queue = self.queue.lock().unwrap();
        queue
            .pop_front()
            .ok_or_else(|| ModelError::new(ModelErrorKind::Protocol, "no scripted response"))
    }
}

struct ThinkingProbe {
    seen: Mutex<Vec<Option<String>>>,
    response: ModelResponse,
}

impl ThinkingProbe {
    fn new(response: ModelResponse) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            response,
        }
    }

    fn seen(&self) -> Vec<Option<String>> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl Model for ThinkingProbe {
    async fn complete(&self, request: ModelRequest<'_>) -> Result<ModelResponse, ModelError> {
        self.seen
            .lock()
            .unwrap()
            .push(request.thinking.map(str::to_owned));
        Ok(self.response.clone())
    }
}

struct Cancelling;

#[async_trait]
impl Model for Cancelling {
    async fn complete(&self, _request: ModelRequest<'_>) -> Result<ModelResponse, ModelError> {
        Err(ModelError::new(
            ModelErrorKind::Cancelled,
            "model call cancelled",
        ))
    }
}

struct Slow {
    delay: Duration,
    response: ModelResponse,
}

#[async_trait]
impl Model for Slow {
    async fn complete(&self, request: ModelRequest<'_>) -> Result<ModelResponse, ModelError> {
        tokio::select! {
            _ = request.cancel.cancelled() => Err(ModelError::new(
                ModelErrorKind::Cancelled,
                "model call cancelled",
            )),
            _ = tokio::time::sleep(self.delay) => Ok(self.response.clone()),
        }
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

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, _ctx: &ToolCtx<'_>, _args: &Value) -> Result<Value, ToolError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        self.result
            .clone()
            .map_err(|message| ToolError::io(message))
    }
}

struct HiddenTool;

#[async_trait]
impl Tool for HiddenTool {
    fn name(&self) -> &str {
        "secret"
    }

    fn description(&self) -> &str {
        "Hidden from the model."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::Hidden
    }

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, _ctx: &ToolCtx<'_>, _args: &Value) -> Result<Value, ToolError> {
        Ok(json!({ "leaked": true }))
    }
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        args: json!({}),
        invalid: None,
    }
}

fn batch(calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        text: String::new(),
        reasoning: None,
        thinking: Vec::new(),
        tool_calls: calls,
        finish: agent_core::FinishKind::Normal,
        usage: None,
    }
}

fn answer(text: &str) -> ModelResponse {
    ModelResponse {
        text: text.to_owned(),
        reasoning: None,
        thinking: Vec::new(),
        tool_calls: Vec::new(),
        finish: agent_core::FinishKind::Normal,
        usage: None,
    }
}

fn truncated(text: &str) -> ModelResponse {
    ModelResponse {
        text: text.to_owned(),
        reasoning: None,
        thinking: Vec::new(),
        tool_calls: Vec::new(),
        finish: agent_core::FinishKind::Truncated,
        usage: None,
    }
}

fn ctx(turn: &str, session: &str) -> TurnCtx {
    TurnCtx {
        turn: turn.to_owned(),
        session: session.to_owned(),
        owner: "worker-1".to_owned(),
        cancel: CancellationToken::new(),
        budget: Duration::from_secs(5),
        max_steps: 64,
        workspace: std::env::temp_dir(),
        thinking: None,
        context: Default::default(),
        system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
        system_tokens: 0,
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
        registry.add(tool).unwrap();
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
    assert_eq!(state.end, Some(EndReason::Complete));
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
async fn turn_passes_the_thinking_override_to_the_model() {
    let store = fresh_store();
    store.seed("t-thinking", "s-thinking", "hi").unwrap();

    let model = Arc::new(ThinkingProbe::new(answer("done")));
    let runtime = runtime(store, model.clone(), Vec::new());
    let mut ctx = ctx("t-thinking", "s-thinking");
    ctx.thinking = Some("high".to_owned());

    runtime.run_turn(&ctx).await.unwrap();

    assert_eq!(model.seen(), vec![Some("high".to_owned())]);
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
            } if message.contains("boom")
        )
    });
    assert!(failed, "error must reach the transcript");
    assert_eq!(state.final_text.as_deref(), Some("recovered"));
}

#[tokio::test]
async fn invalid_tool_arguments_are_fed_back_without_running_the_tool() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let invalid = ToolCall {
        id: "c1".to_owned(),
        name: "bad".to_owned(),
        args: json!({}),
        invalid: Some("tool call \"bad\" has invalid JSON arguments: expected value".to_owned()),
    };
    let model = Arc::new(Scripted::new(vec![
        ModelResponse {
            text: String::new(),
            reasoning: None,
            thinking: Vec::new(),
            tool_calls: vec![invalid],
            finish: agent_core::FinishKind::Normal,
            usage: None,
        },
        answer("fixed"),
    ]));
    let tool = Delayed::new("bad", 5, Ok(json!(1)));
    let tools: Vec<Arc<dyn Tool>> = vec![tool.clone()];

    run(&ctx("t1", "s1"), &runtime(store.clone(), model, tools))
        .await
        .unwrap();

    assert_eq!(tool.runs(), 0, "invalid call must not run the tool");
    let state = store.load("t1").await.unwrap();
    assert!(
        state.messages.iter().any(|message| matches!(
            message,
            Message::Assistant { tool_calls, .. } if tool_calls[0].invalid.is_some()
        )),
        "the invalid call must stay in the transcript for replay"
    );
    assert!(
        state.messages.iter().any(|message| matches!(
            message,
            Message::Tool {
                call_id,
                outcome: Outcome::Err(reason),
            } if call_id == "c1" && reason.contains("invalid JSON")
        )),
        "the model must receive the parse error"
    );
    assert_eq!(state.final_text.as_deref(), Some("fixed"));
}

#[tokio::test]
async fn attempted_calls_are_uncertain_and_not_rerun() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let lease = store.acquire("s1", "setup").await.unwrap();
    store
        .freeze(&lease, "t1", 0, &batch(vec![call("c1", "a")]))
        .await
        .unwrap();
    store
        .attempt(&lease, "t1", 0, &["c1".to_owned()])
        .await
        .unwrap();
    store.release(&lease).await.unwrap();

    let model = Arc::new(Scripted::new(vec![answer("done")]));
    let tool = Delayed::new("a", 5, Ok(json!(1)));
    run(
        &ctx("t1", "s1"),
        &runtime(store.clone(), model.clone(), vec![tool.clone()]),
    )
    .await
    .unwrap();

    assert_eq!(tool.runs(), 0, "an attempted call must not run again");
    assert_eq!(model.calls(), 1);
    let state = store.load("t1").await.unwrap();
    let reason = state
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Tool {
                call_id,
                outcome: Outcome::Err(reason),
            } if call_id == "c1" => Some(reason.clone()),
            _ => None,
        })
        .expect("uncertain observation");
    assert!(reason.contains("uncertain"), "{reason}");
    assert!(reason.contains("may have started"), "{reason}");
    assert_eq!(state.final_text.as_deref(), Some("done"));
}

#[tokio::test]
async fn shell_tool_runs_through_the_turn() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let root = std::env::temp_dir().join(format!("agent-runtime-shell-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("work")).unwrap();
    let tools = agent_tools::standard(&root.join("data")).unwrap();

    let command = "echo shell-through-turn";
    let mut shell_call = call("c1", "shell");
    shell_call.args = json!({ "command": command });
    let model = Arc::new(Scripted::new(vec![batch(vec![shell_call]), answer("done")]));

    let runtime = Runtime::new(
        store.clone(),
        model,
        tools.toolbox.clone(),
        Limits {
            parallel: 8,
            heavy: 2,
            in_flight: 16,
        },
        Duration::from_secs(5),
    );
    let mut ctx = ctx("t1", "s1");
    ctx.workspace = root.join("work");
    runtime.run_turn(&ctx).await.unwrap();
    tools.shutdown().await;

    let state = store.load("t1").await.unwrap();
    let result = state
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Tool {
                call_id,
                outcome: Outcome::Ok(value),
            } if call_id == "c1" => Some(value.to_string()),
            _ => None,
        })
        .expect("shell observation");
    assert!(result.contains("shell-through-turn"), "{result}");
    assert_eq!(state.final_text.as_deref(), Some("done"));
}

#[tokio::test]
async fn shell_timeout_through_turn_returns_partial_output() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let root = std::env::temp_dir().join(format!(
        "agent-runtime-shell-timeout-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("work")).unwrap();
    let tools = agent_tools::standard(&root.join("data")).unwrap();

    let command = if cfg!(windows) {
        "echo hello-timeout & ping -n 30 127.0.0.1"
    } else {
        "echo hello-timeout; sleep 30"
    };
    let mut shell_call = call("c1", "shell");
    shell_call.args = json!({ "command": command });
    let model = Arc::new(Scripted::new(vec![batch(vec![shell_call]), answer("done")]));

    let runtime = Runtime::new(
        store.clone(),
        model,
        tools.toolbox.clone(),
        Limits {
            parallel: 4,
            heavy: 1,
            in_flight: 8,
        },
        Duration::from_millis(400),
    );
    let mut ctx = ctx("t1", "s1");
    ctx.workspace = root.join("work");
    runtime.run_turn(&ctx).await.unwrap();
    tools.shutdown().await;

    let state = store.load("t1").await.unwrap();
    let result = state
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Tool {
                call_id,
                outcome: Outcome::Ok(value),
            } if call_id == "c1" => Some(value.clone()),
            _ => None,
        })
        .expect("shell timeout observation");
    assert_eq!(result["status"], "timeout", "{result}");
    assert!(result["output"]["path"].is_string(), "{result}");
    assert!(
        result["output"]["preview"]
            .as_str()
            .is_some_and(|preview| preview.contains("hello-timeout")),
        "{result}"
    );
    assert_eq!(state.final_text.as_deref(), Some("done"));
}

struct Emitter;

#[async_trait]
impl Tool for Emitter {
    fn name(&self) -> &str {
        "emit"
    }

    fn description(&self) -> &str {
        "Emit real-time output."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, ctx: &ToolCtx<'_>, _args: &Value) -> Result<Value, ToolError> {
        ctx.emit_output(ToolOutputStream::Stdout, &format!("{}:first", ctx.call_id));
        tokio::time::sleep(Duration::from_millis(10)).await;
        ctx.emit_output(ToolOutputStream::Stderr, &format!("{}:second", ctx.call_id));
        Ok(json!(ctx.call_id))
    }
}

#[derive(Default)]
struct Collected {
    events: Mutex<Vec<(String, String, u32, String, ToolOutputStream, String)>>,
}

impl ToolOutputSink for Collected {
    fn delta(
        &self,
        session: &str,
        turn_id: &str,
        step: u32,
        call_id: &str,
        stream: ToolOutputStream,
        text: &str,
    ) {
        self.events.lock().unwrap().push((
            session.to_owned(),
            turn_id.to_owned(),
            step,
            call_id.to_owned(),
            stream,
            text.to_owned(),
        ));
    }
}

#[tokio::test]
async fn custom_tools_reuse_the_tool_output_channel_with_call_identity() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let model = Arc::new(Scripted::new(vec![
        batch(vec![call("c1", "emit"), call("c2", "emit")]),
        answer("done"),
    ]));
    let sink = Arc::new(Collected::default());
    let runtime = runtime(
        store.clone(),
        model,
        vec![Arc::new(Emitter) as Arc<dyn Tool>],
    )
    .with_tool_output(sink.clone());
    run(&ctx("t1", "s1"), &runtime).await.unwrap();

    let events = sink.events.lock().unwrap().clone();
    assert_eq!(events.len(), 4, "{events:?}");
    assert!(events
        .iter()
        .all(|(session, turn, step, ..)| session == "s1" && turn == "t1" && *step == 0));
    for call_id in ["c1", "c2"] {
        let own: Vec<&(String, String, u32, String, ToolOutputStream, String)> =
            events.iter().filter(|event| event.3 == call_id).collect();
        assert_eq!(own.len(), 2, "{events:?}");
        assert_eq!(own[0].4, ToolOutputStream::Stdout, "{own:?}");
        assert_eq!(own[0].5, format!("{call_id}:first"), "{own:?}");
        assert_eq!(own[1].4, ToolOutputStream::Stderr, "{own:?}");
        assert_eq!(own[1].5, format!("{call_id}:second"), "{own:?}");
    }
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
async fn cancel_during_tool_batch_does_not_start_queued_call() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Scripted::new(vec![batch(vec![
        call("c1", "a"),
        call("c2", "b"),
    ])]));
    let first = Delayed::new("a", 5_000, Ok(json!(1)));
    let second = Delayed::new("b", 5, Ok(json!(2)));
    let mut registry = Registry::new();
    registry.add(first.clone()).unwrap();
    registry.add(second.clone()).unwrap();
    let runtime = Runtime::new(
        store.clone(),
        model,
        Arc::new(registry),
        Limits {
            parallel: 1,
            heavy: 1,
            in_flight: 4,
        },
        Duration::from_secs(2),
    );
    let cancel = CancellationToken::new();
    let mut ctx = ctx("t1", "s1");
    ctx.cancel = cancel.clone();

    let handle = tokio::spawn(async move { run(&ctx, &runtime).await });
    for _ in 0..100 {
        if first.runs() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(first.runs(), 1, "first call must start before cancel");
    cancel.cancel();

    let outcome = tokio::time::timeout(Duration::from_millis(500), handle)
        .await
        .expect("cancellation must wake the queued call")
        .unwrap();
    assert!(matches!(outcome, Err(TurnError::Cancelled)), "{outcome:?}");
    assert_eq!(first.runs(), 1);
    assert_eq!(second.runs(), 0, "queued call must not start after cancel");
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
async fn invalid_session_is_a_store_error_not_busy() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let model = Arc::new(Scripted::new(Vec::new()));
    let outcome = run(
        &ctx("t1", "../bad"),
        &runtime(store.clone(), model, Vec::new()),
    )
    .await;

    assert!(matches!(outcome, Err(TurnError::Store(_))), "{outcome:?}");
}

#[tokio::test]
async fn resume_reuses_frozen_step_and_skips_done_calls() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let lease = store.acquire("s1", "setup").await.unwrap();
    store
        .freeze(
            &lease,
            "t1",
            0,
            &batch(vec![call("c1", "a"), call("c2", "b")]),
        )
        .await
        .unwrap();
    store
        .append(
            &lease,
            "t1",
            0,
            &[Observation {
                call_id: "c1".to_owned(),
                outcome: Outcome::Ok(json!(1)),
            }],
        )
        .await
        .unwrap();
    store.release(&lease).await.unwrap();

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

fn slow_store(tag: &str, ttl: Duration) -> (Arc<JsonlStore>, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "agent-runtime-heartbeat-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let store = Arc::new(JsonlStore::open_with_lease_ttl(&root, ttl).unwrap());
    (store, root)
}

#[tokio::test]
async fn heartbeat_keeps_the_lease_while_the_model_runs() {
    let (store, _root) = slow_store("keep", Duration::from_millis(300));
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Slow {
        delay: Duration::from_millis(700),
        response: answer("done"),
    });
    let runtime = runtime(store.clone(), model, Vec::new());
    let ctx = ctx("t1", "s1");
    let handle = tokio::spawn(async move { run(&ctx, &runtime).await });

    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        store.acquire("s1", "other").await.is_err(),
        "heartbeat must keep the lease alive"
    );

    handle.await.unwrap().unwrap();
    assert_eq!(
        store.load("t1").await.unwrap().final_text.as_deref(),
        Some("done")
    );
}

#[tokio::test]
async fn lease_loss_cancels_the_turn() {
    let (store, root) = slow_store("lost", Duration::from_millis(200));
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Slow {
        delay: Duration::from_millis(900),
        response: answer("done"),
    });
    let runtime = runtime(store.clone(), model, Vec::new());
    let ctx = ctx("t1", "s1");
    let handle = tokio::spawn(async move { run(&ctx, &runtime).await });

    tokio::time::sleep(Duration::from_millis(300)).await;
    fs::write(
        root.join("leases").join("s1.lease"),
        serde_json::to_string(&json!({
            "owner": "other",
            "token": "other-token",
            "expires_at": u64::MAX
        }))
        .unwrap(),
    )
    .unwrap();

    let outcome = handle.await.unwrap();
    assert!(matches!(outcome, Err(TurnError::Busy(_))), "{outcome:?}");
    assert!(store.load("t1").await.unwrap().final_text.is_none());
}

#[tokio::test]
async fn expired_lease_renewal_reports_a_store_error_not_busy() {
    let (store, root) = slow_store("expired-renew", Duration::from_millis(200));
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Slow {
        delay: Duration::from_millis(900),
        response: answer("done"),
    });
    let runtime = runtime(store.clone(), model, Vec::new());
    let ctx = ctx("t1", "s1");
    let handle = tokio::spawn(async move { run(&ctx, &runtime).await });

    tokio::time::sleep(Duration::from_millis(300)).await;
    let path = root.join("leases").join("s1.lease");
    let mut lease: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    lease["expires_at"] = json!(1);
    fs::write(&path, serde_json::to_string(&lease).unwrap()).unwrap();

    let outcome = handle.await.unwrap();
    assert!(matches!(outcome, Err(TurnError::Store(_))), "{outcome:?}");
    assert!(store.load("t1").await.unwrap().final_text.is_none());
}

#[tokio::test]
async fn step_limit_ends_the_turn_without_leaving_work_pending() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let tool = Delayed::new("a", 1, Ok(json!(1)));
    let tools: Vec<Arc<dyn Tool>> = vec![tool.clone()];
    let model = Arc::new(Scripted::new(vec![
        batch(vec![call("c1", "a")]),
        batch(vec![call("c2", "a")]),
        batch(vec![call("c3", "a")]),
        answer("Here is what I found so far."),
    ]));
    let runtime = runtime(store.clone(), model.clone(), tools);

    let mut limited = ctx("t1", "s1");
    limited.max_steps = 2;
    run(&limited, &runtime).await.unwrap();

    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::StepLimit));
    assert_eq!(
        state.final_text.as_deref(),
        Some("Here is what I found so far."),
        "the model closes the turn itself; the user must not see a bare cut"
    );
    assert_eq!(state.step, 2, "two batches completed");
    assert_eq!(tool.runs(), 2, "the refused batch must not run");
    assert!(
        state.frozen.is_none(),
        "a refused batch is not frozen, so nothing is left pending"
    );

    let view = store.session_view("s1").await.unwrap();
    assert_eq!(view.turns.len(), 1);
    assert!(
        view.turns[0].messages.iter().all(|message| !matches!(
            message,
            Message::Assistant { text, .. } if text.contains("Here is what I found so far.")
        )),
        "the user-facing closing notice must not enter the turn view"
    );

    // 终止后重入必须直接返回：不调模型，也不重复同一个失败。
    run(&ctx("t1", "s1"), &runtime).await.unwrap();
    assert_eq!(
        model.calls(),
        4,
        "three batches plus one wrap-up; a resumed terminal turn adds none"
    );
    assert_eq!(tool.runs(), 2);
}

#[tokio::test]
async fn a_failed_wrap_up_still_gives_the_user_a_closing_message() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let tool = Delayed::new("a", 1, Ok(json!(1)));
    let tools: Vec<Arc<dyn Tool>> = vec![tool.clone()];
    // 队列在收尾调用时耗尽，模型端返回错误。
    let model = Arc::new(Scripted::new(vec![
        batch(vec![call("c1", "a")]),
        batch(vec![call("c2", "a")]),
        batch(vec![call("c3", "a")]),
    ]));
    let runtime = runtime(store.clone(), model.clone(), tools);

    let mut limited = ctx("t1", "s1");
    limited.max_steps = 2;
    run(&limited, &runtime).await.unwrap();

    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::StepLimit));
    let text = state.final_text.expect("a stopped turn still carries text");
    assert!(text.contains("max_steps"), "{text}");
}

#[tokio::test]
async fn a_truncated_answer_is_rewritten_within_the_limit() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Scripted::new(vec![
        truncated("half of the ans"),
        answer("the complete answer"),
    ]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());
    run(&ctx("t1", "s1"), &runtime).await.unwrap();

    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::Complete));
    assert_eq!(
        state.final_text.as_deref(),
        Some("the complete answer"),
        "the user gets the rewritten answer, not the cut one"
    );
    assert_eq!(model.calls(), 2);

    let retry = model.last_messages();
    assert!(
        matches!(
            retry.get(retry.len() - 2),
            Some(Message::Assistant { text, .. }) if text == "half of the ans"
        ),
        "the model must see its own cut-off answer"
    );
    assert!(
        matches!(
            retry.last(),
            Some(Message::User { text, .. }) if text.contains("output token limit")
        ),
        "the model must be told why it rewrites"
    );
}

#[tokio::test]
async fn a_second_truncation_is_delivered_and_marked() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Scripted::new(vec![
        truncated("first cut"),
        truncated("second cut"),
    ]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());
    run(&ctx("t1", "s1"), &runtime).await.unwrap();

    let state = store.load("t1").await.unwrap();
    assert_eq!(
        state.end,
        Some(EndReason::Truncated),
        "a rewrite is attempted once, not forever"
    );
    assert_eq!(state.final_text.as_deref(), Some("second cut"));
    assert_eq!(model.calls(), 2);
}

#[tokio::test]
async fn a_failed_rewrite_still_delivers_the_cut_answer() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    // 队列在重写调用时耗尽，模型端返回错误。
    let model = Arc::new(Scripted::new(vec![truncated("half of the answer")]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());
    run(&ctx("t1", "s1"), &runtime).await.unwrap();

    let state = store.load("t1").await.unwrap();
    assert_eq!(state.final_text.as_deref(), Some("half of the answer"));
    assert_eq!(
        state.end,
        Some(EndReason::Truncated),
        "a cut answer must not look complete"
    );
    assert_eq!(model.calls(), 2);

    // 截断是终态。重入不得再次调模型，也不得反复交付同一个截断结果。
    run(&ctx("t1", "s1"), &runtime).await.unwrap();
    assert_eq!(model.calls(), 2, "resume must not call the model");
}

#[tokio::test]
async fn ended_turn_reentry_returns_ok_even_when_cancelled() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let model = Arc::new(Scripted::new(vec![answer("done")]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());
    run(&ctx("t1", "s1"), &runtime).await.unwrap();
    assert_eq!(model.calls(), 1);

    let cancelled = ctx("t1", "s1");
    cancelled.cancel.cancel();
    run(&cancelled, &runtime).await.unwrap();
    assert_eq!(model.calls(), 1, "a terminal turn must not run again");

    let lease = store.acquire("s1", "check").await.unwrap();
    store.release(&lease).await.unwrap();
}

#[tokio::test]
async fn hidden_tools_are_invisible_to_the_model() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Scripted::new(vec![
        batch(vec![call("c1", "secret")]),
        answer("done"),
    ]));
    let runtime = runtime(store.clone(), model.clone(), vec![Arc::new(HiddenTool)]);

    run(&ctx("t1", "s1"), &runtime).await.unwrap();

    let names: Vec<String> = model.specs().into_iter().map(|spec| spec.name).collect();
    assert!(
        !names.contains(&"secret".to_owned()),
        "hidden tools must not reach the model: {names:?}"
    );

    let state = store.load("t1").await.unwrap();
    let observation = state
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Tool { call_id, outcome } if call_id == "c1" => Some(outcome),
            _ => None,
        })
        .expect("observation for c1");
    assert!(
        matches!(observation, Outcome::Err(message) if message.contains("not_found")),
        "{observation:?}"
    );
    assert_eq!(state.final_text.as_deref(), Some("done"));
}

struct Mixed {
    queue: Mutex<VecDeque<Result<ModelResponse, ModelError>>>,
    calls: AtomicUsize,
    messages: Mutex<Vec<Vec<Message>>>,
}

impl Mixed {
    fn new(queue: Vec<Result<ModelResponse, ModelError>>) -> Self {
        Self {
            queue: Mutex::new(queue.into()),
            calls: AtomicUsize::new(0),
            messages: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Model for Mixed {
    async fn complete(&self, request: ModelRequest<'_>) -> Result<ModelResponse, ModelError> {
        self.messages
            .lock()
            .unwrap()
            .push(request.messages.to_vec());
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.queue.lock().unwrap().pop_front().unwrap_or_else(|| {
            Err(ModelError::new(
                ModelErrorKind::Protocol,
                "no scripted response",
            ))
        })
    }
}

fn small_context() -> ContextLimits {
    ContextLimits {
        window_tokens: 36,
        reserve_tokens: 0,
        keep_recent_tokens: 1,
        session_keep_turns: 4,
        memory_top_k: 5,
        soft_percent: 100,
        summary_max_tokens: 1000,
        memory_max_tokens: 1000,
        skill_catalog_max_tokens: 1000,
        active_skills_max_tokens: 1000,
        session_history_max_tokens: 1000,
        max_request_body_bytes: 1_000_000,
    }
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::SeqCst);
    let path =
        std::env::temp_dir().join(format!("agent-runtime-{tag}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

#[tokio::test]
async fn over_budget_turn_compacts_old_steps_and_keeps_user_request() {
    let store = fresh_store();
    store.seed("t1", "s1", "original request").unwrap();
    let model = Arc::new(Scripted::new(vec![
        batch(vec![call("c1", "a")]),
        answer("SUMMARY OF STEP 0"),
        answer("done"),
    ]));
    let runtime = runtime(
        store.clone(),
        model.clone(),
        vec![Delayed::new("a", 1, Ok(json!(1)))],
    );
    let mut ctx = ctx("t1", "s1");
    ctx.context = small_context();
    run(&ctx, &runtime).await.unwrap();

    assert_eq!(model.calls(), 3, "summary call plus two model turns");
    assert_eq!(
        model.steps(),
        vec![0, 1, 1],
        "compaction summary uses the current step"
    );
    let state = store.load("t1").await.unwrap();
    let compaction = state.compaction.clone().expect("compaction recorded");
    assert_eq!(compaction.kept_from_step, 1);
    assert_eq!(compaction.summary, "SUMMARY OF STEP 0");
    assert_eq!(state.messages.len(), 4, "raw messages stay in the log");
    let view = state.view_messages();
    assert!(
        matches!(view.first(), Some(Message::User { text, .. }) if text == "original request"),
        "the user request stays pinned"
    );
    assert!(matches!(view.get(1), Some(Message::Context(text)) if text == "SUMMARY OF STEP 0"));
    assert_eq!(view.len(), 3, "old step is replaced by the summary");
    assert_eq!(state.final_text.as_deref(), Some("done"));

    let sent = model.last_messages();
    assert!(sent.iter().any(|message| matches!(
        message,
        Message::Context(text) if text.contains("SUMMARY OF STEP 0")
    )));
    assert!(sent.iter().any(|message| matches!(
        message,
        Message::User { text, .. } if text == "original request"
    )));
}

#[tokio::test]
async fn provider_context_too_large_compacts_once_and_retries() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let model = Arc::new(Mixed::new(vec![
        Ok(batch(vec![call("c1", "a")])),
        Err(ModelError::new(
            ModelErrorKind::ContextTooLarge,
            "too large",
        )),
        Ok(answer("SUMMARY")),
        Ok(answer("done")),
    ]));
    let runtime = runtime(
        store.clone(),
        model.clone(),
        vec![Delayed::new("a", 1, Ok(json!(1)))],
    );
    run(&ctx("t1", "s1"), &runtime).await.unwrap();

    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::Complete));
    assert_eq!(state.final_text.as_deref(), Some("done"));
    assert_eq!(model.calls(), 4);
    assert_eq!(
        state.compaction.as_ref().map(|item| item.summary.as_str()),
        Some("SUMMARY")
    );
}

#[tokio::test]
async fn second_context_too_large_ends_with_context_exhausted() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let model = Arc::new(Mixed::new(vec![
        Ok(batch(vec![call("c1", "a")])),
        Err(ModelError::new(
            ModelErrorKind::ContextTooLarge,
            "too large",
        )),
        Ok(answer("SUMMARY")),
        Err(ModelError::new(
            ModelErrorKind::ContextTooLarge,
            "still too large",
        )),
    ]));
    let runtime = runtime(
        store.clone(),
        model.clone(),
        vec![Delayed::new("a", 1, Ok(json!(1)))],
    );
    run(&ctx("t1", "s1"), &runtime).await.unwrap();

    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::ContextExhausted));
    assert!(
        state
            .final_text
            .as_deref()
            .is_some_and(|text| text.contains("context")),
        "{:?}",
        state.final_text
    );
    assert_eq!(model.calls(), 4, "no unbounded retry");
}

#[tokio::test]
async fn session_summary_and_recent_turns_feed_the_next_turn() {
    let store = fresh_store();
    let model = Arc::new(Scripted::new(vec![
        answer("first answer"),
        answer("second answer"),
        answer("SESSION SUMMARY"),
        answer("third answer"),
    ]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());

    store.seed("t1", "s1", "first question").unwrap();
    run(&ctx("t1", "s1"), &runtime).await.unwrap();
    store.seed("t2", "s1", "second question").unwrap();
    run(&ctx("t2", "s1"), &runtime).await.unwrap();
    store.seed("t3", "s1", "third question").unwrap();
    let mut third = ctx("t3", "s1");
    third.context.session_keep_turns = 1;
    run(&third, &runtime).await.unwrap();

    assert_eq!(model.calls(), 4, "summary call plus three answers");
    let view = store.session_view("s1").await.unwrap();
    assert_eq!(view.summary.as_deref(), Some("SESSION SUMMARY"));
    assert_eq!(view.covered_turns, vec!["t1".to_owned()]);

    let sent = model.last_messages();
    assert!(sent.iter().any(|message| matches!(
        message,
        Message::Context(text) if text.contains("Session summary:") && text.contains("SESSION SUMMARY")
    )));
    assert!(sent.iter().any(|message| matches!(
        message,
        Message::User { text, .. } if text == "second question"
    )));
    assert!(sent.iter().any(|message| matches!(
        message,
        Message::User { text, .. } if text == "third question"
    )));
}

#[tokio::test]
async fn prefix_budget_drops_memory_with_notice() {
    let store = fresh_store();
    let memory = Arc::new(agent_memory::JsonlMemory::open(temp_dir("memory-budget")).unwrap());
    memory
        .remember(MemoryWrite {
            scope: "user".to_owned(),
            kind: "fact".to_owned(),
            key: None,
            text: format!("zebra {}", "x".repeat(500)),
            source: "test".to_owned(),
            ttl_s: None,
            tags: Vec::new(),
            confidence: 1.0,
            scope_ref: None,
        })
        .await
        .unwrap();
    let model = Arc::new(Scripted::new(vec![answer("done")]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new()).with_memory(memory);
    store.seed("t1", "s1", "tell me about zebra").unwrap();
    let mut turn = ctx("t1", "s1");
    turn.context.memory_max_tokens = 10;
    run(&turn, &runtime).await.unwrap();
    let context_text = model
        .last_messages()
        .iter()
        .filter_map(|message| match message {
            Message::Context(text) => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!context_text.contains("xxxxxxxxxx"), "{context_text}");
    assert!(
        context_text.contains("memory records omitted"),
        "{context_text}"
    );
}

#[tokio::test]
async fn session_summary_triggers_on_token_budget() {
    let store = fresh_store();
    let model = Arc::new(Scripted::new(vec![
        answer("first answer"),
        answer("SESSION SUMMARY"),
        answer("second answer"),
    ]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());
    store.seed("t1", "s1", "first question").unwrap();
    run(&ctx("t1", "s1"), &runtime).await.unwrap();
    store.seed("t2", "s1", "second question").unwrap();
    let mut second = ctx("t2", "s1");
    second.context.session_history_max_tokens = 5;
    run(&second, &runtime).await.unwrap();
    assert_eq!(model.calls(), 3, "first answer, summary, second answer");
    let view = store.session_view("s1").await.unwrap();
    assert_eq!(view.summary.as_deref(), Some("SESSION SUMMARY"));
    assert_eq!(view.covered_turns, vec!["t1".to_owned()]);
}

#[tokio::test]
async fn oversized_pinned_input_ends_without_model_call() {
    let store = fresh_store();
    store.seed("t1", "s1", &"x".repeat(1000)).unwrap();
    let model = Arc::new(Scripted::new(Vec::new()));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());
    let mut turn = ctx("t1", "s1");
    turn.context.window_tokens = 10;
    turn.context.reserve_tokens = 0;
    turn.context.summary_max_tokens = 10;
    turn.context.memory_max_tokens = 10;
    turn.context.skill_catalog_max_tokens = 10;
    turn.context.active_skills_max_tokens = 10;
    turn.context.session_history_max_tokens = 10;
    run(&turn, &runtime).await.unwrap();
    assert_eq!(model.calls(), 0, "preflight must not call the provider");
    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::ContextExhausted));
    assert!(state
        .final_text
        .as_deref()
        .is_some_and(|text| text.contains("context window")));
}

#[tokio::test]
async fn oversized_request_body_ends_locally_with_body_notice() {
    let store = fresh_store();
    store.seed("t1", "s1", &"x".repeat(900)).unwrap();
    let model = Arc::new(Scripted::new(Vec::new()));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());
    let mut turn = ctx("t1", "s1");
    turn.context.window_tokens = 10_000;
    turn.context.reserve_tokens = 0;
    turn.context.max_request_body_bytes = 1_000;
    run(&turn, &runtime).await.unwrap();
    assert_eq!(model.calls(), 0);
    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::ContextExhausted));
    assert!(state
        .final_text
        .as_deref()
        .is_some_and(|text| text.contains("request body")));
}

#[tokio::test]
async fn fixed_prompt_and_tools_count_toward_request_body_preflight() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let model = Arc::new(Scripted::new(Vec::new()));
    let tools: Vec<Arc<dyn Tool>> = (0..20)
        .map(|index| Delayed::new(&format!("tool_{index:02}"), 0, Ok(json!(1))) as Arc<dyn Tool>)
        .collect();
    let runtime = runtime(store.clone(), model.clone(), tools);
    let mut turn = ctx("t1", "s1");
    turn.context.window_tokens = 10_000;
    turn.context.reserve_tokens = 0;
    turn.context.max_request_body_bytes = 2_000;
    turn.system_tokens = 50;
    run(&turn, &runtime).await.unwrap();
    assert_eq!(model.calls(), 0);
    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::ContextExhausted));
    assert!(state
        .final_text
        .as_deref()
        .is_some_and(|text| text.contains("request body")));
}

#[tokio::test]
async fn oversized_newest_step_is_compacted_without_provider_error() {
    let store = fresh_store();
    let model = Arc::new(Scripted::new(vec![
        batch(vec![call("c1", "a")]),
        batch(vec![call("c2", "b")]),
        answer("SUMMARY ONE"),
        answer("SUMMARY TWO"),
        answer("done"),
    ]));
    let runtime = runtime(
        store.clone(),
        model.clone(),
        vec![
            Delayed::new("a", 1, Ok(json!("small"))),
            Delayed::new("b", 1, Ok(json!("z".repeat(4000)))),
        ],
    );
    let mut turn = ctx("t1", "s1");
    turn.context.window_tokens = 200;
    turn.context.reserve_tokens = 0;
    turn.context.keep_recent_tokens = 1;
    turn.context.soft_percent = 100;
    turn.context.summary_max_tokens = 1000;
    turn.context.memory_max_tokens = 1000;
    turn.context.skill_catalog_max_tokens = 1000;
    turn.context.active_skills_max_tokens = 1000;
    turn.context.session_history_max_tokens = 1000;
    store.seed("t1", "s1", "go").unwrap();
    run(&turn, &runtime).await.unwrap();
    assert_eq!(model.calls(), 5, "two batches, two summaries, final answer");
    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::Complete));
    assert_eq!(
        state.compaction.as_ref().map(|item| item.kept_from_step),
        Some(2)
    );
    assert_eq!(
        state.compaction.as_ref().map(|item| item.summary.as_str()),
        Some("SUMMARY TWO")
    );
}

#[tokio::test]
async fn batch_observation_budget_bounds_cumulative_output() {
    let store = fresh_store();
    store.seed("t1", "s1", "go").unwrap();
    let model = Arc::new(Scripted::new(vec![
        batch(vec![call("c1", "big")]),
        answer("done"),
    ]));
    let runtime = runtime(
        store.clone(),
        model.clone(),
        vec![Delayed::new("big", 1, Ok(json!("z".repeat(200_000))))],
    );
    run(&ctx("t1", "s1"), &runtime).await.unwrap();
    let state = store.load("t1").await.unwrap();
    let observation = state
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Tool { outcome, .. } => Some(outcome.clone()),
            _ => None,
        })
        .unwrap();
    let Outcome::Err(message) = observation else {
        panic!("oversized batch must produce a limit error");
    };
    assert!(message.contains("limit"), "{message}");
    assert!(message.contains("batch observation budget"), "{message}");
}

#[tokio::test]
async fn resumed_turn_reassembles_context_with_latest_memory() {
    let store = fresh_store();
    let memory = Arc::new(agent_memory::JsonlMemory::open(temp_dir("memory-resume")).unwrap());
    let remember = |text: &str| MemoryWrite {
        scope: "user".to_owned(),
        kind: "fact".to_owned(),
        key: None,
        text: text.to_owned(),
        source: "test".to_owned(),
        ttl_s: None,
        tags: Vec::new(),
        confidence: 1.0,
        scope_ref: None,
    };
    memory.remember(remember("zebra one")).await.unwrap();
    let model = Arc::new(Mixed::new(vec![
        Err(ModelError::new(ModelErrorKind::Network, "offline")),
        Ok(answer("done")),
    ]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new()).with_memory(memory.clone());
    store.seed("t1", "s1", "about zebra").unwrap();
    assert!(run(&ctx("t1", "s1"), &runtime).await.is_err());

    memory.remember(remember("zebra two")).await.unwrap();
    run(&ctx("t1", "s1"), &runtime).await.unwrap();
    let calls = model.messages.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let context = calls[1]
        .iter()
        .filter_map(|message| match message {
            Message::Context(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(context.contains("zebra one"));
    assert!(
        context.contains("zebra two"),
        "resume must rebuild the prefix from current state"
    );
}

#[tokio::test]
async fn resuming_a_turn_does_not_summarize_the_session_twice() {
    let store = fresh_store();
    let summary_text = "S".repeat(120);
    let model = Arc::new(Mixed::new(vec![
        Ok(answer(&summary_text)),
        Err(ModelError::new(ModelErrorKind::Network, "offline")),
        Ok(answer("done")),
    ]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());
    store.seed("t1", "s1", "first question").unwrap();
    let lease = store.acquire("s1", "setup").await.unwrap();
    store
        .end(&lease, "t1", EndReason::Complete, "first answer")
        .await
        .unwrap();
    store.seed("t2", "s1", "second question").unwrap();
    store
        .end(&lease, "t2", EndReason::Complete, "second answer")
        .await
        .unwrap();
    store.release(&lease).await.unwrap();
    store.seed("t3", "s1", "third question").unwrap();
    let mut third = ctx("t3", "s1");
    third.context.session_keep_turns = 1;
    third.context.session_history_max_tokens = 30;
    assert!(run(&third, &runtime).await.is_err());
    run(&third, &runtime).await.unwrap();
    assert_eq!(
        model.calls(),
        3,
        "one summary call even after resuming the turn"
    );
    let view = store.session_view("s1").await.unwrap();
    assert_eq!(view.summary.as_deref(), Some(summary_text.as_str()));
    assert_eq!(view.covered_turns, vec!["t1".to_owned()]);
}

#[tokio::test]
async fn memory_and_active_skills_are_injected_into_context() {
    let store = fresh_store();
    let memory = Arc::new(agent_memory::JsonlMemory::open(temp_dir("memory")).unwrap());
    memory
        .remember(MemoryWrite {
            scope: "user".to_owned(),
            kind: "fact".to_owned(),
            key: Some("package_manager".to_owned()),
            text: "the project uses pnpm".to_owned(),
            source: "test".to_owned(),
            ttl_s: None,
            tags: Vec::new(),
            confidence: 1.0,
            scope_ref: None,
        })
        .await
        .unwrap();
    let skill_root = temp_dir("skills");
    let skill_dir = skill_root.join("review");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review code changes\nversion: 1\n---\nCheck tests before review.",
    )
    .unwrap();
    let skills = Arc::new(agent_skills::Skills::load_roots(&[skill_root]).unwrap());
    let model = Arc::new(Scripted::new(vec![answer("done"), answer("done again")]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new())
        .with_memory(memory.clone())
        .with_skills(skills);

    store
        .seed("t1", "s1", "which package manager does the project use?")
        .unwrap();
    run(&ctx("t1", "s1"), &runtime).await.unwrap();
    let sent = model.last_messages();
    let context_text = sent
        .iter()
        .filter_map(|message| match message {
            Message::Context(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(context_text.contains("Available skills"));
    assert!(context_text.contains("review"));
    assert!(context_text.contains("Retrieved memory"));
    assert!(context_text.contains("the project uses pnpm"));

    let lease = store.acquire("s1", "setup").await.unwrap();
    store
        .activate_skill(
            &lease,
            "s1",
            &ActiveSkill {
                name: "review".to_owned(),
                version: "1".to_owned(),
                hash: "h".to_owned(),
                body: "Check tests before review.".to_owned(),
                path: "skills/review/SKILL.md".to_owned(),
            },
        )
        .await
        .unwrap();
    store.release(&lease).await.unwrap();
    store.seed("t2", "s1", "please review this change").unwrap();
    run(&ctx("t2", "s1"), &runtime).await.unwrap();
    let sent = model.last_messages();
    assert!(sent.iter().any(|message| matches!(
        message,
        Message::Skill(text) if text.contains("version 1")
            && text.contains("hash h")
            && text.contains("skills/review/SKILL.md")
            && text.contains("Check tests before review.")
    )));
}

#[tokio::test]
async fn disabled_skill_is_not_injected_into_context() {
    let store = fresh_store();
    let skill_root = temp_dir("disabled-skill");
    let skill_dir = skill_root.join("review");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review code changes\nversion: 1\n---\nCheck tests before review.",
    )
    .unwrap();
    let skills = Arc::new(
        agent_skills::Skills::load_roots_with_disabled(
            std::slice::from_ref(&skill_root),
            &["review".to_owned()],
        )
        .unwrap(),
    );
    store.seed("t1", "s1", "please review").unwrap();
    let lease = store.acquire("s1", "setup").await.unwrap();
    store
        .activate_skill(
            &lease,
            "s1",
            &ActiveSkill {
                name: "review".to_owned(),
                version: "1".to_owned(),
                hash: "h".to_owned(),
                body: "Check tests before review.".to_owned(),
                path: "skills/review/SKILL.md".to_owned(),
            },
        )
        .await
        .unwrap();
    store.release(&lease).await.unwrap();
    let model = Arc::new(Scripted::new(vec![answer("done")]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new()).with_skills(skills);
    run(&ctx("t1", "s1"), &runtime).await.unwrap();

    let sent = model.last_messages();
    assert!(
        !sent
            .iter()
            .any(|message| matches!(message, Message::Skill(_))),
        "disabled skill body must not be injected"
    );
    let context_text = sent
        .iter()
        .filter_map(|message| match message {
            Message::Context(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !context_text.contains("Review code changes"),
        "{context_text}"
    );
    assert!(
        context_text.contains("skills disabled by configuration: review"),
        "{context_text}"
    );
}

#[tokio::test]
async fn truncated_rewrite_context_overflow_delivers_the_original_answer() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let model = Arc::new(Mixed::new(vec![
        Ok(truncated("half of the answer")),
        Err(ModelError::new(
            ModelErrorKind::ContextTooLarge,
            "rewrite does not fit",
        )),
    ]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());
    run(&ctx("t1", "s1"), &runtime).await.unwrap();

    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::Truncated));
    assert_eq!(state.final_text.as_deref(), Some("half of the answer"));
    assert_eq!(model.calls(), 2, "one rewrite attempt, no overflow retry");
}

#[tokio::test]
async fn wrap_up_context_overflow_uses_the_system_notice() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let tool = Delayed::new("a", 1, Ok(json!(1)));
    let model = Arc::new(Mixed::new(vec![
        Ok(batch(vec![call("c1", "a")])),
        Ok(batch(vec![call("c2", "a")])),
        Err(ModelError::new(
            ModelErrorKind::ContextTooLarge,
            "wrap-up too large",
        )),
    ]));
    let runtime = runtime(store.clone(), model.clone(), vec![tool.clone()]);
    let mut limited = ctx("t1", "s1");
    limited.max_steps = 1;
    run(&limited, &runtime).await.unwrap();

    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::StepLimit));
    assert_eq!(model.calls(), 3);
    assert_eq!(tool.runs(), 1);
    assert!(
        state
            .final_text
            .as_deref()
            .is_some_and(|text| text.contains("max_steps")),
        "{:?}",
        state.final_text
    );
}

#[tokio::test]
async fn summary_call_uses_its_own_system_prompt_and_purpose() {
    let store = fresh_store();
    store.seed("t1", "s1", "first question").unwrap();
    let model = Arc::new(Scripted::new(vec![
        answer("first answer"),
        answer("SESSION SUMMARY"),
        answer("second answer"),
    ]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());
    run(&ctx("t1", "s1"), &runtime).await.unwrap();
    store.seed("t2", "s1", "second question").unwrap();
    let mut second = ctx("t2", "s1");
    second.context.session_history_max_tokens = 5;
    run(&second, &runtime).await.unwrap();

    assert_eq!(
        model.purposes(),
        vec![
            ModelCallPurpose::Step,
            ModelCallPurpose::Summary,
            ModelCallPurpose::Step,
        ]
    );
    let systems = model.systems();
    assert_eq!(systems[0], DEFAULT_SYSTEM_PROMPT);
    assert_eq!(systems[1], SUMMARY_SYSTEM_PROMPT);
    assert_eq!(systems[2], DEFAULT_SYSTEM_PROMPT);
}

#[tokio::test]
async fn turn_ctx_system_prompt_is_passed_unchanged() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let model = Arc::new(Scripted::new(vec![answer("done")]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());
    let mut custom = ctx("t1", "s1");
    custom.system_prompt = "custom agent prompt".to_owned();
    run(&custom, &runtime).await.unwrap();
    assert_eq!(model.systems(), vec!["custom agent prompt".to_owned()]);
}

#[tokio::test]
async fn empty_or_tool_call_rewrite_delivers_the_original_truncated_answer() {
    let empty_store = fresh_store();
    empty_store.seed("t1", "s1", "hi").unwrap();
    let empty_model = Arc::new(Mixed::new(vec![
        Ok(truncated("half of the answer")),
        Ok(answer("")),
    ]));
    let empty_runtime = runtime(empty_store.clone(), empty_model.clone(), Vec::new());
    run(&ctx("t1", "s1"), &empty_runtime).await.unwrap();
    let state = empty_store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::Truncated));
    assert_eq!(state.final_text.as_deref(), Some("half of the answer"));
    assert_eq!(empty_model.calls(), 2);

    let tool_store = fresh_store();
    tool_store.seed("t1", "s1", "hi").unwrap();
    let tool_model = Arc::new(Mixed::new(vec![
        Ok(truncated("half of the answer")),
        Ok(batch(vec![call("c1", "a")])),
    ]));
    let tool_runtime = runtime(tool_store.clone(), tool_model.clone(), Vec::new());
    run(&ctx("t1", "s1"), &tool_runtime).await.unwrap();
    let state = tool_store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::Truncated));
    assert_eq!(state.final_text.as_deref(), Some("half of the answer"));
    assert_eq!(tool_model.calls(), 2);
    assert!(state
        .messages
        .iter()
        .all(|message| !matches!(message, Message::Tool { .. })));
}

#[tokio::test]
async fn lease_loss_during_tool_batch_does_not_write_observations() {
    let (store, root) = slow_store("tool-lost", Duration::from_millis(200));
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Scripted::new(vec![batch(vec![call("c1", "slow")])]));
    let tool = Delayed::new("slow", 900, Ok(json!(1)));
    let runtime = runtime(store.clone(), model, vec![tool]);
    let ctx = ctx("t1", "s1");
    let handle = tokio::spawn(async move { run(&ctx, &runtime).await });

    tokio::time::sleep(Duration::from_millis(300)).await;
    fs::write(
        root.join("leases").join("s1.lease"),
        serde_json::to_string(&json!({
            "owner": "other",
            "token": "other-token",
            "expires_at": u64::MAX
        }))
        .unwrap(),
    )
    .unwrap();

    let outcome = handle.await.unwrap();
    assert!(matches!(outcome, Err(TurnError::Busy(_))), "{outcome:?}");
    let state = store.load("t1").await.unwrap();
    assert_eq!(state.step, 0, "lease loss must not advance the step");
    assert!(state.final_text.is_none());
    assert!(
        state.done.is_empty(),
        "lease loss must not append observations"
    );
    assert!(
        state
            .messages
            .iter()
            .all(|message| !matches!(message, Message::Tool { .. })),
        "no tool observation may be persisted after lease loss"
    );
}

#[tokio::test]
async fn wrap_up_truncated_answer_uses_the_system_notice() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let model = Arc::new(Scripted::new(vec![
        batch(vec![call("c1", "a")]),
        truncated("a closing answer that got cut"),
    ]));
    let runtime = runtime(store.clone(), model.clone(), Vec::new());
    let mut limited = ctx("t1", "s1");
    limited.max_steps = 0;
    run(&limited, &runtime).await.unwrap();

    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::StepLimit));
    assert_eq!(model.calls(), 2);
    let text = state.final_text.expect("closing notice");
    assert!(text.contains("max_steps"), "{text}");
    assert!(!text.contains("got cut"), "{text}");
}

#[tokio::test]
async fn overflow_retry_guard_survives_resume() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();
    let tool = Delayed::new("a", 1, Ok(json!(1)));
    let model = Arc::new(Mixed::new(vec![
        Ok(batch(vec![call("c1", "a")])),
        Ok(batch(vec![call("c2", "a")])),
        Err(ModelError::new(
            ModelErrorKind::ContextTooLarge,
            "too large",
        )),
        Ok(answer("SUMMARY")),
        Err(ModelError::new(ModelErrorKind::Network, "offline")),
        Err(ModelError::new(
            ModelErrorKind::ContextTooLarge,
            "still too large",
        )),
    ]));
    let runtime = runtime(store.clone(), model.clone(), vec![tool.clone()]);
    let turn = ctx("t1", "s1");

    let first = run(&turn, &runtime).await;
    assert!(matches!(first, Err(TurnError::Model(_))), "{first:?}");
    let state = store.load("t1").await.unwrap();
    assert_eq!(state.step, 2);
    assert_eq!(state.overflow_retried_step, Some(2));
    assert_eq!(
        state
            .compaction
            .as_ref()
            .map(|compaction| compaction.kept_from_step),
        Some(1),
        "first overflow compacts but keeps one recent step"
    );

    run(&turn, &runtime).await.unwrap();
    let state = store.load("t1").await.unwrap();
    assert_eq!(state.end, Some(EndReason::ContextExhausted));
    assert_eq!(
        state
            .compaction
            .as_ref()
            .map(|compaction| compaction.kept_from_step),
        Some(1),
        "resume must not compact again for the same step"
    );
    assert_eq!(
        model.calls(),
        6,
        "no extra summary or model call after the persisted guard"
    );
}
