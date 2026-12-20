//! SDK 门面测试：多轮会话、收件箱、插话、终态、事件与可恢复阻塞。

use agent_core::{
    Delivery, FinishKind, Model, ModelCallPurpose, ModelDeltaSink, ModelError, ModelErrorKind,
    ModelRequest, ModelResponse, ToolCall, ToolOutputStream, TurnEnd, TurnStatus, Usage,
};
use agent_model::{ClientSettings, ModelCompat};
use agent_runtime::{
    Agent, AgentConfig, CompletionRequest, LiveEvent, ModelConfig, SessionRun, UserInput,
};
use async_trait::async_trait;
use serde_json::json;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone)]
struct Captured {
    system: String,
    thinking: Option<String>,
    purpose: ModelCallPurpose,
    tools: usize,
    messages: Vec<agent_core::Message>,
}

struct Scripted {
    queue: Mutex<VecDeque<Result<ModelResponse, ModelError>>>,
    captured: Mutex<Vec<Captured>>,
    delay: Duration,
}

impl Scripted {
    fn new(responses: Vec<Result<ModelResponse, ModelError>>) -> Self {
        Self {
            queue: Mutex::new(responses.into()),
            captured: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        }
    }

    fn slow(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    fn requests(&self) -> Vec<Vec<agent_core::Message>> {
        self.captured
            .lock()
            .unwrap()
            .iter()
            .map(|captured| captured.messages.clone())
            .collect()
    }

    fn captured(&self) -> Vec<Captured> {
        self.captured.lock().unwrap().clone()
    }
}

#[async_trait]
impl Model for Scripted {
    async fn complete(&self, request: ModelRequest<'_>) -> Result<ModelResponse, ModelError> {
        self.captured.lock().unwrap().push(Captured {
            system: request.system.to_owned(),
            thinking: request.thinking.map(str::to_owned),
            purpose: request.purpose,
            tools: request.tools.len(),
            messages: request.messages.to_vec(),
        });
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let mut queue = self.queue.lock().unwrap();
        queue
            .pop_front()
            .unwrap_or_else(|| Err(ModelError::new(ModelErrorKind::Protocol, "no scripted response")))
    }

    async fn complete_stream(
        &self,
        request: ModelRequest<'_>,
        sink: &dyn ModelDeltaSink,
    ) -> Result<ModelResponse, ModelError> {
        sink.delta(
            request.turn_id,
            request.step,
            1,
            agent_core::ModelDelta {
                text: Some("delta".to_owned()),
                reasoning: None,
            },
        );
        self.complete(request).await
    }
}

fn response(text: &str) -> Result<ModelResponse, ModelError> {
    Ok(ModelResponse {
        text: text.to_owned(),
        reasoning: None,
        thinking: Vec::new(),
        tool_calls: Vec::new(),
        finish: agent_core::FinishKind::Normal,
        usage: None,
    })
}

fn settings() -> ClientSettings {
    ClientSettings {
        provider: "openai-compatible".to_owned(),
        base_url: "http://127.0.0.1:1".to_owned(),
        model: "mock".to_owned(),
        api_key: None,
        timeout_s: 30,
        call_total_timeout_s: 60,
        max_request_body_bytes: 8 * 1024 * 1024,
        reasoning: false,
        thinking: None,
        max_tokens: None,
        compat: ModelCompat::default(),
    }
}

fn config_for(tag: &str) -> (AgentConfig, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "agent-sdk-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let data_root = root.join("data");
    let workspace = root.join("work");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = AgentConfig::new(
        &data_root,
        &workspace,
        ModelConfig {
            settings: settings(),
            context_window: 128_000,
            input: vec!["text".to_owned()],
        },
    );
    (config, root)
}

fn agent_with_model(tag: &str, model: Arc<dyn Model>) -> (Agent, PathBuf) {
    let (config, root) = config_for(tag);
    let agent = Agent::open_with_model(config, model).unwrap();
    (agent, root)
}

#[tokio::test]
async fn multi_turn_session_keeps_context() {
    let model = Arc::new(Scripted::new(vec![response("answer one"), response("answer two")]));
    let (agent, _root) = agent_with_model("multi", model.clone());
    agent
        .submit_message("s1", "c1", Delivery::Steer, UserInput { text: "first".into(), attachment_ids: vec![] })
        .await
        .unwrap();
    assert!(matches!(agent.run_session("s1").await.unwrap(), SessionRun::Idle { turns_finished: 1 }));
    agent
        .submit_message("s1", "c2", Delivery::Steer, UserInput { text: "second".into(), attachment_ids: vec![] })
        .await
        .unwrap();
    let result = agent.run_session("s1").await.unwrap();
    assert!(matches!(result, SessionRun::Idle { turns_finished: 1 }));
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].iter().any(|message| matches!(
        message,
        agent_core::Message::Assistant { text, .. } if text == "answer one"
    )));
    let snapshot = agent.session_snapshot("s1").await.unwrap();
    assert_eq!(snapshot.turns.len(), 2);
    assert_eq!(snapshot.turns[0].final_text.as_deref(), Some("answer one"));
    assert_eq!(snapshot.turns[1].final_text.as_deref(), Some("answer two"));
}

