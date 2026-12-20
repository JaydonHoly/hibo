//! 高层 Agent SDK：多轮会话、输入收件箱、插话、事件与恢复。

use crate::Runtime;
use agent_core::{
    estimate_tokens, AcquireError, CompactionTrigger, ContentPart, ContextLimits, Delivery,
    EndReason, HookDecision, Lease, LeaseState, Limits, Memory, Message, Model, ModelCallPurpose,
    ModelDelta, ModelDeltaSink, ModelErrorKind, ModelRequest, ModelResponse, Observation, Outcome,
    Store, Tool, ToolAccess, ToolError, ToolOutputSink, ToolOutputStream, TurnCtx, TurnEnd,
    TurnError, TurnHook, TurnState, TurnStatus, Usage, DEFAULT_SYSTEM_PROMPT,
};
use agent_media::{MediaCaps, MediaStore};
use agent_model::ClientSettings;
use agent_store::{
    ConsumedInput, InputMessage, JsonlStore, PublicEvent, SessionEventRecord,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const LIVE_CAPACITY: usize = 1024;

#[derive(Clone, Debug)]
pub struct ModelConfig {
    pub settings: ClientSettings,
    pub context_window: u64,
    pub input: Vec<String>,
}

impl ModelConfig {
    pub fn accepts(&self, modality: &str) -> bool {
        self.input.iter().any(|item| item == modality)
    }
}

#[derive(Clone, Debug)]
pub struct SkillsAgentConfig {
    pub roots: Vec<PathBuf>,
    pub disabled: Vec<String>,
    pub max_active: usize,
}

#[derive(Clone, Debug)]
pub struct AgentConfig {
    pub data_root: PathBuf,
    pub workspace: PathBuf,
    pub model: ModelConfig,
    pub limits: Limits,
    pub call_timeout: Duration,
    pub batch_budget: Duration,
    pub max_steps: u32,
    pub context: ContextLimits,
    pub system_prompt: String,
    pub tools: BTreeMap<String, ToolAccess>,
    pub skills: Option<SkillsAgentConfig>,
    pub enable_memory: bool,
}

impl AgentConfig {
    pub fn new(
        data_root: impl Into<PathBuf>,
        workspace: impl Into<PathBuf>,
        model: ModelConfig,
    ) -> Self {
        Self {
            data_root: data_root.into(),
            workspace: workspace.into(),
            model,
            limits: Limits {
                parallel: 32,
                heavy: 4,
                in_flight: 512,
            },
            call_timeout: Duration::from_secs(120),
            batch_budget: Duration::from_secs(600),
            max_steps: 128,
            context: ContextLimits::default(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
            tools: BTreeMap::new(),
            skills: None,
            enable_memory: false,
        }
    }

}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UserInput {
    pub text: String,
    #[serde(default)]
    pub attachment_ids: Vec<String>,
}

/// 一次性模型调用的输入。`system` 为空时不发送系统提示词。
#[derive(Clone, Debug)]
pub struct CompletionRequest {
    pub system: String,
    pub prompt: String,
    pub thinking: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MessageReceipt {
    pub message_id: String,
    pub seq: u64,
    pub accepted_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttachmentRecord {
    pub attachment_id: String,
    pub name: String,
    pub media_type: String,
    pub size: u64,
    pub artifact: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnSummary {
    pub turn_id: String,
    pub status: TurnStatus,
    pub steps: u32,
    pub started_at: Option<u64>,
    pub ended_at: Option<u64>,
    pub final_text: Option<String>,
    pub usage: Option<Usage>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnSnapshot {
    pub turn_id: String,
    pub session_id: String,
    pub status: TurnStatus,
    pub steps: u32,
    pub messages: Vec<Message>,
    pub final_text: Option<String>,
    pub end: Option<TurnEnd>,
    pub next_seq: u64,
    pub last_usage: Option<Usage>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlockedInfo {
    pub turn_id: String,
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub active_turn: Option<TurnSnapshot>,
    pub pending_inputs: Vec<InputMessage>,
    pub turns: Vec<TurnSummary>,
    pub blocked: Option<BlockedInfo>,
    pub next_seq: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionRun {
    Idle {
        turns_finished: usize,
    },
    Blocked {
        turn_id: String,
        code: String,
        message: String,
        retryable: bool,
    },
}

#[derive(Clone, Debug)]
pub enum LiveEvent {
    Durable {
        session: String,
        record: SessionEventRecord,
    },
    Delta {
        session: String,
        turn_id: String,
        step: u32,
        attempt: u32,
        delta: ModelDelta,
    },
    ToolOutput {
        session: String,
        turn_id: String,
        step: u32,
        call_id: String,
        stream: ToolOutputStream,
        text: String,
    },
}

#[derive(Clone, Debug)]
pub struct AgentError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl AgentError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            retryable: false,
        }
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_argument", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message)
    }

    pub fn busy(message: impl Into<String>) -> Self {
        Self::new("busy", message).retryable(true)
    }

    pub fn store(message: impl Into<String>) -> Self {
        Self::new("storage_error", message).retryable(true)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message)
    }

    fn from_store_message(session: &str, message: String) -> Self {
        if message.starts_with("idempotency_conflict") {
            Self::new("idempotency_conflict", message)
        } else if message.starts_with("invalid id") || message.starts_with("invalid client_id") {
            Self::new("invalid_argument", format!("{message} (session {session})"))
        } else {
            Self::store(message)
        }
    }
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for AgentError {}

fn err_store(session: &str) -> impl Fn(String) -> AgentError + '_ {
    move |message| AgentError::from_store_message(session, message)
}

pub struct Agent {
    config: AgentConfig,
    store: Arc<JsonlStore>,
    media: MediaStore,
    media_caps: MediaCaps,
    tools: Option<agent_tools::StandardTools>,
    model: Arc<dyn Model>,
    runtime: Runtime,
    live: broadcast::Sender<LiveEvent>,
    active: Mutex<HashMap<String, CancellationToken>>,
    turn_sessions: Arc<Mutex<HashMap<String, String>>>,
    owner: String,
    system_tokens: u64,
}

impl Agent {
    pub fn open(config: AgentConfig) -> Result<Self, AgentError> {
        let model_client = agent_model::Client::new(config.model.settings.clone())
            .map_err(|error| AgentError::new("configuration_error", error.message))?;
        Self::build(config, Arc::new(model_client))
    }

    /// 使用调用方提供的模型实现组装 Agent。用于自定义模型与测试。
    pub fn open_with_model(
        config: AgentConfig,
        model: Arc<dyn Model>,
    ) -> Result<Self, AgentError> {
        Self::build(config, model)
    }

    fn build(config: AgentConfig, model: Arc<dyn Model>) -> Result<Self, AgentError> {
        let store = Arc::new(
            JsonlStore::open(&config.data_root)
                .map_err(|error| AgentError::internal(format!("open store: {error}")))?,
        );
        let media = MediaStore::open(config.data_root.join("attachments"))
            .map_err(|error| AgentError::internal(format!("open media: {error}")))?;
        let media_caps = build_media_caps(&config);
        let memory: Option<Arc<dyn Memory>> = if config.enable_memory {
            let memory = agent_memory::JsonlMemory::open(config.data_root.join("memory"))
                .map_err(|error| AgentError::internal(format!("open memory: {error}")))?;
            Some(Arc::new(memory))
        } else {
            None
        };
        let skills = match &config.skills {
            Some(skills_config) => Some(Arc::new(
                agent_skills::Skills::load_roots_with_disabled(
                    &skills_config.roots,
                    &skills_config.disabled,
                )
                .map_err(|error| AgentError::new("configuration_error", error))?,
            )),
            None => None,
        };
        let mut extra: Vec<Arc<dyn Tool>> = Vec::new();
        let store_dyn: Arc<dyn Store> = store.clone();
        if let (Some(skills), Some(skills_config)) = (&skills, &config.skills) {
            let catalog: Arc<dyn agent_core::SkillCatalog> = skills.clone();
            extra.push(Arc::new(agent_skills::LoadSkillTool::new(
                catalog.clone(),
                store_dyn.clone(),
                skills_config.max_active,
                config.context.active_skills_max_tokens,
            )));
            extra.push(Arc::new(agent_skills::UnloadSkillTool::new(store_dyn)));
            let _ = catalog;
        }
        if let Some(memory) = &memory {
            extra.push(Arc::new(agent_memory::RememberTool::new(memory.clone())));
            extra.push(Arc::new(agent_memory::ForgetTool::new(memory.clone())));
        }
        let standard = agent_tools::standard_with_tools(
            &config.data_root,
            agent_tools::JobLimits::default(),
            extra,
            &config.tools,
        )
        .map_err(|error| AgentError::internal(format!("build tools: {error}")))?;
        let toolbox: Arc<dyn agent_core::Toolbox> = standard.toolbox.clone();
        let (live, _) = broadcast::channel(LIVE_CAPACITY);
        let turn_sessions = Arc::new(Mutex::new(HashMap::new()));
        let observing = Arc::new(ObservingStore {
            inner: store.clone(),
            live: live.clone(),
        });
        let mut runtime = Runtime::new(
            observing,
            model.clone(),
            toolbox,
            config.limits,
            config.call_timeout,
        );
        if let Some(memory) = &memory {
            runtime = runtime.with_memory(memory.clone());
        }
        if let Some(skills) = &skills {
            let catalog: Arc<dyn agent_core::SkillCatalog> = skills.clone();
            runtime = runtime.with_skills(catalog);
        }
        runtime = runtime.with_hook(Arc::new(SessionHook {
            store: store.clone(),
            live: live.clone(),
        }));
        runtime = runtime.with_delta(Arc::new(LiveDeltaSink {
            live: live.clone(),
            turn_sessions: turn_sessions.clone(),
        }));
        runtime = runtime.with_tool_output(Arc::new(LiveToolOutputSink {
            live: live.clone(),
        }));
        let system_tokens = estimate_tokens(&config.system_prompt);
        let owner = format!(
            "agent-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        );
        Ok(Self {
            config,
            store,
            media,
            media_caps,
            tools: Some(standard),
            model,
            runtime,
            live,
            active: Mutex::new(HashMap::new()),
            turn_sessions,
            owner,
            system_tokens,
        })
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    /// 一次性模型调用。复用配置中的模型客户端，不创建会话、Turn、事件或持久数据。
    pub async fn complete_once(
        &self,
        request: CompletionRequest,
    ) -> Result<ModelResponse, AgentError> {
        if request.prompt.trim().is_empty() {
            return Err(AgentError::invalid("prompt is empty"));
        }
        if let Some(level) = request.thinking.as_deref() {
            self.config
                .model
                .settings
                .validate_thinking_override(level)
                .map_err(|error| AgentError::invalid(error.message))?;
        }
        let messages = [Message::User {
            text: request.prompt,
            attachments: Vec::new(),
        }];
        let cancel = CancellationToken::new();
        let turn_id = next_completion_id();
        let model_request = ModelRequest {
            turn_id: &turn_id,
            step: 0,
            purpose: ModelCallPurpose::Utility,
            system: &request.system,
            thinking: request.thinking.as_deref(),
            messages: &messages,
            tools: &[],
            cancel: &cancel,
        };
        self.model.complete(model_request).await.map_err(|error| {
            AgentError::new(error.kind.code(), error.message).retryable(error.kind.retryable())
        })
    }

    pub fn store(&self) -> &Arc<JsonlStore> {
        &self.store
    }

    pub fn media_caps(&self) -> &MediaCaps {
        &self.media_caps
    }

    pub async fn shutdown(&self) {
        if let Some(tools) = &self.tools {
            tools.shutdown().await;
        }
    }

    pub fn live_subscribe(&self) -> broadcast::Receiver<LiveEvent> {
        self.live.subscribe()
    }

    pub fn add_attachment(
        &self,
        name: &str,
        media_type: Option<&str>,
        bytes: &[u8],
    ) -> Result<AttachmentRecord, AgentError> {
        if bytes.is_empty() {
            return Err(AgentError::invalid("attachment is empty"));
        }
        let part = self
            .media
            .ingest(name, media_type, bytes, &self.media_caps)
            .map_err(|error| AgentError::new("invalid_argument", error.to_string()))?;
        let artifact = artifact_of(&part).to_owned();
        let stem = Path::new(&artifact)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| AgentError::internal("attachment artifact has no file name"))?;
        let attachment_id = format!("att_{stem}");
        let record = AttachmentRecord {
            attachment_id: attachment_id.clone(),
            name: name.to_owned(),
            media_type: media_type_of(&part).to_owned(),
            size: bytes.len() as u64,
            artifact,
        };
        let refs = self.config.data_root.join("attachments").join("refs");
        std::fs::create_dir_all(&refs)
            .map_err(|error| AgentError::internal(format!("create attachment refs: {error}")))?;
        let stored = StoredAttachment {
            record: record.clone(),
            part,
        };
        let path = refs.join(format!("{attachment_id}.json"));
        let text = serde_json::to_string(&stored)
            .map_err(|error| AgentError::internal(format!("serialize attachment: {error}")))?;
        std::fs::write(&path, text)
            .map_err(|error| AgentError::internal(format!("write attachment ref: {error}")))?;
        Ok(record)
    }

    fn resolve_input(&self, input: &UserInput) -> Result<Vec<ContentPart>, AgentError> {
        let mut parts = Vec::with_capacity(input.attachment_ids.len());
        for id in &input.attachment_ids {
            let valid = !id.is_empty()
                && id.len() <= 128
                && id
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'));
            if !valid {
                return Err(AgentError::invalid(format!("invalid attachment id: {id}")));
            }
            let path = self
                .config
                .data_root
                .join("attachments")
                .join("refs")
                .join(format!("{id}.json"));
            let text = std::fs::read_to_string(&path)
                .map_err(|_| AgentError::invalid(format!("unknown attachment: {id}")))?;
            let stored: StoredAttachment = serde_json::from_str(&text)
                .map_err(|error| AgentError::invalid(format!("bad attachment {id}: {error}")))?;
            parts.push(stored.part);
        }
        Ok(parts)
    }

    pub async fn submit_message(
        &self,
        session: &str,
        client_id: &str,
        delivery: Delivery,
        input: UserInput,
    ) -> Result<MessageReceipt, AgentError> {
        if input.text.trim().is_empty() && input.attachment_ids.is_empty() {
            return Err(AgentError::invalid("message text and attachments are empty"));
        }
        let attachments = self.resolve_input(&input)?;
        let (message, created) = self
            .store
            .submit_input(
                session,
                client_id,
                delivery,
                &input.text,
                &attachments,
            )
            .map_err(err_store(session))?;
        if created {
            let _ = emit_public(
                &self.store,
                &self.live,
                session,
                PublicEvent::MessageAccepted {
                    message_id: message.message_id.clone(),
                    client_id: message.client_id.clone(),
                    delivery: message.delivery,
                    text: message.text.clone(),
                    attachments: message.attachments.clone(),
                },
            );
            if delivery == Delivery::Interrupt {
                if let Some(token) = self.active.lock().unwrap().get(session) {
                    token.cancel();
                }
            }
        }
        Ok(MessageReceipt {
            message_id: message.message_id,
            seq: message.seq,
            accepted_at: message.created_at,
        })
    }

    pub async fn cancel_active_turn(&self, session: &str) -> Result<Option<TurnStatus>, AgentError> {
        if let Some(token) = self.active.lock().unwrap().get(session) {
            token.cancel();
            return Ok(Some(TurnStatus::Running));
        }
        let lease = match self.store.acquire(session, &self.owner).await {
            Ok(lease) => lease,
            Err(AcquireError::Held(owner)) => {
                return Err(AgentError::busy(format!("session held by {owner}")))
            }
            Err(AcquireError::Store(message)) => return Err(AgentError::store(message)),
        };
        let mut last_status = None;
        if let Some((turn_id, state)) = self.unfinished_turn(session).await? {
            last_status = Some(TurnStatus::Canceled);
            self.finish_under_lease(
                session,
                &lease,
                &turn_id,
                &state,
                TurnEnd::Canceled {
                    text: "Turn canceled.".to_owned(),
                },
            )
            .await?;
        } else if let Some(last) = self
            .store
            .session_turns(session)
            .map_err(err_store(session))?
            .last()
            .cloned()
        {
            if let Ok(state) = self.store.load(&last).await {
                last_status = Some(state.status());
            }
        }
        let _ = self.store.release(&lease).await;
        Ok(last_status)
    }

    async fn unfinished_turn(
        &self,
        session: &str,
    ) -> Result<Option<(String, TurnState)>, AgentError> {
        let turns = self
            .store
            .session_turns(session)
            .map_err(err_store(session))?;
        for turn in turns.into_iter().rev() {
            let state = self.store.load(&turn).await.map_err(err_store(session))?;
            if !state.is_terminal() {
                return Ok(Some((turn, state)));
            }
            break;
        }
        Ok(None)
    }

    async fn finish_under_lease(
        &self,
        session: &str,
        lease: &Lease,
        turn_id: &str,
        state: &TurnState,
        end: TurnEnd,
    ) -> Result<(), AgentError> {
        if let Some(frozen) = &state.frozen {
            let missing: Vec<Observation> = frozen
                .tool_calls
                .iter()
                .filter(|call| !state.done.iter().any(|done| done.call_id == call.id))
                .map(|call| Observation {
                    call_id: call.id.clone(),
                    outcome: Outcome::Err(
                        ToolError::cancelled("tool call cancelled before completion").to_string(),
                    ),
                })
                .collect();
            if !missing.is_empty() {
                let _ = self.store.append(lease, turn_id, state.step, &missing).await;
            }
        }
        let wrote = self
            .store
            .finish_turn(lease, turn_id, &end)
            .map_err(err_store(session))?;
        if wrote {
            let _ = emit_public(
                &self.store,
                &self.live,
                session,
                PublicEvent::TurnEnded {
                    turn_id: turn_id.to_owned(),
                    end,
                    usage: state.last_usage,
                },
            );
        }
        Ok(())
    }

    async fn finish_if_unfinished(
        &self,
        session: &str,
        turn_id: &str,
        end: TurnEnd,
    ) -> Result<(), AgentError> {
        let lease = match self.store.acquire(session, &self.owner).await {
            Ok(lease) => lease,
            Err(AcquireError::Held(_)) => return Ok(()),
            Err(AcquireError::Store(message)) => return Err(AgentError::store(message)),
        };
        let result = async {
            let state = self
                .store
                .load(turn_id)
                .await
                .map_err(err_store(session))?;
            if !state.is_terminal() {
                self.finish_under_lease(session, &lease, turn_id, &state, end)
                    .await?;
            }
            Ok(())
        }
        .await;
        let _ = self.store.release(&lease).await;
        result
    }

    pub async fn run_session(&self, session: &str) -> Result<SessionRun, AgentError> {
        let mut turns_finished = 0usize;
        loop {
            let lease = match self.store.acquire(session, &self.owner).await {
                Ok(lease) => lease,
                Err(AcquireError::Held(owner)) => {
                    return Err(AgentError::busy(format!("session held by {owner}")))
                }
                Err(AcquireError::Store(message)) => return Err(AgentError::store(message)),
            };
            if let Some((turn_id, state)) = self.unfinished_turn(session).await? {
                let pending = self
                    .store
                    .pending_inputs(session)
                    .map_err(err_store(session))?;
                if pending
                    .iter()
                    .any(|message| message.delivery == Delivery::Interrupt)
                {
                    let end = TurnEnd::Canceled {
                        text: "Turn canceled by user interrupt.".to_owned(),
                    };
                    self.finish_under_lease(session, &lease, &turn_id, &state, end)
                        .await?;
                    let _ = self.store.release(&lease).await;
                    turns_finished += 1;
                    continue;
                }
                let cancel = CancellationToken::new();
                self.active
                    .lock()
                    .unwrap()
                    .insert(session.to_owned(), cancel.clone());
                self.turn_sessions
                    .lock()
                    .unwrap()
                    .insert(turn_id.clone(), session.to_owned());
                let ctx = TurnCtx {
                    turn: turn_id.clone(),
                    session: state.session.clone(),
                    owner: self.owner.clone(),
                    cancel,
                    budget: self.config.batch_budget,
                    max_steps: self.config.max_steps,
                    workspace: self.config.workspace.clone(),
                    thinking: None,
                    context: self.config.context,
                    system_prompt: self.config.system_prompt.clone(),
                    system_tokens: self.system_tokens,
                };
                let _ = self.store.release(&lease).await;
                let result = self.runtime.run_turn(&ctx).await;
                self.active.lock().unwrap().remove(session);
                match result {
                    Ok(()) => {
                        turns_finished += 1;
                        continue;
                    }
                    Err(TurnError::Cancelled) => {
                        let end = TurnEnd::Canceled {
                            text: "Turn canceled.".to_owned(),
                        };
                        self.finish_if_unfinished(session, &turn_id, end).await?;
                        turns_finished += 1;
                        continue;
                    }
                    Err(TurnError::Model(error)) => {
                        if matches!(error.kind, ModelErrorKind::Auth | ModelErrorKind::Protocol) {
                            let end = TurnEnd::Failed {
                                code: error.kind.code().to_owned(),
                                message: error.message.clone(),
                                text: format!("Turn failed: {}", error.message),
                            };
                            self.finish_if_unfinished(session, &turn_id, end).await?;
                            turns_finished += 1;
                            continue;
                        }
                        let code = error.kind.code().to_owned();
                        let _ = emit_public(
                            &self.store,
                            &self.live,
                            session,
                            PublicEvent::TurnBlocked {
                                turn_id: turn_id.clone(),
                                code: code.clone(),
                                message: error.message.clone(),
                                retryable: true,
                            },
                        );
                        return Ok(SessionRun::Blocked {
                            turn_id,
                            code,
                            message: error.message,
                            retryable: true,
                        });
                    }
                    Err(TurnError::Store(message)) => {
                        let _ = emit_public(
                            &self.store,
                            &self.live,
                            session,
                            PublicEvent::TurnBlocked {
                                turn_id: turn_id.clone(),
                                code: "storage_error".to_owned(),
                                message: message.clone(),
                                retryable: true,
                            },
                        );
                        return Ok(SessionRun::Blocked {
                            turn_id,
                            code: "storage_error".to_owned(),
                            message,
                            retryable: true,
                        });
                    }
                    Err(TurnError::Incomplete) => {
                        let message = "tool batch incomplete; turn is resumable".to_owned();
                        let _ = emit_public(
                            &self.store,
                            &self.live,
                            session,
                            PublicEvent::TurnBlocked {
                                turn_id: turn_id.clone(),
                                code: "incomplete".to_owned(),
                                message: message.clone(),
                                retryable: true,
                            },
                        );
                        return Ok(SessionRun::Blocked {
                            turn_id,
                            code: "incomplete".to_owned(),
                            message,
                            retryable: true,
                        });
                    }
                    Err(TurnError::Busy(message)) => {
                        let _ = emit_public(
                            &self.store,
                            &self.live,
                            session,
                            PublicEvent::TurnBlocked {
                                turn_id: turn_id.clone(),
                                code: "busy".to_owned(),
                                message: message.clone(),
                                retryable: true,
                            },
                        );
                        return Ok(SessionRun::Blocked {
                            turn_id,
                            code: "busy".to_owned(),
                            message,
                            retryable: true,
                        });
                    }
                }
            }
            let pending = self
                .store
                .pending_inputs(session)
                .map_err(err_store(session))?;
            let Some(message) = pending.into_iter().next() else {
                let _ = self.store.release(&lease).await;
                return Ok(SessionRun::Idle { turns_finished });
            };
            let turn_id = turn_id_for_message(session, &message.message_id);
            let existed = self.store.turn_exists(&turn_id);
            if !existed {
                self.store
                    .create_turn_from_message(&turn_id, &message)
                    .map_err(err_store(session))?;
                let _ = emit_public(
                    &self.store,
                    &self.live,
                    session,
                    PublicEvent::TurnStarted {
                        turn_id: turn_id.clone(),
                        trigger_message_id: Some(message.message_id.clone()),
                    },
                );
            }
            self.turn_sessions
                .lock()
                .unwrap()
                .insert(turn_id.clone(), session.to_owned());
            let consumed = self
                .store
                .consume_input(
                    &lease,
                    session,
                    &ConsumedInput {
                        message_id: message.message_id.clone(),
                        turn_id: turn_id.clone(),
                        kind: "initial".to_owned(),
                        step: None,
                    },
                )
                .map_err(err_store(session))?;
            if consumed {
                let _ = emit_public(
                    &self.store,
                    &self.live,
                    session,
                    PublicEvent::InputConsumed {
                        message_id: message.message_id.clone(),
                        turn_id: turn_id.clone(),
                        kind: "initial".to_owned(),
                        step: None,
                    },
                );
            }
            let _ = self.store.release(&lease).await;
        }
    }

    pub fn session_events(
        &self,
        session: &str,
        after_seq: u64,
    ) -> Result<Vec<SessionEventRecord>, AgentError> {
        self.store
            .session_events(session, after_seq)
            .map_err(err_store(session))
    }

    pub async fn list_turns(&self, session: &str) -> Result<Vec<TurnSummary>, AgentError> {
        let events = self
            .store
            .session_events(session, 0)
            .map_err(err_store(session))?;
        let mut started = HashMap::new();
        let mut ended = HashMap::new();
        for record in &events {
            match &record.event {
                PublicEvent::TurnStarted { turn_id, .. } => {
                    started.insert(turn_id.clone(), record.ts);
                }
                PublicEvent::TurnEnded { turn_id, .. } => {
                    ended.insert(turn_id.clone(), record.ts);
                }
                _ => {}
            }
        }
        let mut summaries = Vec::new();
        for turn in self
            .store
            .session_turns(session)
            .map_err(err_store(session))?
        {
            let state = self.store.load(&turn).await.map_err(err_store(session))?;
            summaries.push(TurnSummary {
                turn_id: turn.clone(),
                status: state.status(),
                steps: state.step,
                started_at: started.get(&turn).copied(),
                ended_at: ended.get(&turn).copied(),
                final_text: state.final_text.clone(),
                usage: state.last_usage,
            });
        }
        Ok(summaries)
    }

    pub async fn session_snapshot(&self, session: &str) -> Result<SessionSnapshot, AgentError> {
        let events = self
            .store
            .session_events(session, 0)
            .map_err(err_store(session))?;
        let next_seq = events.last().map(|record| record.seq).unwrap_or(0);
        let mut blocked: HashMap<String, BlockedInfo> = HashMap::new();
        for record in &events {
            match &record.event {
                PublicEvent::TurnStarted { turn_id, .. } => {
                    blocked.remove(turn_id);
                }
                PublicEvent::TurnEnded { turn_id, .. } => {
                    blocked.remove(turn_id);
                }
                PublicEvent::TurnBlocked {
                    turn_id,
                    code,
                    message,
                    retryable,
                } => {
                    blocked.insert(
                        turn_id.clone(),
                        BlockedInfo {
                            turn_id: turn_id.clone(),
                            code: code.clone(),
                            message: message.clone(),
                            retryable: *retryable,
                        },
                    );
                }
                _ => {}
            }
        }
        let unfinished = self.unfinished_turn(session).await?;
        let active_turn = match &unfinished {
            Some((turn_id, state)) => Some(turn_snapshot_with_id(
                state.clone(),
                turn_id.clone(),
                next_seq,
            )),
            None => None,
        };
        let blocked_info = unfinished
            .as_ref()
            .and_then(|(turn_id, _)| blocked.get(turn_id).cloned());
        let pending_inputs = self
            .store
            .pending_inputs(session)
            .map_err(err_store(session))?;
        let turns = self.list_turns(session).await?;
        Ok(SessionSnapshot {
            session_id: session.to_owned(),
            active_turn,
            pending_inputs,
            turns,
            blocked: blocked_info,
            next_seq,
        })
    }

    pub fn has_pending(&self, session: &str) -> Result<bool, AgentError> {
        Ok(!self
            .store
            .pending_inputs(session)
            .map_err(err_store(session))?
            .is_empty())
    }

    pub fn recoverable_sessions(&self) -> Result<Vec<String>, AgentError> {
        self.store
            .recoverable_sessions()
            .map_err(|message| AgentError::store(message))
    }

    pub fn purge_session_data(&self, session: &str) -> Result<(), AgentError> {
        self.store
            .purge_session_data(session)
            .map_err(err_store(session))
    }
}

fn turn_snapshot_with_id(state: TurnState, turn_id: String, next_seq: u64) -> TurnSnapshot {
    let status = state.status();
    TurnSnapshot {
        turn_id,
        session_id: state.session,
        status,
        steps: state.step,
        messages: state.messages,
        final_text: state.final_text,
        end: state.turn_end,
        next_seq,
        last_usage: state.last_usage,
    }
}

fn artifact_of(part: &ContentPart) -> &str {
    match part {
        ContentPart::Image { artifact, .. }
        | ContentPart::Audio { artifact, .. }
        | ContentPart::File { artifact, .. }
        | ContentPart::Unsupported { artifact, .. } => artifact,
    }
}

fn media_type_of(part: &ContentPart) -> &str {
    match part {
        ContentPart::Image { media_type, .. } | ContentPart::Audio { media_type, .. } => media_type,
        ContentPart::File { .. } => "text/plain",
        ContentPart::Unsupported { kind, .. } => kind,
    }
}

#[derive(Serialize, Deserialize)]
struct StoredAttachment {
    record: AttachmentRecord,
    part: ContentPart,
}

fn build_media_caps(config: &AgentConfig) -> MediaCaps {
    let model = &config.model;
    let defaults = MediaCaps::default();
    let budget = model.settings.max_request_body_bytes as usize;
    let inline = (budget.saturating_sub(64 * 1024) / 2).max(1024);
    let context_text_bytes = usize::try_from(model.context_window.saturating_mul(3) / 2)
        .unwrap_or(usize::MAX)
        .min(defaults.max_text_bytes);
    MediaCaps {
        image: model.accepts("image"),
        audio: model.accepts("audio"),
        max_image_bytes: defaults.max_image_bytes.min(inline),
        max_audio_bytes: defaults.max_audio_bytes.min(inline),
        max_text_bytes: context_text_bytes.min(inline),
        ..defaults
    }
}

fn next_completion_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!(
        "complete-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

fn turn_id_for_message(session: &str, message_id: &str) -> String {
    format!(
        "t_{}",
        stable_hash_hex(&format!("{session}\0{message_id}"))
    )
}

fn stable_hash_hex(text: &str) -> String {
    let mut first: u64 = 0xcbf2_9ce4_8422_2325;
    let mut second: u64 = 0x8422_2325_cbf2_9ce4;
    for (index, byte) in text.bytes().enumerate() {
        first ^= u64::from(byte);
        first = first.wrapping_mul(0x100_0000_01b3);
        second ^= u64::from(byte).wrapping_add(index as u64);
        second = second.wrapping_mul(0x100_0000_01b3);
    }
    format!("{first:016x}{second:016x}")
}

fn emit_public(
    store: &JsonlStore,
    live: &broadcast::Sender<LiveEvent>,
    session: &str,
    event: PublicEvent,
) -> Result<SessionEventRecord, String> {
    let record = store.append_public_event(session, event)?;
    let _ = live.send(LiveEvent::Durable {
        session: session.to_owned(),
        record: record.clone(),
    });
    Ok(record)
}

struct SessionHook {
    store: Arc<JsonlStore>,
    live: broadcast::Sender<LiveEvent>,
}

#[async_trait]
impl TurnHook for SessionHook {
    async fn before_model(
        &self,
        ctx: &TurnCtx,
        state: &TurnState,
        lease: &Lease,
    ) -> Result<HookDecision, TurnError> {
        let pending = self
            .store
            .pending_inputs(&ctx.session)
            .map_err(TurnError::Store)?;
        let mut injected_ids: Vec<String> = state.user_message_ids.clone();
        for input in pending {
            match input.delivery {
                Delivery::Steer => {
                    let inserted = if injected_ids.iter().any(|id| id == &input.message_id) {
                        false
                    } else {
                        self.store
                            .inject_user(
                                lease,
                                &ctx.turn,
                                state.step,
                                &input.message_id,
                                &input.text,
                                &input.attachments,
                            )
                            .map_err(TurnError::Store)?
                    };
                    if inserted {
                        injected_ids.push(input.message_id.clone());
                    }
                    let consumed = self
                        .store
                        .consume_input(
                            lease,
                            &ctx.session,
                            &ConsumedInput {
                                message_id: input.message_id.clone(),
                                turn_id: ctx.turn.clone(),
                                kind: "steer".to_owned(),
                                step: Some(state.step),
                            },
                        )
                        .map_err(TurnError::Store)?;
                    if inserted || consumed {
                        let _ = emit_public(
                            &self.store,
                            &self.live,
                            &ctx.session,
                            PublicEvent::InputConsumed {
                                message_id: input.message_id.clone(),
                                turn_id: ctx.turn.clone(),
                                kind: "steer".to_owned(),
                                step: Some(state.step),
                            },
                        );
                    }
                }
                Delivery::Interrupt => return Ok(HookDecision::Cancel),
                Delivery::NextTurn => break,
            }
        }
        Ok(HookDecision::Continue)
    }
}

struct LiveDeltaSink {
    live: broadcast::Sender<LiveEvent>,
    turn_sessions: Arc<Mutex<HashMap<String, String>>>,
}

impl ModelDeltaSink for LiveDeltaSink {
    fn attempt_started(&self, _turn_id: &str, _step: u32, _attempt: u32) {}

    fn delta(&self, turn_id: &str, step: u32, attempt: u32, delta: ModelDelta) {
        let session = self
            .turn_sessions
            .lock()
            .unwrap()
            .get(turn_id)
            .cloned()
            .unwrap_or_default();
        let _ = self.live.send(LiveEvent::Delta {
            session,
            turn_id: turn_id.to_owned(),
            step,
            attempt,
            delta,
        });
    }
}

struct LiveToolOutputSink {
    live: broadcast::Sender<LiveEvent>,
}

impl ToolOutputSink for LiveToolOutputSink {
    fn delta(
        &self,
        session: &str,
        turn_id: &str,
        step: u32,
        call_id: &str,
        stream: ToolOutputStream,
        text: &str,
    ) {
        if text.is_empty() {
            return;
        }
        let _ = self.live.send(LiveEvent::ToolOutput {
            session: session.to_owned(),
            turn_id: turn_id.to_owned(),
            step,
            call_id: call_id.to_owned(),
            stream,
            text: text.to_owned(),
        });
    }
}

struct ObservingStore {
    inner: Arc<JsonlStore>,
    live: broadcast::Sender<LiveEvent>,
}

#[async_trait]
impl Store for ObservingStore {
    async fn acquire(&self, session: &str, owner: &str) -> Result<Lease, AcquireError> {
        self.inner.acquire(session, owner).await
    }

    async fn renew(&self, lease: &Lease) -> Result<(), String> {
        self.inner.renew(lease).await
    }

    async fn lease_state(&self, lease: &Lease) -> Result<LeaseState, String> {
        self.inner.lease_state(lease).await
    }

    fn lease_ttl(&self) -> Duration {
        self.inner.lease_ttl()
    }

    async fn release(&self, lease: &Lease) -> Result<(), String> {
        self.inner.release(lease).await
    }

    async fn load(&self, turn: &str) -> Result<TurnState, String> {
        self.inner.load(turn).await
    }

    async fn freeze(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        response: &ModelResponse,
    ) -> Result<(), String> {
        let already = self
            .inner
            .load(turn)
            .await
            .map(|state| state.frozen.is_some())
            .unwrap_or(false);
        self.inner.freeze(lease, turn, step, response).await?;
        if !already {
            let _ = emit_public(
                &self.inner,
                &self.live,
                &lease.session,
                PublicEvent::ModelCommitted {
                    turn_id: turn.to_owned(),
                    step,
                    finish: response.finish,
                    usage: response.usage,
                    text: response.text.clone(),
                    tool_calls: response.tool_calls.clone(),
                },
            );
            for call in &response.tool_calls {
                let _ = emit_public(
                    &self.inner,
                    &self.live,
                    &lease.session,
                    PublicEvent::ToolCall {
                        turn_id: turn.to_owned(),
                        step,
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        args: call.args.clone(),
                    },
                );
            }
        }
        Ok(())
    }

    async fn attempt(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        calls: &[String],
    ) -> Result<(), String> {
        self.inner.attempt(lease, turn, step, calls).await
    }

    async fn append(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        observations: &[Observation],
    ) -> Result<(), String> {
        let before = self
            .inner
            .load(turn)
            .await
            .map(|state| state.done)
            .unwrap_or_default();
        self.inner.append(lease, turn, step, observations).await?;
        for observation in observations {
            if before
                .iter()
                .any(|done| done.call_id == observation.call_id)
            {
                continue;
            }
            let (ok, code, preview) = outcome_summary(&observation.outcome);
            let _ = emit_public(
                &self.inner,
                &self.live,
                &lease.session,
                PublicEvent::ToolResult {
                    turn_id: turn.to_owned(),
                    step,
                    call_id: observation.call_id.clone(),
                    ok,
                    code,
                    preview,
                },
            );
        }
        Ok(())
    }

    async fn advance(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        expected: usize,
    ) -> Result<bool, String> {
        self.inner.advance(lease, turn, step, expected).await
    }

    async fn end(
        &self,
        lease: &Lease,
        turn: &str,
        reason: EndReason,
        text: &str,
    ) -> Result<(), String> {
        let before = self.inner.load(turn).await;
        let already = before.as_ref().map(|state| state.is_terminal()).unwrap_or(false);
        let usage = before.as_ref().ok().and_then(|state| state.last_usage);
        self.inner.end(lease, turn, reason, text).await?;
        if !already {
            let _ = emit_public(
                &self.inner,
                &self.live,
                &lease.session,
                PublicEvent::TurnEnded {
                    turn_id: turn.to_owned(),
                    end: TurnEnd::Completed {
                        reason,
                        text: text.to_owned(),
                    },
                    usage,
                },
            );
        }
        Ok(())
    }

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
    ) -> Result<(), String> {
        self.inner
            .compact(
                lease,
                turn,
                step,
                kept_from_step,
                summary,
                tokens_before,
                usage,
                trigger,
            )
            .await?;
        let _ = emit_public(
            &self.inner,
            &self.live,
            &lease.session,
            PublicEvent::TurnCompacted {
                turn_id: turn.to_owned(),
                step,
                kept_from_step,
            },
        );
        Ok(())
    }

    async fn mark_session_maintained(&self, lease: &Lease, turn: &str) -> Result<(), String> {
        self.inner.mark_session_maintained(lease, turn).await
    }

    async fn session_view(&self, session: &str) -> Result<agent_core::SessionView, String> {
        self.inner.session_view(session).await
    }

    async fn save_session_summary(
        &self,
        lease: &Lease,
        session: &str,
        summary: &str,
        covered_turns: &[String],
        tokens_before: u64,
        usage: Option<Usage>,
    ) -> Result<(), String> {
        self.inner
            .save_session_summary(
                lease,
                session,
                summary,
                covered_turns,
                tokens_before,
                usage,
            )
            .await
    }

    async fn activate_skill(
        &self,
        lease: &Lease,
        session: &str,
        skill: &agent_core::ActiveSkill,
    ) -> Result<(), String> {
        self.inner.activate_skill(lease, session, skill).await
    }

    async fn deactivate_skill(
        &self,
        lease: &Lease,
        session: &str,
        name: &str,
    ) -> Result<(), String> {
        self.inner.deactivate_skill(lease, session, name).await
    }
}

fn outcome_summary(outcome: &Outcome) -> (bool, Option<String>, String) {
    match outcome {
        Outcome::Ok(value) => {
            let text = value.to_string();
            (true, None, preview(&text))
        }
        Outcome::Err(message) => {
            let code = message
                .split_once(": ")
                .map(|(code, _)| code.to_owned())
                .filter(|code| {
                    matches!(
                        code.as_str(),
                        "invalid_args"
                            | "not_found"
                            | "io"
                            | "timeout"
                            | "cancelled"
                            | "busy"
                            | "crash"
                            | "unavailable"
                            | "uncertain"
                            | "limit"
                    )
                });
            (false, code, preview(message))
        }
        Outcome::Timeout => (false, Some("timeout".to_owned()), "tool timed out".to_owned()),
        Outcome::Cancelled => (
            false,
            Some("cancelled".to_owned()),
            "tool cancelled".to_owned(),
        ),
    }
}

fn preview(text: &str) -> String {
    const LIMIT: usize = 512;
    if text.chars().count() <= LIMIT {
        return text.to_owned();
    }
    text.chars().take(LIMIT).collect()
}
