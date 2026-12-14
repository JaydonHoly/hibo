use agent_core::{
    EndReason, ExecClass, Limits, Message, Model, ModelError, ModelErrorKind, ModelResponse,
    Observation, Outcome, Store, Tool, ToolAccess, ToolCall, ToolCtx, ToolError, ToolSpec, TurnCtx,
    TurnError,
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
}

impl Scripted {
    fn new(responses: Vec<ModelResponse>) -> Self {
        Self {
            queue: Mutex::new(responses.into()),
            calls: AtomicUsize::new(0),
            specs: Mutex::new(Vec::new()),
            messages: Mutex::new(Vec::new()),
        }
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
    async fn complete(
        &self,
        _turn_id: &str,
        _thinking: Option<&str>,
        messages: &[Message],
        tools: &[ToolSpec],
        _cancel: &CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        *self.specs.lock().unwrap() = tools.to_vec();
        self.messages.lock().unwrap().push(messages.to_vec());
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
    async fn complete(
        &self,
        _turn_id: &str,
        thinking: Option<&str>,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _cancel: &CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        self.seen.lock().unwrap().push(thinking.map(str::to_owned));
        Ok(self.response.clone())
    }
}

struct Cancelling;

#[async_trait]
impl Model for Cancelling {
    async fn complete(
        &self,
        _turn_id: &str,
        _thinking: Option<&str>,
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

struct Slow {
    delay: Duration,
    response: ModelResponse,
}

#[async_trait]
impl Model for Slow {
    async fn complete(
        &self,
        _turn_id: &str,
        _thinking: Option<&str>,
        _messages: &[Message],
        _tools: &[ToolSpec],
        cancel: &CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        tokio::select! {
            _ = cancel.cancelled() => Err(ModelError::new(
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
        stop_reason: None,
        usage: None,
    }
}

fn answer(text: &str) -> ModelResponse {
    ModelResponse {
        text: text.to_owned(),
        reasoning: None,
        thinking: Vec::new(),
        tool_calls: Vec::new(),
        stop_reason: None,
        usage: None,
    }
}

fn truncated(text: &str) -> ModelResponse {
    ModelResponse {
        text: text.to_owned(),
        reasoning: None,
        thinking: Vec::new(),
        tool_calls: Vec::new(),
        stop_reason: Some("length".to_owned()),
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
        call_timeout: Duration::from_secs(2),
        max_steps: 64,
        workspace: std::env::temp_dir(),
        thinking: None,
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
            stop_reason: Some("tool_calls".to_owned()),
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
    store
        .freeze("t1", 0, &batch(vec![call("c1", "a")]))
        .await
        .unwrap();
    store.attempt("t1", 0, &["c1".to_owned()]).await.unwrap();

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
        serde_json::to_string(&json!({ "owner": "other", "expires_at": u64::MAX })).unwrap(),
    )
    .unwrap();

    let outcome = handle.await.unwrap();
    assert!(matches!(outcome, Err(TurnError::Busy(_))), "{outcome:?}");
    assert!(store.load("t1").await.unwrap().final_text.is_none());
}

#[tokio::test]
async fn duplicate_call_ids_never_become_a_persisted_batch() {
    let store = fresh_store();
    store.seed("t1", "s1", "hi").unwrap();

    let model = Arc::new(Scripted::new(vec![
        batch(vec![call("dup", "a"), call("dup", "a")]),
        answer("done"),
    ]));
    let tool = Delayed::new("a", 1, Ok(json!(1)));
    let runtime = runtime(store.clone(), model, vec![tool]);

    let error = run(&ctx("t1", "s1"), &runtime).await.unwrap_err();
    assert!(matches!(error, TurnError::Model(_)), "{error:?}");

    let state = store.load("t1").await.unwrap();
    assert!(
        state.frozen.is_none(),
        "a rejected batch must not be frozen; otherwise every resume fails the same way"
    );
    assert!(state.end.is_none(), "the turn stays retryable");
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
            Some(Message::User(text)) if text.contains("output token limit")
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