#[tokio::test]
async fn steer_merges_into_same_turn_and_is_idempotent() {
    let model = Arc::new(Scripted::new(vec![response("steered")]));
    let (agent, _root) = agent_with_model("steer", model.clone());
    let first = agent
        .submit_message("s1", "c1", Delivery::Steer, UserInput { text: "initial".into(), attachment_ids: vec![] })
        .await
        .unwrap();
    let duplicate = agent
        .submit_message("s1", "c1", Delivery::Steer, UserInput { text: "initial".into(), attachment_ids: vec![] })
        .await
        .unwrap();
    assert_eq!(first.message_id, duplicate.message_id);
    agent
        .submit_message("s1", "c2", Delivery::Steer, UserInput { text: "extra".into(), attachment_ids: vec![] })
        .await
        .unwrap();
    let result = agent.run_session("s1").await.unwrap();
    assert!(matches!(result, SessionRun::Idle { turns_finished: 1 }));
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    let user_texts: Vec<&str> = requests[0]
        .iter()
        .filter_map(|message| match message {
            agent_core::Message::User { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(user_texts, vec!["initial", "extra"]);
    let snapshot = agent.session_snapshot("s1").await.unwrap();
    assert_eq!(snapshot.turns.len(), 1);
    assert_eq!(snapshot.turns[0].status, TurnStatus::Completed);
    let events = agent.session_events("s1", 0).unwrap();
    let seqs: Vec<u64> = events.iter().map(|record| record.seq).collect();
    assert!(seqs.windows(2).all(|pair| pair[1] == pair[0] + 1));
    assert!(events.iter().any(|record| matches!(
        &record.event,
        agent_store::PublicEvent::InputConsumed { kind, .. } if kind == "steer"
    )));
}

#[tokio::test]
async fn interrupt_cancels_active_turn_and_starts_next() {
    let model = Arc::new(
        Scripted::new(vec![response("should not freeze"), response("after interrupt")])
            .slow(Duration::from_millis(250)),
    );
    let (agent, _root) = agent_with_model("interrupt", model);
    let agent = Arc::new(agent);
    agent
        .submit_message("s1", "c1", Delivery::Steer, UserInput { text: "long".into(), attachment_ids: vec![] })
        .await
        .unwrap();
    let runner = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.run_session("s1").await })
    };
    tokio::time::sleep(Duration::from_millis(40)).await;
    agent
        .submit_message("s1", "c2", Delivery::Interrupt, UserInput { text: "new".into(), attachment_ids: vec![] })
        .await
        .unwrap();
    let result = runner.await.unwrap().unwrap();
    assert!(matches!(result, SessionRun::Idle { turns_finished: 2 }));
    let snapshot = agent.session_snapshot("s1").await.unwrap();
    assert_eq!(snapshot.turns.len(), 2);
    assert_eq!(snapshot.turns[0].status, TurnStatus::Canceled);
    assert_eq!(snapshot.turns[1].status, TurnStatus::Completed);
    assert_eq!(snapshot.turns[1].final_text.as_deref(), Some("after interrupt"));
    let canceled_events = agent.session_events("s1", 0).unwrap();
    assert!(canceled_events.iter().any(|record| matches!(
        &record.event,
        agent_store::PublicEvent::TurnEnded { end: TurnEnd::Canceled { .. }, .. }
    )));
}

