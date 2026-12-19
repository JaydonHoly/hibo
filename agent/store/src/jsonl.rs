//! JSONL 持久化：一个 turn 一个文件，追加事件，回放得到状态。
//! 写路径在写锁内校验调用方租约；租约不符时不写状态。每次追加后 sync_data。
//! 事件是唯一事实来源；内存里不保存跨请求状态。
use agent_core::{
    AcquireError, ActiveSkill, Compaction, CompactionTrigger, ContentPart, Delivery, EndReason,
    FinishKind, Lease, LeaseState, Message, ModelResponse, Observation, Outcome, SessionView,
    Store, ToolCall, TurnEnd, TurnState, Usage,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LEASE_TTL_MS: u64 = 60_000;
const MAX_LEASE_TTL: Duration = Duration::from_secs(3600);

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    User {
        session: String,
        text: String,
        #[serde(default)]
        attachments: Vec<ContentPart>,
        #[serde(default)]
        message_id: Option<String>,
    },
    /// 运行中通过 steer 并入当前 turn 的用户消息。
    UserMessage {
        message_id: String,
        text: String,
        #[serde(default)]
        attachments: Vec<ContentPart>,
    },
    Frozen {
        step: u32,
        response: ModelResponse,
    },
    /// 执行前登记本批调用。恢复时这些调用视为可能已执行。
    Attempt {
        step: u32,
        calls: Vec<String>,
    },
    Observation {
        step: u32,
        call_id: String,
        outcome: Outcome,
    },
    Advance {
        step: u32,
    },
    /// 终止标记。`text` 是给用户看的结束语。终态只写一次。
    End {
        reason: EndReason,
        text: String,
    },
    /// 完整终态标记，支持 Canceled / Failed。
    Ended {
        end: TurnEnd,
    },
    /// 压缩事件。原始消息保留；模型视图改为摘要加保留 step。
    Compaction {
        step: u32,
        kept_from_step: u32,
        summary: String,
        tokens_before: u64,
        usage: Option<Usage>,
        trigger: CompactionTrigger,
    },
    /// turn 入口会话维护已认领。同一 turn 只写一次。
    SessionMaintained,
}

/// 会话日志事件。turn 日志仍是执行与恢复的事实源；这里记录会话级索引与摘要。
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SessionEvent {
    TurnStarted {
        turn: String,
    },
    TurnEnded {
        turn: String,
        reason: EndReason,
    },
    TurnEndedV2 {
        turn: String,
        end: TurnEnd,
    },
    Summary {
        text: String,
        covered_turns: Vec<String>,
        tokens_before: u64,
        #[serde(default)]
        usage: Option<Usage>,
    },
    SkillActivated {
        skill: ActiveSkill,
    },
    SkillDeactivated {
        name: String,
    },
}

/// 会话输入收件箱中的一条用户消息。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputMessage {
    pub message_id: String,
    pub seq: u64,
    pub session: String,
    pub client_id: String,
    pub delivery: Delivery,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<ContentPart>,
    pub fingerprint: String,
    pub created_at: u64,
}

/// 输入已被某个 Turn 消费的记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumedInput {
    pub message_id: String,
    pub turn_id: String,
    /// `initial` 或 `steer`。
    pub kind: String,
    #[serde(default)]
    pub step: Option<u32>,
}

/// 会话级持久公共事件。用于语言中立协议回放与订阅。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PublicEvent {
    MessageAccepted {
        message_id: String,
        client_id: String,
        delivery: Delivery,
        text: String,
        #[serde(default)]
        attachments: Vec<ContentPart>,
    },
    InputConsumed {
        message_id: String,
        turn_id: String,
        kind: String,
        #[serde(default)]
        step: Option<u32>,
    },
    TurnStarted {
        turn_id: String,
        #[serde(default)]
        trigger_message_id: Option<String>,
    },
    ModelCommitted {
        turn_id: String,
        step: u32,
        finish: FinishKind,
        #[serde(default)]
        usage: Option<Usage>,
        text: String,
        #[serde(default)]
        tool_calls: Vec<ToolCall>,
    },
    ToolCall {
        turn_id: String,
        step: u32,
        call_id: String,
        name: String,
        args: serde_json::Value,
    },
    ToolResult {
        turn_id: String,
        step: u32,
        call_id: String,
        ok: bool,
        #[serde(default)]
        code: Option<String>,
        preview: String,
    },
    TurnCompacted {
        turn_id: String,
        step: u32,
        kept_from_step: u32,
    },
    TurnBlocked {
        turn_id: String,
        code: String,
        message: String,
        retryable: bool,
    },
    TurnEnded {
        turn_id: String,
        end: TurnEnd,
        #[serde(default)]
        usage: Option<Usage>,
    },
}

