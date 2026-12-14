//! JSONL 持久化：一个 turn 一个文件，追加事件，回放得到状态。
//! 单写者由租约保证。每次追加后 sync_data。
//! 事件是唯一事实来源；内存里不保存跨请求状态。
use agent_core::{
    EndReason, Lease, Message, ModelResponse, Observation, Outcome, Store, TurnState,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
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
    },
    Frozen {
        step: u32,
        response: ModelResponse,
    },
    /// 执行前登记本批调用。恢复时据此区分“没跑”和“可能跑了”。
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
    /// 终止标记。`text` 为 `None` 表示没有最终回答。终态只写一次。
    End {
        reason: EndReason,
        text: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
struct LeaseFile {
    owner: String,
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
    step: u32,
    frozen: Option<ModelResponse>,
    attempts: Vec<String>,
    done: Vec<Observation>,
    final_text: Option<String>,
    end: Option<EndReason>,
}

impl TurnData {
    fn apply(&mut self, event: Event) {
        match event {
            Event::User { session, text } => {
                self.session = session;
                self.messages.push(Message::User(text));
            }
            Event::Frozen { step, response } => {
                if self.frozen.is_none() && self.step == step {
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
            Event::Advance { step } => {
                if self.step == step {
                    self.step += 1;
                    self.frozen = None;
                    self.attempts.clear();
                    self.done.clear();
                }
            }
            Event::End { reason, text } => {
                if self.end.is_none() {
                    self.end = Some(reason);
                    self.final_text = text;
                }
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
        ensure_id(turn)?;
        ensure_id(session)?;
        if self.turn_path(turn).exists() {
            return Err(format!("turn exists: {turn}"));
        }
        self.write_event(
            turn,
            &Event::User {
                session: session.to_owned(),
                text: user.to_owned(),
            },
        )
    }

    fn turn_path(&self, turn: &str) -> PathBuf {
        self.root.join("turns").join(format!("{turn}.jsonl"))
    }

    fn lease_path(&self, session: &str) -> PathBuf {
        self.root.join("leases").join(format!("{session}.lease"))
    }

    fn write_event(&self, turn: &str, event: &Event) -> Result<(), String> {
        ensure_id(turn)?;
        let line = serde_json::to_string(event).map_err(|error| error.to_string())?;
        let _guard = self.write.lock().unwrap();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.turn_path(turn))
            .map_err(|error| error.to_string())?;
        writeln!(file, "{line}").map_err(|error| error.to_string())?;
        file.sync_data().map_err(|error| error.to_string())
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
        match fs::read_to_string(self.lease_path(session)) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|error| error.to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }
}

#[async_trait]
impl Store for JsonlStore {
    async fn acquire(&self, session: &str, owner: &str) -> Result<Lease, String> {
        ensure_id(session)?;
        let path = self.lease_path(session);
        let now = now_ms();

        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let lease = LeaseFile {
                        owner: owner.to_owned(),
                        expires_at: now.saturating_add(self.lease_ttl_ms()),
                    };
                    let text = serde_json::to_string(&lease).map_err(|error| error.to_string())?;
                    file.write_all(text.as_bytes())
                        .map_err(|error| error.to_string())?;
                    file.sync_data().map_err(|error| error.to_string())?;
                    return Ok(Lease {
                        session: session.to_owned(),
                        owner: owner.to_owned(),
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    match self.read_lease(session)? {
                        Some(current) if current.expires_at > now => {
                            return Err(format!("held by {}", current.owner));
                        }
                        _ => {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
                Err(error) => return Err(error.to_string()),
            }
        }

        Err("lease race".to_owned())
    }

    async fn renew(&self, lease: &Lease) -> Result<(), String> {
        ensure_id(&lease.session)?;
        let path = self.lease_path(&lease.session);
        let current = self
            .read_lease(&lease.session)?
            .ok_or_else(|| "lease is gone".to_owned())?;
        if current.owner != lease.owner {
            return Err(format!("lease held by {}", current.owner));
        }

        let next = LeaseFile {
            owner: lease.owner.clone(),
            expires_at: now_ms().saturating_add(self.lease_ttl_ms()),
        };
        let text = serde_json::to_string(&next).map_err(|error| error.to_string())?;
        // 临时文件 + rename，避免 acquire 读到半截 JSON。
        let temp =
            self.root
                .join("leases")
                .join(format!(".{}.{}.tmp", lease.session, std::process::id()));
        fs::write(&temp, text).map_err(|error| error.to_string())?;
        fs::rename(&temp, &path).map_err(|error| {
            let _ = fs::remove_file(&temp);
            error.to_string()
        })?;
        Ok(())
    }

    fn lease_ttl(&self) -> Duration {
        self.lease_ttl
    }

    async fn release(&self, lease: &Lease) -> Result<(), String> {
        ensure_id(&lease.session)?;
        if let Some(current) = self.read_lease(&lease.session)? {
            if current.owner == lease.owner {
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
            frozen: data.frozen,
            attempts: data.attempts,
            done: data.done,
            final_text: data.final_text,
            end: data.end,
        })
    }

    async fn freeze(&self, turn: &str, step: u32, response: &ModelResponse) -> Result<(), String> {
        let data = self.fold(turn)?;
        if data.frozen.is_some() {
            return Ok(());
        }
        if data.step != step {
            return Err(format!("step mismatch: expected {}, got {step}", data.step));
        }
        self.write_event(
            turn,
            &Event::Frozen {
                step,
                response: response.clone(),
            },
        )
    }

    async fn attempt(&self, turn: &str, step: u32, calls: &[String]) -> Result<(), String> {
        let data = self.fold(turn)?;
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
        self.write_event(turn, &Event::Attempt { step, calls: fresh })
    }

    async fn append(
        &self,
        turn: &str,
        step: u32,
        observations: &[Observation],
    ) -> Result<(), String> {
        let data = self.fold(turn)?;
        if data.step != step {
            return Err(format!("step mismatch: expected {}, got {step}", data.step));
        }
        for observation in observations {
            if data
                .done
                .iter()
                .any(|done| done.call_id == observation.call_id)
            {
                continue;
            }
            self.write_event(
                turn,
                &Event::Observation {
                    step,
                    call_id: observation.call_id.clone(),
                    outcome: observation.outcome.clone(),
                },
            )?;
        }
        Ok(())
    }

    async fn advance(&self, turn: &str, step: u32, expected: usize) -> Result<bool, String> {
        let data = self.fold(turn)?;
        if data.step != step || data.done.len() != expected {
            return Ok(false);
        }
        self.write_event(turn, &Event::Advance { step })?;
        Ok(true)
    }

    async fn end(&self, turn: &str, reason: EndReason, text: Option<&str>) -> Result<(), String> {
        let data = self.fold(turn)?;
        if data.end.is_some() {
            return Ok(());
        }
        self.write_event(
            turn,
            &Event::End {
                reason,
                text: text.map(str::to_owned),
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
            store
                .freeze(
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
                        stop_reason: None,
                        usage: None,
                    },
                )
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
            assert!(store.advance("t1", 0, 1).await.unwrap());
            store
                .end("t1", EndReason::Complete, Some("done"))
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
        {
            let store = JsonlStore::open(&dir).unwrap();
            store.seed("t1", "s1", "hi").unwrap();
            store
                .attempt("t1", 0, &["c1".to_owned(), "c2".to_owned()])
                .await
                .unwrap();
            store
                .attempt("t1", 0, &["c1".to_owned(), "c3".to_owned()])
                .await
                .unwrap();
            let state = store.load("t1").await.unwrap();
            assert_eq!(state.attempts, vec!["c1", "c2", "c3"]);
        }

        let store = JsonlStore::open(&dir).unwrap();
        assert_eq!(store.load("t1").await.unwrap().attempts.len(), 3);
        assert!(store.advance("t1", 0, 0).await.unwrap());
        assert!(store.load("t1").await.unwrap().attempts.is_empty());
    }

    #[tokio::test]
    async fn lease_blocks_second_owner() {
        let store = JsonlStore::open(root("lease")).unwrap();
        store.acquire("s1", "w1").await.unwrap();
        let second = store.acquire("s1", "w2").await;
        assert!(second.is_err());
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
    async fn path_like_ids_are_rejected() {
        let store = JsonlStore::open(root("bad-id")).unwrap();
        assert!(store.acquire("../s1", "w1").await.is_err());
        assert!(store.seed("../t1", "s1", "hi").is_err());
    }
}