#[tokio::test]
async fn transient_model_error_blocks_and_resume_finishes() {
    let model = Arc::new(Scripted::new(vec![
        Err(ModelError::new(ModelErrorKind::Network, "offline")),
        response("recovered"),
    ]));
    let (agent, _root) = agent_with_model("blocked", model);
    agent
        .submit_message("s1", "c1", Delivery::Steer, UserInput { text: "hi".into(), attachment_ids: vec![] })
        .await
        .unwrap();
    let result = agent.run_session("s1").await.unwrap();
    assert!(matches!(result, SessionRun::Blocked { code, .. } if code == "network"));
    let snapshot = agent.session_snapshot("s1").await.unwrap();
    assert!(snapshot.blocked.is_some());
    assert_eq!(snapshot.turns[0].status, TurnStatus::Running);
    let result = agent.run_session("s1").await.unwrap();
    assert!(matches!(result, SessionRun::Idle { turns_finished: 1 }));
    let snapshot = agent.session_snapshot("s1").await.unwrap();
    assert!(snapshot.blocked.is_none());
    assert_eq!(snapshot.turns[0].status, TurnStatus::Completed);
    assert_eq!(snapshot.turns[0].final_text.as_deref(), Some("recovered"));
}

#[tokio::test]
async fn auth_error_is_terminal_failed() {
    let model = Arc::new(Scripted::new(vec![Err(ModelError::new(
        ModelErrorKind::Auth,
        "bad key",
    ))]));
    let (agent, _root) = agent_with_model("failed", model);
    agent
        .submit_message("s1", "c1", Delivery::Steer, UserInput { text: "hi".into(), attachment_ids: vec![] })
        .await
        .unwrap();
    let result = agent.run_session("s1").await.unwrap();
    assert!(matches!(result, SessionRun::Idle { turns_finished: 1 }));
    let snapshot = agent.session_snapshot("s1").await.unwrap();
    assert_eq!(snapshot.turns[0].status, TurnStatus::Failed);
    let events = agent.session_events("s1", 0).unwrap();
    assert!(events.iter().any(|record| matches!(
        &record.event,
        agent_store::PublicEvent::TurnEnded { end: TurnEnd::Failed { code, .. }, .. } if code == "auth"
    )));
}

#[tokio::test]
async fn complete_once_calls_model_without_session_state() {
    let model = Arc::new(Scripted::new(vec![Ok(ModelResponse {
        text: "short title".to_owned(),
        reasoning: None,
        thinking: Vec::new(),
        tool_calls: Vec::new(),
        finish: FinishKind::Truncated,
        usage: Some(Usage {
            input_tokens: 12,
            output_tokens: 3,
        }),
    })]));
    let (agent, _root) = agent_with_model("complete", model.clone());
    let response = agent
        .complete_once(CompletionRequest {
            system: "sys".to_owned(),
            prompt: "make a title".to_owned(),
            thinking: Some("off".to_owned()),
        })
        .await
        .unwrap();
    assert_eq!(response.text, "short title");
    assert_eq!(response.finish, FinishKind::Truncated);
    assert_eq!(response.usage.unwrap().input_tokens, 12);
    let captured = model.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].system, "sys");
    assert_eq!(captured[0].thinking.as_deref(), Some("off"));
    assert_eq!(captured[0].purpose, ModelCallPurpose::Utility);
    assert_eq!(captured[0].tools, 0);
    assert_eq!(
        captured[0].messages,
        vec![agent_core::Message::User {
            text: "make a title".to_owned(),
            attachments: Vec::new(),
        }]
    );
    assert!(agent.session_events("s1", 0).unwrap().is_empty());
    assert!(agent.list_turns("s1").await.unwrap().is_empty());
}