impl PublicEvent {
    pub fn turn_id(&self) -> Option<&str> {
        match self {
            Self::MessageAccepted { .. } => None,
            Self::InputConsumed { turn_id, .. }
            | Self::TurnStarted { turn_id, .. }
            | Self::ModelCommitted { turn_id, .. }
            | Self::ToolCall { turn_id, .. }
            | Self::ToolResult { turn_id, .. }
            | Self::TurnCompacted { turn_id, .. }
            | Self::TurnBlocked { turn_id, .. }
            | Self::TurnEnded { turn_id, .. } => Some(turn_id),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionEventRecord {
    pub seq: u64,
    pub ts: u64,
    pub event: PublicEvent,
}

#[derive(Serialize, Deserialize)]
struct LeaseFile {
    owner: String,
    #[serde(default)]
    token: String,
    expires_at: u64,
}

pub struct JsonlStore {
    root: PathBuf,
    write: Mutex<()>,
    lease_ttl: Duration,
}

#[derive(Default)]
struct TurnData {
    session: String,
    messages: Vec<Message>,
    step_starts: Vec<usize>,
    compaction: Option<Compaction>,
    last_usage: Option<Usage>,
    overflow_retried_step: Option<u32>,
    session_maintained: bool,
    step: u32,
    frozen: Option<ModelResponse>,
    attempts: Vec<String>,
    done: Vec<Observation>,
    final_text: Option<String>,
    end: Option<EndReason>,
    turn_end: Option<TurnEnd>,
    user_message_ids: Vec<String>,
}

impl TurnData {
    fn apply(&mut self, event: Event) {
        match event {
            Event::User {
                session,
                text,
                attachments,
                message_id,
            } => {
                self.session = session;
                if let Some(message_id) = message_id {
                    self.user_message_ids.push(message_id);
                }
                self.messages.push(Message::User { text, attachments });
            }
            Event::UserMessage {
                message_id,
                text,
                attachments,
            } => {
                if !self.user_message_ids.iter().any(|id| id == &message_id) {
                    self.user_message_ids.push(message_id);
                }
                self.messages.push(Message::User { text, attachments });
            }
            Event::Ended { end } => {
                if self.turn_end.is_none() {
                    self.final_text = Some(end.text().to_owned());
                    self.end = end.reason();
                    self.turn_end = Some(end);
                }
            }
            Event::Frozen { step, response } => {
                if self.frozen.is_none() && self.step == step {
                    let index = step as usize;
                    if self.step_starts.len() <= index {
                        self.step_starts.resize(index + 1, 0);
                    }
                    self.step_starts[index] = self.messages.len();
                    self.last_usage = response.usage;
                    self.frozen = Some(response.clone());
                    self.messages.push(Message::Assistant {
                        text: response.text,
                        reasoning: response.reasoning,
                        thinking: response.thinking,
                        tool_calls: response.tool_calls,
                    });
                }
            }
            Event::Attempt { step, calls } => {
                if self.step == step {
                    for call_id in calls {
                        if !self.attempts.iter().any(|id| id == &call_id) {
                            self.attempts.push(call_id);
                        }
                    }
                }
            }
            Event::Observation {
                step,
                call_id,
                outcome,
            } => {
                if self.step == step && !self.done.iter().any(|done| done.call_id == call_id) {
                    self.done.push(Observation {
                        call_id: call_id.clone(),
                        outcome: outcome.clone(),
                    });
                    self.messages.push(Message::Tool { call_id, outcome });
                }
            }
            Event::SessionMaintained => {
                self.session_maintained = true;
            }
            Event::Advance { step } => {
                if self.step == step {
                    self.step += 1;
                    self.frozen = None;
                    self.attempts.clear();
                    self.done.clear();
                    self.overflow_retried_step = None;
                }
            }
            Event::End { reason, text } => {
                if self.end.is_none() {
                    self.final_text = Some(text.clone());
                    self.end = Some(reason);
                    self.turn_end.get_or_insert(TurnEnd::Completed { reason, text });
                }
            }
            Event::Compaction {
                step,
                kept_from_step,
                summary,
                tokens_before,
                usage,
                trigger,
            } => {
                self.compaction = Some(Compaction {
                    kept_from_step,
                    summary,
                    tokens_before,
                    usage,
                });
                if trigger == CompactionTrigger::OverflowRetry {
                    self.overflow_retried_step = Some(step);
                }
            }
        }
    }
}

#[derive(Default)]
struct SessionData {
    summary: Option<String>,
    covered: Vec<String>,
    ended: Vec<String>,
    skills: BTreeMap<String, ActiveSkill>,
}

impl SessionData {
    fn apply(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::TurnStarted { .. } => {}
            SessionEvent::TurnEnded { turn, .. } | SessionEvent::TurnEndedV2 { turn, .. } => {
                if !self.ended.iter().any(|ended| ended == &turn) {
                    self.ended.push(turn);
                }
            }
            SessionEvent::Summary {
                text,
                covered_turns,
                ..
            } => {
                self.summary = Some(text);
                self.covered = covered_turns;
            }
            SessionEvent::SkillActivated { skill } => {
                self.skills.insert(skill.name.clone(), skill);
            }
            SessionEvent::SkillDeactivated { name } => {
                self.skills.remove(&name);
            }
        }
    }
}

impl JsonlStore {
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        Self::open_with_lease_ttl(root, Duration::from_millis(LEASE_TTL_MS))
    }

    /// 指定租约有效期。运行时使用 60 秒；测试可用更短的值。
    pub fn open_with_lease_ttl(
        root: impl Into<PathBuf>,
        lease_ttl: Duration,
    ) -> std::io::Result<Self> {
        if lease_ttl < Duration::from_millis(1) || lease_ttl > MAX_LEASE_TTL {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "lease ttl must be between 1 millisecond and 3600 seconds",
            ));
        }
        let root = root.into();
        fs::create_dir_all(root.join("turns"))?;
        fs::create_dir_all(root.join("leases"))?;
        fs::create_dir_all(root.join("inbox"))?;
        fs::create_dir_all(root.join("events"))?;
        fs::create_dir_all(root.join("sessions"))?;
        Ok(Self {
            root,
            write: Mutex::new(()),
            lease_ttl,
        })
    }

    fn lease_ttl_ms(&self) -> u64 {
        u64::try_from(self.lease_ttl.as_millis()).unwrap_or(u64::MAX)
    }

    pub fn seed(&self, turn: &str, session: &str, user: &str) -> Result<(), String> {
        self.seed_parts(turn, session, user, &[])
    }

    /// 写入带附件的用户消息。附件是规范化后的表示，由调用方先落 artifact。
    /// 已存在的非空 turn 文件报错；空的残留文件按未创建处理。首写失败删除残留文件。
    pub fn seed_parts(
        &self,
        turn: &str,
        session: &str,
        user: &str,
        attachments: &[ContentPart],
    ) -> Result<(), String> {
        ensure_id(turn)?;
        ensure_id(session)?;
        let _guard = self.write.lock().unwrap();
        let path = self.turn_path(turn);
        match fs::metadata(&path) {
            Ok(metadata) if metadata.len() > 0 => return Err(format!("turn exists: {turn}")),
            Ok(_) => {
                fs::remove_file(&path).map_err(|error| error.to_string())?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        self.create_turn_locked(
            turn,
            &Event::User {
                session: session.to_owned(),
                text: user.to_owned(),
                attachments: attachments.to_vec(),
                message_id: None,
            },
        )?;
        self.append_session_event_locked(
            session,
            &SessionEvent::TurnStarted {
                turn: turn.to_owned(),
            },
        )?;
        Ok(())
    }

    /// 从收件箱消息创建 turn。重复调用同一 turn id 时保持首次写入。
    pub fn create_turn_from_message(&self, turn: &str, message: &InputMessage) -> Result<(), String> {
        ensure_id(turn)?;
        ensure_id(&message.session)?;
        let _guard = self.write.lock().unwrap();
        let path = self.turn_path(turn);
        match fs::metadata(&path) {
            Ok(metadata) if metadata.len() > 0 => return Ok(()),
            Ok(_) => {
                fs::remove_file(&path).map_err(|error| error.to_string())?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        self.create_turn_locked(
            turn,
            &Event::User {
                session: message.session.clone(),
                text: message.text.clone(),
                attachments: message.attachments.clone(),
                message_id: Some(message.message_id.clone()),
            },
        )?;
        let events = self.session_log_events(&message.session)?;
        let has_started = events.iter().any(|event| {
            matches!(
                event,
                SessionEvent::TurnStarted { turn: started } if started == turn
            )
        });
        if !has_started {
            self.append_session_event_locked(
                &message.session,
                &SessionEvent::TurnStarted {
                    turn: turn.to_owned(),
                },
            )?;
        }
        Ok(())
    }

    fn create_turn_locked(&self, turn: &str, event: &Event) -> Result<(), String> {
        let path = self.turn_path(turn);
        let line = serde_json::to_string(event).map_err(|error| error.to_string())?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    format!("turn exists: {turn}")
                } else {
                    error.to_string()
                }
            })?;
        let result = (|| -> std::io::Result<()> {
            writeln!(file, "{line}")?;
            file.sync_data()
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&path);
            return Err(error.to_string());
        }
        Ok(())
    }

    fn turn_path(&self, turn: &str) -> PathBuf {
        self.root.join("turns").join(format!("{turn}.jsonl"))
    }

    fn session_path(&self, session: &str) -> PathBuf {
        self.root.join("sessions").join(format!("{session}.jsonl"))
    }

    fn append_session_event_locked(
        &self,
        session: &str,
        event: &SessionEvent,
    ) -> Result<(), String> {
        fs::create_dir_all(self.root.join("sessions")).map_err(|error| error.to_string())?;
        let line = serde_json::to_string(event).map_err(|error| error.to_string())?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.session_path(session))
            .map_err(|error| error.to_string())?;
        writeln!(file, "{}", line).map_err(|error| error.to_string())?;
        file.sync_data().map_err(|error| error.to_string())
    }

    fn session_log_events(&self, session: &str) -> Result<Vec<SessionEvent>, String> {
        ensure_id(session)?;
        let text = match fs::read_to_string(self.session_path(session)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.to_string()),
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line).map_err(|error| format!("bad session event: {error}"))
            })
            .collect()
    }

    fn fold_session(&self, session: &str) -> Result<SessionData, String> {
        let mut data = SessionData::default();
        for event in self.session_log_events(session)? {
            data.apply(event);
        }
        Ok(data)
    }

    fn lease_path(&self, session: &str) -> PathBuf {
        self.root.join("leases").join(format!("{session}.lease"))
    }

    /// 跨实例/跨进程串行化同一会话的租约操作与写路径校验。
    fn lock_lease(&self, session: &str) -> Result<File, String> {
        ensure_id(session)?;
        let path = self.root.join("leases").join(format!("{session}.lock"));
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| error.to_string())?;
        file.lock().map_err(|error| error.to_string())?;
        Ok(file)
    }

    fn write_event_locked(&self, turn: &str, event: &Event) -> Result<(), String> {
        let line = serde_json::to_string(event).map_err(|error| error.to_string())?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.turn_path(turn))
            .map_err(|error| error.to_string())?;
        writeln!(file, "{line}").map_err(|error| error.to_string())?;
        file.sync_data().map_err(|error| error.to_string())
    }

    /// 调用方必须已持有该会话的租约锁。
    fn ensure_lease(&self, lease: &Lease, session: &str) -> Result<(), String> {
        if lease.session != session {
            return Err(format!(
                "lease session mismatch: expected {session}, got {}",
                lease.session
            ));
        }
        ensure_id(session)?;
        let current = self
            .read_lease(session)?
            .ok_or_else(|| "lease is gone".to_owned())?;
        if current.owner != lease.owner || current.token != lease.token {
            return Err(format!("lease held by {}", current.owner));
        }
        if current.expires_at <= now_ms() {
            return Err("lease expired".to_owned());
        }
        Ok(())
    }

    fn events(&self, turn: &str) -> Result<Vec<Event>, String> {
        ensure_id(turn)?;
        let text = match fs::read_to_string(self.turn_path(turn)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.to_string()),
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).map_err(|error| format!("bad event: {error}")))
            .collect()
    }

    fn fold(&self, turn: &str) -> Result<TurnData, String> {
        let events = self.events(turn)?;
        if events.is_empty() {
            return Err(format!("unknown turn: {turn}"));
        }
        let mut data = TurnData::default();
        for event in events {
            data.apply(event);
        }
        Ok(data)
    }

    fn read_lease(&self, session: &str) -> Result<Option<LeaseFile>, String> {
        let bytes = match fs::read(self.lease_path(session)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        // 空文件、非法 UTF-8 或损坏 JSON 按不存在处理；租约由 acquire 原子重写。
        Ok(serde_json::from_slice(&bytes).ok())
    }

    /// 调用方必须已持有该会话的租约锁。临时文件完整写入后再 rename。
    fn write_lease(&self, session: &str, lease: &LeaseFile) -> Result<(), String> {
        let text = serde_json::to_string(lease).map_err(|error| error.to_string())?;
        let path = self.lease_path(session);
        let temp = self
            .root
            .join("leases")
            .join(format!(".{session}.{}.tmp", std::process::id()));
        let result = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&temp)?;
            file.write_all(text.as_bytes())?;
            file.sync_data()
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&temp);
            return Err(error.to_string());
        }
        fs::rename(&temp, &path).map_err(|error| {
            let _ = fs::remove_file(&temp);
            error.to_string()
        })
    }
    fn lock_named(&self, dir: &str, session: &str) -> Result<File, String> {
        ensure_id(session)?;
        let root = self.root.join(dir);
        fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let path = root.join(format!("{session}.lock"));
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| error.to_string())?;
        file.lock().map_err(|error| error.to_string())?;
        Ok(file)
    }

    fn inbox_path(&self, session: &str) -> PathBuf {
        self.root.join("inbox").join(format!("{session}.jsonl"))
    }

    fn consumed_path(&self, session: &str) -> PathBuf {
        self.root.join("inbox").join(format!("{session}.consumed.jsonl"))
    }

    fn events_path(&self, session: &str) -> PathBuf {
        self.root.join("events").join(format!("{session}.jsonl"))
    }

    /// 追加一条用户消息到会话收件箱。同一 (session, client_id) 幂等。
    pub fn submit_input(
        &self,
        session: &str,
        client_id: &str,
        delivery: Delivery,
        text: &str,
        attachments: &[ContentPart],
    ) -> Result<(InputMessage, bool), String> {
        ensure_id(session)?;
        if client_id.trim().is_empty() || client_id.len() > 256 {
            return Err("invalid client_id".to_owned());
        }
        let fingerprint = input_fingerprint(session, text, attachments);
        let _lock = self.lock_named("inbox", session)?;
        let existing = self.inbox_messages(session)?;
        if let Some(found) = existing.iter().find(|message| message.client_id == client_id) {
            if found.fingerprint != fingerprint {
                return Err("idempotency_conflict: client_id reused with different input".to_owned());
            }
            return Ok((found.clone(), false));
        }
        let seq = existing.iter().map(|message| message.seq).max().unwrap_or(0) + 1;
        let message = InputMessage {
            message_id: format!("m_{}", stable_hash_hex(&format!("{session}\0{client_id}"))),
            seq,
            session: session.to_owned(),
            client_id: client_id.to_owned(),
            delivery,
            text: text.to_owned(),
            attachments: attachments.to_vec(),
            fingerprint,
            created_at: now_ms(),
        };
        let line = serde_json::to_string(&message).map_err(|error| error.to_string())?;
        let path = self.inbox_path(session);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| error.to_string())?;
        writeln!(file, "{line}").map_err(|error| error.to_string())?;
        file.sync_data().map_err(|error| error.to_string())?;
        Ok((message, true))
    }

    fn inbox_messages(&self, session: &str) -> Result<Vec<InputMessage>, String> {
        ensure_id(session)?;
        let text = match fs::read_to_string(self.inbox_path(session)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.to_string()),
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line).map_err(|error| format!("bad inbox event: {error}"))
            })
            .collect()
    }

    pub fn consumed_inputs(&self, session: &str) -> Result<Vec<ConsumedInput>, String> {
        ensure_id(session)?;
        let text = match fs::read_to_string(self.consumed_path(session)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.to_string()),
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line).map_err(|error| format!("bad consumed event: {error}"))
            })
            .collect()
    }

    pub fn pending_inputs(&self, session: &str) -> Result<Vec<InputMessage>, String> {
        let consumed: HashSet<String> = self
            .consumed_inputs(session)?
            .into_iter()
            .map(|entry| entry.message_id)
            .collect();
        Ok(self
            .inbox_messages(session)?
            .into_iter()
            .filter(|message| !consumed.contains(&message.message_id))
            .collect())
    }

    /// 记录输入被 turn 消费。需要调用方持有合法租约。幂等。
    pub fn consume_input(
        &self,
        lease: &Lease,
        session: &str,
        entry: &ConsumedInput,
    ) -> Result<bool, String> {
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        self.ensure_lease(lease, session)?;
        let _lock = self.lock_named("inbox", session)?;
        let existing = self.consumed_inputs(session)?;
        if existing
            .iter()
            .any(|item| item.message_id == entry.message_id)
        {
            return Ok(false);
        }
        let line = serde_json::to_string(entry).map_err(|error| error.to_string())?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.consumed_path(session))
            .map_err(|error| error.to_string())?;
        writeln!(file, "{line}").map_err(|error| error.to_string())?;
        file.sync_data().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// 追加一条会话公共持久事件，分配单调递增 seq。
    pub fn append_public_event(
        &self,
        session: &str,
        event: PublicEvent,
    ) -> Result<SessionEventRecord, String> {
        let _guard = self.write.lock().unwrap();
        let _lock = self.lock_named("events", session)?;
        let events = self.read_public_events(session)?;
        let seq = events.last().map(|record| record.seq).unwrap_or(0) + 1;
        let record = SessionEventRecord {
            seq,
            ts: now_ms(),
            event,
        };
        let line = serde_json::to_string(&record).map_err(|error| error.to_string())?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.events_path(session))
            .map_err(|error| error.to_string())?;
        writeln!(file, "{line}").map_err(|error| error.to_string())?;
        file.sync_data().map_err(|error| error.to_string())?;
        Ok(record)
    }

    fn read_public_events(&self, session: &str) -> Result<Vec<SessionEventRecord>, String> {
        let text = match fs::read_to_string(self.events_path(session)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.to_string()),
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line).map_err(|error| format!("bad public event: {error}"))
            })
            .collect()
    }

    pub fn session_events(
        &self,
        session: &str,
        after_seq: u64,
    ) -> Result<Vec<SessionEventRecord>, String> {
        ensure_id(session)?;
        let _lock = self.lock_named("events", session)?;
        Ok(self
            .read_public_events(session)?
            .into_iter()
            .filter(|record| record.seq > after_seq)
            .collect())
    }

    /// 会话日志记录过的 turn id，按创建顺序。
    pub fn session_turns(&self, session: &str) -> Result<Vec<String>, String> {
        let mut turns = Vec::new();
        for event in self.session_log_events(session)? {
            if let SessionEvent::TurnStarted { turn } = event {
                if !turns.iter().any(|existing| existing == &turn) {
                    turns.push(turn);
                }
            }
        }
        Ok(turns)
    }

    pub fn turn_exists(&self, turn: &str) -> bool {
        self.fold(turn).is_ok()
    }

    /// 写完整终态。已终止时幂等返回 Ok(false)。
    pub fn finish_turn(
        &self,
        lease: &Lease,
        turn: &str,
        end: &TurnEnd,
    ) -> Result<bool, String> {
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        let data = self.fold(turn)?;
        self.ensure_lease(lease, &data.session)?;
        if data.turn_end.is_some() || data.end.is_some() {
            return Ok(false);
        }
        self.append_session_event_locked(
            &data.session,
            &SessionEvent::TurnEndedV2 {
                turn: turn.to_owned(),
                end: end.clone(),
            },
        )?;
        self.write_event_locked(turn, &Event::Ended { end: end.clone() })?;
        Ok(true)
    }

    /// 运行中把一条用户消息并入当前 turn。幂等；返回是否写入。
    pub fn inject_user(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        message_id: &str,
        text: &str,
        attachments: &[ContentPart],
    ) -> Result<bool, String> {
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        let data = self.fold(turn)?;
        self.ensure_lease(lease, &data.session)?;
        if data.turn_end.is_some() || data.end.is_some() {
            return Err("turn already ended".to_owned());
        }
        if data.step != step {
            return Err(format!("step mismatch: expected {}, got {step}", data.step));
        }
        if data.frozen.is_some() {
            return Err("cannot inject while a model response is frozen".to_owned());
        }
        if data.user_message_ids.iter().any(|id| id == message_id) {
            return Ok(false);
        }
        self.write_event_locked(
            turn,
            &Event::UserMessage {
                message_id: message_id.to_owned(),
                text: text.to_owned(),
                attachments: attachments.to_vec(),
            },
        )?;
        Ok(true)
    }

    /// 列出有未终止 turn 或待消费输入的会话。
    pub fn recoverable_sessions(&self) -> Result<Vec<String>, String> {
        let mut sessions = HashSet::new();
        let inbox_dir = self.root.join("inbox");
        if let Ok(entries) = fs::read_dir(&inbox_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if !name.ends_with(".jsonl") || name.ends_with(".consumed.jsonl") {
                    continue;
                }
                let session = name.trim_end_matches(".jsonl").to_owned();
                if !self.pending_inputs(&session).unwrap_or_default().is_empty() {
                    sessions.insert(session);
                }
            }
        }
        let turns_dir = self.root.join("turns");
        if let Ok(entries) = fs::read_dir(&turns_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                    continue;
                }
                let Some(turn) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                if let Ok(state) = self.fold(turn) {
                    if !state.turn_end.is_some() && state.end.is_none() {
                        sessions.insert(state.session);
                    }
                }
            }
        }
        let mut sessions: Vec<String> = sessions.into_iter().collect();
        sessions.sort();
        Ok(sessions)
    }

    /// 清理一个会话的全部 SDK 执行数据。
    pub fn purge_session_data(&self, session: &str) -> Result<(), String> {
        ensure_id(session)?;
        let _lock = self.lock_named("inbox", session)?;
        let _elock = self.lock_named("events", session)?;
        let turns_dir = self.root.join("turns");
        if let Ok(entries) = fs::read_dir(&turns_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                    continue;
                }
                let Some(turn) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                if let Ok(data) = self.fold(turn) {
                    if data.session == session {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
        }
        for path in [
            self.session_path(session),
            self.inbox_path(session),
            self.consumed_path(session),
            self.events_path(session),
            self.lease_path(session),
        ] {
            let _ = fs::remove_file(path);
        }
        let _ = fs::remove_file(self.root.join("leases").join(format!("{session}.lock")));
        Ok(())
    }
}

