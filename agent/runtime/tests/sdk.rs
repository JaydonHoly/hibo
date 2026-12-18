//! SDK 门面测试：多轮会话、收件箱、插话、终态、事件与可恢复阻塞。

use agent_core::{
    Delivery, FinishKind, Model, ModelCallPurpose, ModelDeltaSink, ModelError, ModelErrorKind,
    ModelRequest, ModelResponse, TurnEnd, TurnStatus, Usage,
};
use agent_model::{ClientSettings, ModelCompat};
use agent_runtime::{
    Agent, AgentConfig, CompletionRequest, ModelConfig, SessionRun, UserInput,
};
use async_trait::async_trait;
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

fn agent_with_model(tag: &str, model: Arc<dyn Model>) -> (Agent, PathBuf) {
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