#[tokio::test]
async fn complete_once_validates_input_and_maps_model_errors() {
    let model = Arc::new(Scripted::new(vec![Err(ModelError::new(
        ModelErrorKind::RateLimited,
        "slow down",
    ))]));
    let (agent, _root) = agent_with_model("complete-errors", model.clone());
    let error = agent
        .complete_once(CompletionRequest {
            system: String::new(),
            prompt: "  ".to_owned(),
            thinking: None,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, "invalid_argument");
    let error = agent
        .complete_once(CompletionRequest {
            system: String::new(),
            prompt: "hi".to_owned(),
            thinking: Some("bogus".to_owned()),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, "invalid_argument");
    let error = agent
        .complete_once(CompletionRequest {
            system: String::new(),
            prompt: "hi".to_owned(),
            thinking: Some("   ".to_owned()),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, "invalid_argument");
    assert!(model.captured().is_empty());
    let error = agent
        .complete_once(CompletionRequest {
            system: String::new(),
            prompt: "hi".to_owned(),
            thinking: None,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, "rate_limited");
    assert!(error.retryable);
    assert_eq!(model.captured().len(), 1);
}

#[derive(Debug)]
enum ToolEvent {
    Call {
        turn_id: String,
        step: u32,
        call_id: String,
    },
    Output {
        turn_id: String,
        step: u32,
        call_id: String,
        stream: ToolOutputStream,
        text: String,
    },
    Result {
        turn_id: String,
        step: u32,
        call_id: String,
        ok: bool,
        code: Option<String>,
        preview: String,
    },
}

fn tool_events(live: Vec<LiveEvent>) -> Vec<ToolEvent> {
    let mut events = Vec::new();
    for event in live {
        match event {
            LiveEvent::Durable { record, .. } => match record.event {
                agent_store::PublicEvent::ToolCall {
                    turn_id,
                    step,
                    call_id,
                    ..
                } => events.push(ToolEvent::Call {
                    turn_id,
                    step,
                    call_id,
                }),
                agent_store::PublicEvent::ToolResult {
                    turn_id,
                    step,
                    call_id,
                    ok,
                    code,
                    preview,
                } => events.push(ToolEvent::Result {
                    turn_id,
                    step,
                    call_id,
                    ok,
                    code,
                    preview,
                }),
                _ => {}
            },
            LiveEvent::ToolOutput {
                turn_id,
                step,
                call_id,
                stream,
                text,
                ..
            } => events.push(ToolEvent::Output {
                turn_id,
                step,
                call_id,
                stream,
                text,
            }),
            LiveEvent::Delta { .. } => {}
        }
    }
    events
}

fn shell_call(id: &str, command: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: "shell".to_owned(),
        args: json!({ "command": command }),
        invalid: None,
    }
}

fn tool_batch(calls: Vec<ToolCall>) -> Result<ModelResponse, ModelError> {
    Ok(ModelResponse {
        text: String::new(),
        reasoning: None,
        thinking: Vec::new(),
        tool_calls: calls,
        finish: FinishKind::Normal,
        usage: None,
    })
}

fn drain_live(rx: &mut tokio::sync::broadcast::Receiver<LiveEvent>) -> Vec<LiveEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn shell_output_deltas_are_ordered_attributed_and_end_with_results() {
    let long_command = if cfg!(windows) {
        "echo out-one & echo err-one 1>&2 & ping -n 2 127.0.0.1 >nul & echo out-two"
    } else {
        "echo out-one; echo err-one >&2; sleep 0.2; echo out-two"
    };
    let model = Arc::new(Scripted::new(vec![
        tool_batch(vec![
            shell_call("c1", long_command),
            shell_call("c2", "echo second-call"),
        ]),
        response("done"),
    ]));
    let (agent, _root) = agent_with_model("tool-output-order", model);
    let mut rx = agent.live_subscribe();
    agent
        .submit_message(
            "s1",
            "m1",
            Delivery::Steer,
            UserInput {
                text: "run".into(),
                attachment_ids: vec![],
            },
        )
        .await
        .unwrap();
    let result = agent.run_session("s1").await.unwrap();
    assert!(matches!(result, SessionRun::Idle { turns_finished: 1 }));
    let events = tool_events(drain_live(&mut rx));

    let call_indices: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| matches!(event, ToolEvent::Call { .. }).then_some(index))
        .collect();
    let output_indices: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| matches!(event, ToolEvent::Output { .. }).then_some(index))
        .collect();
    let result_indices: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| matches!(event, ToolEvent::Result { .. }).then_some(index))
        .collect();
    assert_eq!(call_indices.len(), 2, "{events:?}");
    assert_eq!(result_indices.len(), 2, "{events:?}");
    assert!(!output_indices.is_empty(), "{events:?}");
    assert!(
        call_indices.iter().all(|index| *index < output_indices[0]),
        "all tool.call events must precede output deltas: {events:?}"
    );
    assert!(
        output_indices
            .iter()
            .all(|index| *index < result_indices[0]),
        "all output deltas must precede tool.result: {events:?}"
    );

    let turn_id = events
        .iter()
        .find_map(|event| match event {
            ToolEvent::Call {
                turn_id, call_id, ..
            } if call_id == "c1" => Some(turn_id.clone()),
            _ => None,
        })
        .expect("c1 tool.call");
    for event in &events {
        if let ToolEvent::Call {
            turn_id: event_turn,
            step,
            ..
        }
        | ToolEvent::Result {
            turn_id: event_turn,
            step,
            ..
        } = event
        {
            assert_eq!(event_turn, &turn_id, "{events:?}");
            assert_eq!(*step, 0, "{events:?}");
        }
    }
    let mut c1_stdout = String::new();
    let mut c1_stderr = String::new();
    let mut c2_stdout = String::new();
    for event in &events {
        if let ToolEvent::Output {
            turn_id: event_turn,
            step,
            call_id,
            stream,
            text,
        } = event
        {
            assert_eq!(event_turn, &turn_id, "{events:?}");
            assert_eq!(*step, 0, "{events:?}");
            match (call_id.as_str(), stream) {
                ("c1", ToolOutputStream::Stdout) => c1_stdout.push_str(text),
                ("c1", ToolOutputStream::Stderr) => c1_stderr.push_str(text),
                ("c2", ToolOutputStream::Stdout) => c2_stdout.push_str(text),
                other => panic!("unexpected output routing {other:?}: {events:?}"),
            }
        }
    }
    assert!(c1_stdout.contains("out-one"), "{c1_stdout:?}");
    assert!(c1_stdout.contains("out-two"), "{c1_stdout:?}");
    assert!(c1_stderr.contains("err-one"), "{c1_stderr:?}");
    assert!(c2_stdout.contains("second-call"), "{c2_stdout:?}");

    let mut results = std::collections::HashMap::new();
    for event in &events {
        if let ToolEvent::Result {
            call_id,
            ok,
            code,
            preview,
            ..
        } = event
        {
            results.insert(call_id.clone(), (*ok, code.clone(), preview.clone()));
        }
    }
    let (ok, code, preview) = results.get("c1").expect("c1 result");
    assert!(*ok, "{preview}");
    assert!(code.is_none(), "{code:?}");
    assert!(preview.contains("out-one"), "{preview}");
    let (ok, code, preview) = results.get("c2").expect("c2 result");
    assert!(*ok, "{preview}");
    assert!(code.is_none(), "{code:?}");
    assert!(preview.contains("second-call"), "{preview}");
}