fn input_fingerprint(session: &str, text: &str, attachments: &[ContentPart]) -> String {
    let attachments = serde_json::to_string(attachments).unwrap_or_default();
    stable_hash_hex(&format!("{session}\0{text}\0{attachments}"))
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

fn new_lease_token() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!(
        "{}-{}-{}",
        std::process::id(),
        nanos,
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[async_trait]
impl Store for JsonlStore {
    async fn acquire(&self, session: &str, owner: &str) -> Result<Lease, AcquireError> {
        ensure_id(session).map_err(AcquireError::Store)?;
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(session).map_err(AcquireError::Store)?;
        let now = now_ms();

        if let Some(current) = self.read_lease(session).map_err(AcquireError::Store)? {
            if current.expires_at > now {
                return Err(AcquireError::Held(current.owner));
            }
        }
        let token = new_lease_token();
        let file = LeaseFile {
            owner: owner.to_owned(),
            token: token.clone(),
            expires_at: now.saturating_add(self.lease_ttl_ms()),
        };
        self.write_lease(session, &file)
            .map_err(AcquireError::Store)?;
        Ok(Lease {
            session: session.to_owned(),
            owner: owner.to_owned(),
            token,
        })
    }

    async fn renew(&self, lease: &Lease) -> Result<(), String> {
        ensure_id(&lease.session)?;
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        let now = now_ms();
        let current = self
            .read_lease(&lease.session)?
            .ok_or_else(|| "lease is gone".to_owned())?;
        if current.owner != lease.owner || current.token != lease.token {
            return Err(format!("lease held by {}", current.owner));
        }
        if current.expires_at <= now {
            return Err("lease expired".to_owned());
        }
        let next = LeaseFile {
            owner: lease.owner.clone(),
            token: lease.token.clone(),
            expires_at: now.saturating_add(self.lease_ttl_ms()),
        };
        self.write_lease(&lease.session, &next)
    }

    async fn lease_state(&self, lease: &Lease) -> Result<LeaseState, String> {
        ensure_id(&lease.session)?;
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        let Some(current) = self.read_lease(&lease.session)? else {
            return Ok(LeaseState::Lost);
        };
        if current.owner != lease.owner || current.token != lease.token {
            return Ok(LeaseState::Lost);
        }
        if current.expires_at > now_ms() {
            Ok(LeaseState::Held)
        } else {
            Ok(LeaseState::Expired)
        }
    }

    fn lease_ttl(&self) -> Duration {
        self.lease_ttl
    }

    async fn release(&self, lease: &Lease) -> Result<(), String> {
        ensure_id(&lease.session)?;
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        if let Some(current) = self.read_lease(&lease.session)? {
            if current.owner == lease.owner && current.token == lease.token {
                let _ = fs::remove_file(self.lease_path(&lease.session));
            }
        }
        Ok(())
    }

    async fn load(&self, turn: &str) -> Result<TurnState, String> {
        let data = self.fold(turn)?;
        Ok(TurnState {
            session: data.session,
            step: data.step,
            messages: data.messages,
            step_starts: data.step_starts,
            compaction: data.compaction,
            last_usage: data.last_usage,
            overflow_retried_step: data.overflow_retried_step,
            session_maintained: data.session_maintained,
            frozen: data.frozen,
            attempts: data.attempts,
            done: data.done,
            final_text: data.final_text,
            end: data.end,
            turn_end: data.turn_end,
            user_message_ids: data.user_message_ids,
        })
    }

    async fn freeze(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        response: &ModelResponse,
    ) -> Result<(), String> {
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        let data = self.fold(turn)?;
        self.ensure_lease(lease, &data.session)?;
        if data.frozen.is_some() {
            return Ok(());
        }
        if data.step != step {
            return Err(format!("step mismatch: expected {}, got {step}", data.step));
        }
        self.write_event_locked(
            turn,
            &Event::Frozen {
                step,
                response: response.clone(),
            },
        )
    }

    async fn attempt(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        calls: &[String],
    ) -> Result<(), String> {
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        let data = self.fold(turn)?;
        self.ensure_lease(lease, &data.session)?;
        if data.step != step {
            return Err(format!("step mismatch: expected {}, got {step}", data.step));
        }
        let fresh: Vec<String> = calls
            .iter()
            .filter(|call| !data.attempts.iter().any(|id| id == *call))
            .cloned()
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }
        self.write_event_locked(turn, &Event::Attempt { step, calls: fresh })
    }

    async fn append(
        &self,
        lease: &Lease,
        turn: &str,
        step: u32,
        observations: &[Observation],
    ) -> Result<(), String> {
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        let data = self.fold(turn)?;
        self.ensure_lease(lease, &data.session)?;
        if data.step != step {
            return Err(format!("step mismatch: expected {}, got {step}", data.step));
        }
        let mut done = data.done;
        for observation in observations {
            if done.iter().any(|done| done.call_id == observation.call_id) {
                continue;
            }
            self.write_event_locked(
                turn,
                &Event::Observation {
                    step,
                    call_id: observation.call_id.clone(),
                    outcome: observation.outcome.clone(),
                },
            )?;
            done.push(observation.clone());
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
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        let data = self.fold(turn)?;
        self.ensure_lease(lease, &data.session)?;
        if data.step != step {
            return Err(format!("step mismatch: expected {}, got {step}", data.step));
        }
        if data.done.len() != expected {
            return Ok(false);
        }
        self.write_event_locked(turn, &Event::Advance { step })?;
        Ok(true)
    }

    async fn end(
        &self,
        lease: &Lease,
        turn: &str,
        reason: EndReason,
        text: &str,
    ) -> Result<(), String> {
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        let data = self.fold(turn)?;
        self.ensure_lease(lease, &data.session)?;
        if data.end.is_some() {
            return Ok(());
        }
        // 先写会话事件再写 End：只要 turn 已终止，会话索引一定已经存在。
        self.append_session_event_locked(
            &data.session,
            &SessionEvent::TurnEnded {
                turn: turn.to_owned(),
                reason,
            },
        )?;
        self.write_event_locked(
            turn,
            &Event::End {
                reason,
                text: text.to_owned(),
            },
        )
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
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        let data = self.fold(turn)?;
        self.ensure_lease(lease, &data.session)?;
        if data.step != step {
            return Err(format!("step mismatch: expected {}, got {step}", data.step));
        }
        self.write_event_locked(
            turn,
            &Event::Compaction {
                step,
                kept_from_step,
                summary: summary.to_owned(),
                tokens_before,
                usage,
                trigger,
            },
        )
    }

    async fn mark_session_maintained(&self, lease: &Lease, turn: &str) -> Result<(), String> {
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        let data = self.fold(turn)?;
        self.ensure_lease(lease, &data.session)?;
        self.write_event_locked(turn, &Event::SessionMaintained)
    }

    async fn session_view(&self, session: &str) -> Result<SessionView, String> {
        let data = self.fold_session(session)?;
        let covered: HashSet<&str> = data.covered.iter().map(String::as_str).collect();
        let mut turns = Vec::new();
        for turn in data
            .ended
            .iter()
            .filter(|turn| !covered.contains(turn.as_str()))
        {
            let state = self.load(turn).await?;
            if !state.is_terminal() {
                continue;
            }
            if let Some(end) = &state.turn_end {
                if !matches!(end, TurnEnd::Completed { .. }) {
                    continue;
                }
            }
            turns.push(agent_core::SessionTurn {
                turn: turn.clone(),
                messages: state.view_messages(),
            });
        }
        Ok(SessionView {
            summary: data.summary,
            covered_turns: data.covered,
            turns,
            active_skills: data.skills.into_values().collect(),
        })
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
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        self.ensure_lease(lease, session)?;
        self.append_session_event_locked(
            session,
            &SessionEvent::Summary {
                text: summary.to_owned(),
                covered_turns: covered_turns.to_vec(),
                tokens_before,
                usage,
            },
        )
    }

    async fn activate_skill(
        &self,
        lease: &Lease,
        session: &str,
        skill: &ActiveSkill,
    ) -> Result<(), String> {
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        self.ensure_lease(lease, session)?;
        self.append_session_event_locked(
            session,
            &SessionEvent::SkillActivated {
                skill: skill.clone(),
            },
        )
    }

    async fn deactivate_skill(
        &self,
        lease: &Lease,
        session: &str,
        name: &str,
    ) -> Result<(), String> {
        let _guard = self.write.lock().unwrap();
        let _lease_lock = self.lock_lease(&lease.session)?;
        self.ensure_lease(lease, session)?;
        self.append_session_event_locked(
            session,
            &SessionEvent::SkillDeactivated {
                name: name.to_owned(),
            },
        )
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn ensure_id(id: &str) -> Result<(), String> {
    let valid = !id.is_empty()
        && id.len() <= 128
        && !id.contains("..")
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if valid {
        Ok(())
    } else {
        Err(format!("invalid id: {id}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{EndReason, ThinkingBlock, ToolCall};
    use serde_json::json;

    fn root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("agent-store-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        path
    }

    #[tokio::test]
    async fn state_survives_reopen() {
        let dir = root("reopen");
        {
            let store = JsonlStore::open(&dir).unwrap();
            store.seed("t1", "s1", "hi").unwrap();
            let lease = store.acquire("s1", "w1").await.unwrap();
            store
                .freeze(
                    &lease,
                    "t1",
                    0,
                    &ModelResponse {
                        text: String::new(),
                        reasoning: None,
                        thinking: vec![ThinkingBlock::Thinking {
                            thinking: "plan".to_owned(),
                            signature: "sig".to_owned(),
                        }],
                        tool_calls: vec![ToolCall {
                            id: "c1".to_owned(),
                            name: "a".to_owned(),
                            args: json!({}),
                            invalid: None,
                        }],
                        finish: agent_core::FinishKind::Normal,
                        usage: None,
                    },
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
            assert!(store.advance(&lease, "t1", 0, 1).await.unwrap());
            store
                .end(&lease, "t1", EndReason::Complete, "done")
                .await
                .unwrap();
        }

        let store = JsonlStore::open(&dir).unwrap();
        let state = store.load("t1").await.unwrap();
        assert_eq!(state.final_text.as_deref(), Some("done"));
        assert_eq!(state.end, Some(EndReason::Complete));
        assert_eq!(state.step, 1);
        assert_eq!(state.messages.len(), 3, "user, assistant, tool");
        let thinking = state
            .messages
            .iter()
            .find_map(|message| match message {
                Message::Assistant { thinking, .. } => Some(thinking),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            thinking,
            &vec![ThinkingBlock::Thinking {
                thinking: "plan".to_owned(),
                signature: "sig".to_owned(),
            }]
        );
        assert!(state.frozen.is_none());
        assert!(state.done.is_empty());
    }

    #[tokio::test]
    async fn attempts_are_replayable_and_clear_on_advance() {
        let dir = root("attempt");
        let store = JsonlStore::open(&dir).unwrap();
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();
        store
            .attempt(&lease, "t1", 0, &["c1".to_owned(), "c2".to_owned()])
            .await
            .unwrap();
        store
            .attempt(&lease, "t1", 0, &["c1".to_owned(), "c3".to_owned()])
            .await
            .unwrap();
        let state = store.load("t1").await.unwrap();
        assert_eq!(state.attempts, vec!["c1", "c2", "c3"]);

        let store = JsonlStore::open(&dir).unwrap();
        assert_eq!(store.load("t1").await.unwrap().attempts.len(), 3);
        assert!(store.advance(&lease, "t1", 0, 0).await.unwrap());
        assert!(store.load("t1").await.unwrap().attempts.is_empty());
    }

    #[tokio::test]
    async fn advance_requires_current_step_and_complete_batch() {
        let store = JsonlStore::open(root("advance-check")).unwrap();
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();

        assert!(store.advance(&lease, "t1", 1, 0).await.is_err());
        assert!(!store.advance(&lease, "t1", 0, 1).await.unwrap());
        assert_eq!(store.load("t1").await.unwrap().step, 0);
        assert!(store.advance(&lease, "t1", 0, 0).await.unwrap());
        assert_eq!(store.load("t1").await.unwrap().step, 1);
    }

    #[tokio::test]
    async fn lease_blocks_second_owner() {
        let store = JsonlStore::open(root("lease")).unwrap();
        store.acquire("s1", "w1").await.unwrap();
        let second = store.acquire("s1", "w2").await.unwrap_err();
        assert_eq!(second, AcquireError::Held("w1".to_owned()));
        assert!(matches!(
            store.acquire("../s1", "w1").await.unwrap_err(),
            AcquireError::Store(_)
        ));
    }

    #[tokio::test]
    async fn renew_extends_the_lease() {
        let store =
            JsonlStore::open_with_lease_ttl(root("renew"), std::time::Duration::from_millis(200))
                .unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        store.renew(&lease).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        assert!(
            store.acquire("s1", "w2").await.is_err(),
            "renew must extend the lease past the original expiry"
        );
    }

    #[tokio::test]
    async fn renew_fails_after_another_owner_takes_over() {
        let dir = root("renew-lost");
        let store = JsonlStore::open(&dir).unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();

        let other = LeaseFile {
            owner: "w2".to_owned(),
            token: lease.token.clone(),
            expires_at: now_ms() + 60_000,
        };
        fs::write(
            dir.join("leases").join("s1.lease"),
            serde_json::to_string(&other).unwrap(),
        )
        .unwrap();

        assert!(store.renew(&lease).await.is_err());
    }

    #[tokio::test]
    async fn expired_lease_is_taken_over() {
        let dir = root("expired");
        let store = JsonlStore::open(&dir).unwrap();
        let lease = LeaseFile {
            owner: "dead".to_owned(),
            token: "old".to_owned(),
            expires_at: 1,
        };
        fs::write(
            dir.join("leases").join("s1.lease"),
            serde_json::to_string(&lease).unwrap(),
        )
        .unwrap();

        let acquired = store.acquire("s1", "w1").await.unwrap();
        assert_eq!(acquired.owner, "w1");
    }

    #[tokio::test]
    async fn legacy_lease_without_token_is_respected_until_expiry() {
        let dir = root("legacy-lease");
        let store = JsonlStore::open(&dir).unwrap();
        let path = dir.join("leases").join("s1.lease");
        fs::write(
            &path,
            serde_json::to_string(&json!({
                "owner": "w1",
                "expires_at": now_ms() + 60_000
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            store.acquire("s1", "w2").await.unwrap_err(),
            AcquireError::Held("w1".to_owned())
        );

        fs::write(
            &path,
            serde_json::to_string(&json!({ "owner": "w1", "expires_at": 1 })).unwrap(),
        )
        .unwrap();
        let lease = store.acquire("s1", "w2").await.unwrap();
        assert_eq!(lease.owner, "w2");
        assert!(!lease.token.is_empty());
    }

    #[tokio::test]
    async fn corrupt_or_empty_lease_file_is_replaced_on_acquire() {
        let dir = root("corrupt-lease");
        let store = JsonlStore::open(&dir).unwrap();
        let path = dir.join("leases").join("s1.lease");
        fs::write(&path, "").unwrap();
        assert_eq!(
            store
                .lease_state(&Lease {
                    session: "s1".to_owned(),
                    owner: "w1".to_owned(),
                    token: "stale".to_owned(),
                })
                .await
                .unwrap(),
            LeaseState::Lost
        );

        let lease = store.acquire("s1", "w1").await.unwrap();
        assert_eq!(store.lease_state(&lease).await.unwrap(), LeaseState::Held);

        fs::write(&path, "{bad").unwrap();
        let next = store.acquire("s1", "w2").await.unwrap();
        assert_eq!(next.owner, "w2");
        assert_eq!(store.lease_state(&next).await.unwrap(), LeaseState::Held);

        fs::write(&path, [0xff, 0xfe]).unwrap();
        let third = store.acquire("s1", "w3").await.unwrap();
        assert_eq!(third.owner, "w3");
        assert_eq!(store.lease_state(&third).await.unwrap(), LeaseState::Held);
    }

    #[tokio::test]
    async fn renew_rejects_expired_lease_without_extending_it() {
        let dir = root("renew-expired");
        let store = JsonlStore::open(&dir).unwrap();
        let lease = Lease {
            session: "s1".to_owned(),
            owner: "w1".to_owned(),
            token: "tok".to_owned(),
        };
        fs::write(
            dir.join("leases").join("s1.lease"),
            serde_json::to_string(&LeaseFile {
                owner: lease.owner.clone(),
                token: lease.token.clone(),
                expires_at: 1,
            })
            .unwrap(),
        )
        .unwrap();

        assert_eq!(
            store.lease_state(&lease).await.unwrap(),
            LeaseState::Expired
        );
        assert!(store.renew(&lease).await.is_err());
        assert_eq!(
            store.lease_state(&lease).await.unwrap(),
            LeaseState::Expired
        );
        let taken = store.acquire("s1", "w2").await.unwrap();
        assert_eq!(taken.owner, "w2");
        assert_eq!(store.lease_state(&lease).await.unwrap(), LeaseState::Lost);
    }

    #[tokio::test]
    async fn same_owner_reacquire_uses_a_new_token_and_fences_the_old_lease() {
        let dir = root("lease-token");
        let store = JsonlStore::open(&dir).unwrap();
        store.seed("t1", "s1", "hi").unwrap();
        let old = store.acquire("s1", "w1").await.unwrap();
        fs::write(
            dir.join("leases").join("s1.lease"),
            serde_json::to_string(&LeaseFile {
                owner: "w1".to_owned(),
                token: old.token.clone(),
                expires_at: 1,
            })
            .unwrap(),
        )
        .unwrap();

        let new = store.acquire("s1", "w1").await.unwrap();
        assert_ne!(old.token, new.token);
        assert_eq!(store.lease_state(&old).await.unwrap(), LeaseState::Lost);
        assert_eq!(store.lease_state(&new).await.unwrap(), LeaseState::Held);
        assert!(store.renew(&old).await.is_err());
        assert!(store.mark_session_maintained(&old, "t1").await.is_err());
        store.release(&old).await.unwrap();
        assert_eq!(store.lease_state(&new).await.unwrap(), LeaseState::Held);
    }

    #[tokio::test]
    async fn compaction_keeps_user_and_recent_steps_in_model_view() {
        let dir = root("compact");
        let store = JsonlStore::open(&dir).unwrap();
        store.seed("t1", "s1", "original").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();
        let call = ToolCall {
            id: "c1".to_owned(),
            name: "a".to_owned(),
            args: json!({}),
            invalid: None,
        };
        store
            .freeze(
                &lease,
                "t1",
                0,
                &ModelResponse {
                    text: String::new(),
                    reasoning: None,
                    thinking: Vec::new(),
                    tool_calls: vec![call],
                    finish: agent_core::FinishKind::Normal,
                    usage: None,
                },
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
        assert!(store.advance(&lease, "t1", 0, 1).await.unwrap());
        store
            .compact(
                &lease,
                "t1",
                1,
                1,
                "summary text",
                42,
                None,
                CompactionTrigger::Budget,
            )
            .await
            .unwrap();
        let state = store.load("t1").await.unwrap();
        assert_eq!(state.messages.len(), 3, "raw messages stay");
        assert_eq!(state.step_starts, vec![1]);
        let view = state.view_messages();
        assert_eq!(view.len(), 2);
        assert!(matches!(&view[0], Message::User { text, .. } if text == "original"));
        assert!(matches!(&view[1], Message::Context(text) if text == "summary text"));
        assert_eq!(
            state.compaction.as_ref().map(|item| item.kept_from_step),
            Some(1)
        );
    }

    #[tokio::test]
    async fn session_log_tracks_turns_summary_and_skills() {
        let store = JsonlStore::open(root("session")).unwrap();
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();
        store
            .end(&lease, "t1", EndReason::Complete, "one")
            .await
            .unwrap();
        store.seed("t2", "s1", "again").unwrap();
        store
            .end(&lease, "t2", EndReason::Complete, "two")
            .await
            .unwrap();
        store
            .activate_skill(
                &lease,
                "s1",
                &agent_core::ActiveSkill {
                    name: "review".to_owned(),
                    version: "1".to_owned(),
                    hash: "h".to_owned(),
                    body: "Check tests.".to_owned(),
                    path: "skills/review/SKILL.md".to_owned(),
                },
            )
            .await
            .unwrap();
        let view = store.session_view("s1").await.unwrap();
        assert_eq!(view.turns.len(), 2);
        assert!(view.summary.is_none());
        assert_eq!(view.active_skills.len(), 1);

        store
            .save_session_summary(&lease, "s1", "old turns", &["t1".to_owned()], 10, None)
            .await
            .unwrap();
        let view = store.session_view("s1").await.unwrap();
        assert_eq!(view.summary.as_deref(), Some("old turns"));
        assert_eq!(view.covered_turns, vec!["t1".to_owned()]);
        assert_eq!(view.turns.len(), 1);
        assert_eq!(view.turns[0].turn, "t2");
        store
            .deactivate_skill(&lease, "s1", "review")
            .await
            .unwrap();
        let view = store.session_view("s1").await.unwrap();
        assert!(view.active_skills.is_empty());
    }

    #[tokio::test]
    async fn seed_parts_persists_attachments() {
        let store = JsonlStore::open(root("parts")).unwrap();
        store
            .seed_parts(
                "t1",
                "s1",
                "see file",
                &[ContentPart::File {
                    name: "a.txt".to_owned(),
                    text: "hello".to_owned(),
                    artifact: "artifacts/a".to_owned(),
                }],
            )
            .unwrap();
        let state = store.load("t1").await.unwrap();
        match &state.messages[0] {
            Message::User { text, attachments } => {
                assert_eq!(text, "see file");
                assert_eq!(attachments.len(), 1);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[tokio::test]
    async fn load_reports_missing_empty_and_corrupt_logs() {
        let dir = root("load-errors");
        let store = JsonlStore::open(&dir).unwrap();

        assert!(store.load("missing").await.unwrap_err().contains("unknown turn"));
        fs::write(dir.join("turns").join("empty.jsonl"), "").unwrap();
        assert!(store.load("empty").await.unwrap_err().contains("unknown turn"));
        fs::write(dir.join("turns").join("corrupt.jsonl"), "{not json}\n").unwrap();
        assert!(store.load("corrupt").await.unwrap_err().contains("bad event"));
        assert!(store.load("../escape").await.is_err());
    }

    #[tokio::test]
    async fn empty_turn_file_is_reclaimed_on_seed() {
        let dir = root("empty-seed");
        let store = JsonlStore::open(&dir).unwrap();
        fs::write(dir.join("turns").join("t1.jsonl"), "").unwrap();
        store.seed("t1", "s1", "hi").unwrap();
        assert_eq!(store.load("t1").await.unwrap().messages.len(), 1);
        assert!(store.seed("t1", "s1", "again").is_err());

        fs::write(dir.join("turns").join("t2.jsonl"), "{}\n").unwrap();
        assert!(store.seed("t2", "s1", "again").is_err());
    }

    #[tokio::test]
    async fn session_view_skips_turn_without_end_and_uses_turn_view() {
        let store = JsonlStore::open(root("session-view")).unwrap();
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();
        store
            .append_session_event_locked(
                "s1",
                &SessionEvent::TurnEnded {
                    turn: "t1".to_owned(),
                    reason: EndReason::Complete,
                },
            )
            .unwrap();
        assert!(store.session_view("s1").await.unwrap().turns.is_empty());

        store
            .end(&lease, "t1", EndReason::Complete, "notice")
            .await
            .unwrap();
        let view = store.session_view("s1").await.unwrap();
        assert_eq!(view.turns.len(), 1);
        let state = store.load("t1").await.unwrap();
        assert_eq!(view.turns[0].messages, state.view_messages());
        assert!(view.turns[0].messages.iter().all(
            |message| matches!(message, Message::User { text, .. } if text == "hi")
        ));
    }

    #[tokio::test]
    async fn session_view_fails_on_corrupt_uncovered_turn() {
        let dir = root("session-corrupt");
        let store = JsonlStore::open(&dir).unwrap();
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();
        store
            .end(&lease, "t1", EndReason::Complete, "done")
            .await
            .unwrap();
        fs::write(dir.join("turns").join("t1.jsonl"), "{bad}\n").unwrap();
        assert!(store.session_view("s1").await.is_err());

        store
            .save_session_summary(&lease, "s1", "summary", &["t1".to_owned()], 1, None)
            .await
            .unwrap();
        assert!(store.session_view("s1").await.unwrap().turns.is_empty());
    }

    #[tokio::test]
    async fn end_keeps_first_reason_and_text() {
        let store = JsonlStore::open(root("end-idempotent")).unwrap();
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();
        store
            .end(&lease, "t1", EndReason::Complete, "first")
            .await
            .unwrap();
        store
            .end(&lease, "t1", EndReason::StepLimit, "second")
            .await
            .unwrap();
        let state = store.load("t1").await.unwrap();
        assert_eq!(state.end, Some(EndReason::Complete));
        assert_eq!(state.final_text.as_deref(), Some("first"));
        assert_eq!(store.session_view("s1").await.unwrap().turns.len(), 1);
    }

    #[tokio::test]
    async fn session_maintained_survives_reopen() {
        let dir = root("maintained");
        {
            let store = JsonlStore::open(&dir).unwrap();
            store.seed("t1", "s1", "hi").unwrap();
            let lease = store.acquire("s1", "w1").await.unwrap();
            assert!(!store.load("t1").await.unwrap().session_maintained);
            store.mark_session_maintained(&lease, "t1").await.unwrap();
        }
        let store = JsonlStore::open(&dir).unwrap();
        assert!(store.load("t1").await.unwrap().session_maintained);
    }

    #[tokio::test]
    async fn writes_require_current_lease() {
        let dir = root("fence");
        let store = JsonlStore::open(&dir).unwrap();
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();
        let foreign = Lease {
            session: "s1".to_owned(),
            owner: "w2".to_owned(),
            token: "other".to_owned(),
        };
        let wrong_session = Lease {
            session: "s2".to_owned(),
            owner: "w1".to_owned(),
            token: lease.token.clone(),
        };
        let response = ModelResponse {
            text: "done".to_owned(),
            reasoning: None,
            thinking: Vec::new(),
            tool_calls: Vec::new(),
            finish: agent_core::FinishKind::Normal,
            usage: None,
        };
        let observation = Observation {
            call_id: "c1".to_owned(),
            outcome: Outcome::Ok(json!(1)),
        };

        assert!(store.freeze(&foreign, "t1", 0, &response).await.is_err());
        assert!(store
            .freeze(&wrong_session, "t1", 0, &response)
            .await
            .is_err());
        assert!(store
            .attempt(&foreign, "t1", 0, &["c1".to_owned()])
            .await
            .is_err());
        assert!(store
            .append(&foreign, "t1", 0, std::slice::from_ref(&observation))
            .await
            .is_err());
        assert!(store.advance(&foreign, "t1", 0, 0).await.is_err());
        assert!(store
            .compact(
                &foreign,
                "t1",
                0,
                0,
                "summary",
                0,
                None,
                CompactionTrigger::Budget,
            )
            .await
            .is_err());
        assert!(store.mark_session_maintained(&foreign, "t1").await.is_err());
        assert!(store
            .end(&foreign, "t1", EndReason::Complete, "done")
            .await
            .is_err());
        assert!(store
            .save_session_summary(&foreign, "s1", "summary", &[], 0, None)
            .await
            .is_err());
        assert!(store
            .activate_skill(
                &foreign,
                "s1",
                &agent_core::ActiveSkill {
                    name: "review".to_owned(),
                    version: "1".to_owned(),
                    hash: "h".to_owned(),
                    body: "body".to_owned(),
                    path: "review/SKILL.md".to_owned(),
                },
            )
            .await
            .is_err());
        assert!(store
            .deactivate_skill(&foreign, "s1", "review")
            .await
            .is_err());

        let state = store.load("t1").await.unwrap();
        assert!(state.frozen.is_none());
        assert!(state.done.is_empty());
        assert_eq!(state.step, 0);
        assert!(state.compaction.is_none());
        assert!(!state.session_maintained);
        assert!(state.end.is_none());
        let view = store.session_view("s1").await.unwrap();
        assert!(view.summary.is_none());
        assert!(view.active_skills.is_empty());

        let expired = LeaseFile {
            owner: "w1".to_owned(),
            token: lease.token.clone(),
            expires_at: 1,
        };
        fs::write(
            dir.join("leases").join("s1.lease"),
            serde_json::to_string(&expired).unwrap(),
        )
        .unwrap();
        assert!(store.freeze(&lease, "t1", 0, &response).await.is_err());
        assert!(store
            .end(&lease, "t1", EndReason::Complete, "done")
            .await
            .is_err());
        assert!(store.load("t1").await.unwrap().end.is_none());
    }

    #[tokio::test]
    async fn compaction_trigger_tracks_overflow_retry_and_clears_on_advance() {
        let store = JsonlStore::open(root("overflow-marker")).unwrap();
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();

        store
            .compact(
                &lease,
                "t1",
                0,
                0,
                "budget summary",
                0,
                None,
                CompactionTrigger::Budget,
            )
            .await
            .unwrap();
        assert_eq!(store.load("t1").await.unwrap().overflow_retried_step, None);

        store
            .compact(
                &lease,
                "t1",
                0,
                0,
                "overflow summary",
                0,
                None,
                CompactionTrigger::OverflowRetry,
            )
            .await
            .unwrap();
        assert_eq!(
            store.load("t1").await.unwrap().overflow_retried_step,
            Some(0)
        );

        assert!(store.advance(&lease, "t1", 0, 0).await.unwrap());
        assert_eq!(store.load("t1").await.unwrap().overflow_retried_step, None);
    }

    #[tokio::test]
    async fn last_usage_clears_when_latest_frozen_response_has_none() {
        let store = JsonlStore::open(root("last-usage")).unwrap();
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();
        let response = |usage| ModelResponse {
            text: "done".to_owned(),
            reasoning: None,
            thinking: Vec::new(),
            tool_calls: Vec::new(),
            finish: agent_core::FinishKind::Normal,
            usage,
        };

        store
            .freeze(
                &lease,
                "t1",
                0,
                &response(Some(Usage {
                    input_tokens: 10,
                    output_tokens: 2,
                })),
            )
            .await
            .unwrap();
        assert!(store.load("t1").await.unwrap().last_usage.is_some());
        assert!(store.advance(&lease, "t1", 0, 0).await.unwrap());

        store
            .freeze(&lease, "t1", 1, &response(None))
            .await
            .unwrap();
        let state = store.load("t1").await.unwrap();
        assert_eq!(state.last_usage, None);
        assert_eq!(state.step, 1);
    }

    #[tokio::test]
    async fn path_like_ids_are_rejected() {
        let store = JsonlStore::open(root("bad-id")).unwrap();
        assert!(store.acquire("../s1", "w1").await.is_err());
        assert!(store.seed("../t1", "s1", "hi").is_err());
    }
}