#[tokio::test]
async fn failed_tool_emits_result_without_output_deltas() {
    let model = Arc::new(Scripted::new(vec![
        tool_batch(vec![
            shell_call("c1", ""),
            ToolCall {
                id: "c2".to_owned(),
                name: "shell".to_owned(),
                args: json!({ "command": "echo x", "cwd": "dir-that-does-not-exist-hibo" }),
                invalid: None,
            },
        ]),
        response("done"),
    ]));
    let (agent, _root) = agent_with_model("tool-output-error", model);
    let mut rx = agent.live_subscribe();
    agent
        .submit_message(
            "s1",
            "m1",
            Delivery::Steer,
            UserInput {
                text: "run".into(),
                attachment_ids: vec![],
            },
        )
        .await
        .unwrap();
    agent.run_session("s1").await.unwrap();
    let events = tool_events(drain_live(&mut rx));

    assert!(
        events
            .iter()
            .all(|event| !matches!(event, ToolEvent::Output { .. })),
        "{events:?}"
    );
    let result_positions: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| matches!(event, ToolEvent::Result { .. }).then_some(index))
        .collect();
    assert_eq!(result_positions.len(), 2, "{events:?}");
    let mut results = std::collections::HashMap::new();
    for event in &events {
        if let ToolEvent::Result {
            call_id, ok, code, ..
        } = event
        {
            results.insert(call_id.clone(), (*ok, code.clone()));
        }
    }
    assert_eq!(
        results.get("c1"),
        Some(&(false, Some("invalid_args".to_owned()))),
        "{events:?}"
    );
    assert_eq!(
        results.get("c2"),
        Some(&(false, Some("not_found".to_owned()))),
        "{events:?}"
    );
}

#[tokio::test]
async fn cancelled_shell_call_stops_output_and_emits_cancelled_result() {
    let command = if cfg!(windows) {
        "echo streaming-start & ping -n 30 127.0.0.1 >nul"
    } else {
        "echo streaming-start; sleep 30"
    };
    let model = Arc::new(Scripted::new(vec![
        tool_batch(vec![shell_call("c1", command)]),
        response("unused"),
    ]));
    let (agent, _root) = agent_with_model("tool-output-cancel", model);
    let agent = Arc::new(agent);
    let mut rx = agent.live_subscribe();
    agent
        .submit_message(
            "s1",
            "m1",
            Delivery::Steer,
            UserInput {
                text: "run".into(),
                attachment_ids: vec![],
            },
        )
        .await
        .unwrap();
    let runner = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.run_session("s1").await })
    };
    let mut live = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let saw = matches!(
                        &event,
                        LiveEvent::ToolOutput { call_id, text, .. }
                            if call_id == "c1" && text.contains("streaming-start")
                    );
                    live.push(event);
                    if saw {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("live stream closed before shell output")
                }
            }
        }
    })
    .await
    .expect("shell output must stream while the process is still running");

    agent.cancel_active_turn("s1").await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), runner)
        .await
        .expect("runner must stop after cancel")
        .unwrap()
        .unwrap();
    assert!(matches!(result, SessionRun::Idle { turns_finished: 1 }));
    live.extend(drain_live(&mut rx));
    let events = tool_events(live);

    let result_index = events
        .iter()
        .position(|event| {
            matches!(
                event,
                ToolEvent::Result {
                    call_id,
                    ok: false,
                    code: Some(code),
                    ..
                } if call_id == "c1" && code == "cancelled"
            )
        })
        .unwrap_or_else(|| panic!("cancelled tool.result missing: {events:?}"));
    let output_indices: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| {
            matches!(
                event,
                ToolEvent::Output { call_id, .. } if call_id == "c1"
            )
            .then_some(index)
        })
        .collect();
    assert!(!output_indices.is_empty(), "{events:?}");
    assert!(
        output_indices.iter().all(|index| *index < result_index),
        "cancelled call must not emit output after tool.result: {events:?}"
    );
    let ended = agent.session_events("s1", 0).unwrap();
    assert!(ended.iter().any(|record| matches!(
        &record.event,
        agent_store::PublicEvent::TurnEnded {
            end: TurnEnd::Canceled { .. },
            ..
        }
    )));
}

#[tokio::test]
async fn timed_out_shell_call_keeps_deltas_and_final_result() {
    let command = if cfg!(windows) {
        "echo partial-timeout & ping -n 30 127.0.0.1 >nul"
    } else {
        "echo partial-timeout; sleep 30"
    };
    let model = Arc::new(Scripted::new(vec![
        tool_batch(vec![shell_call("c1", command)]),
        response("done"),
    ]));
    let (mut config, _root) = config_for("tool-output-timeout");
    config.call_timeout = Duration::from_millis(500);
    let agent = Agent::open_with_model(config, model).unwrap();
    let mut rx = agent.live_subscribe();
    agent
        .submit_message(
            "s1",
            "m1",
            Delivery::Steer,
            UserInput {
                text: "run".into(),
                attachment_ids: vec![],
            },
        )
        .await
        .unwrap();
    let result = agent.run_session("s1").await.unwrap();
    assert!(matches!(result, SessionRun::Idle { turns_finished: 1 }));
    let events = tool_events(drain_live(&mut rx));

    let result_index = events
        .iter()
        .position(|event| {
            matches!(
                event,
                ToolEvent::Result { call_id, .. } if call_id == "c1"
            )
        })
        .unwrap_or_else(|| panic!("c1 result missing: {events:?}"));
    let output_indices: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| {
            matches!(
                event,
                ToolEvent::Output { call_id, .. } if call_id == "c1"
            )
            .then_some(index)
        })
        .collect();
    assert!(!output_indices.is_empty(), "{events:?}");
    assert!(
        output_indices.iter().all(|index| *index < result_index),
        "timeout output must precede tool.result: {events:?}"
    );
    let output: String = events
        .iter()
        .filter_map(|event| match event {
            ToolEvent::Output {
                call_id,
                stream,
                text,
                ..
            } if call_id == "c1" && *stream == ToolOutputStream::Stdout => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(output.contains("partial-timeout"), "{output:?}");
    let (ok, preview) = events
        .iter()
        .find_map(|event| match event {
            ToolEvent::Result {
                call_id,
                ok,
                preview,
                ..
            } if call_id == "c1" => Some((*ok, preview.clone())),
            _ => None,
        })
        .expect("c1 result");
    assert!(ok, "{preview}");
    assert!(preview.contains("partial-timeout"), "{preview}");
    assert!(preview.contains("timeout"), "{preview}");
}

#[tokio::test]
async fn cancel_active_turn_writes_canceled_terminal() {
    let model = Arc::new(
        Scripted::new(vec![response("late"), response("next")]).slow(Duration::from_millis(250)),
    );
    let (agent, _root) = agent_with_model("cancel", model);
    let agent = Arc::new(agent);
    agent
        .submit_message("s1", "c1", Delivery::Steer, UserInput { text: "long".into(), attachment_ids: vec![] })
        .await
        .unwrap();
    let runner = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.run_session("s1").await })
    };
    tokio::time::sleep(Duration::from_millis(40)).await;
    agent.cancel_active_turn("s1").await.unwrap();
    let result = runner.await.unwrap().unwrap();
    assert!(matches!(result, SessionRun::Idle { turns_finished: 1 }));
    let snapshot = agent.session_snapshot("s1").await.unwrap();
    assert_eq!(snapshot.turns[0].status, TurnStatus::Canceled);
}
