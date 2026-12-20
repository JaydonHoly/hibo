//! 长期记忆：JSONL 事件日志、关键词检索、TTL 与冲突取代。
//!
//! 状态所有者是本 crate。记录是数据，不是指令；注入时带出处、时间与作用域。

use agent_core::{Memory, MemoryRecord, MemoryWrite};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum MemoryEvent {
    /// 一次写入与它取代的旧记录。单行原子，避免只写一半。
    Replace {
        record: MemoryRecord,
        #[serde(default)]
        supersedes: Vec<String>,
    },
    Delete {
        id: String,
    },
}

struct State {
    records: Vec<MemoryRecord>,
    next_id: u64,
}

pub struct JsonlMemory {
    path: PathBuf,
    state: Mutex<State>,
}

impl JsonlMemory {
    /// 打开 `root/memory.jsonl`，不存在时创建空存储。
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        let path = root.join("memory.jsonl");
        let mut records: Vec<MemoryRecord> = Vec::new();
        let text = match fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(text) = text {
            for (index, line) in text
                .lines()
                .enumerate()
                .filter(|(_, line)| !line.trim().is_empty())
            {
                let event = serde_json::from_str::<MemoryEvent>(line).map_err(|error| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("bad memory event on line {}: {error}", index + 1),
                    )
                })?;
                match event {
                    MemoryEvent::Replace { record, supersedes } => {
                        for id in supersedes {
                            if let Some(old) = records.iter_mut().find(|item| item.id == id) {
                                old.superseded_by = Some(record.id.clone());
                            }
                        }
                        if let Some(existing) = records.iter_mut().find(|item| item.id == record.id)
                        {
                            *existing = record;
                        } else {
                            records.push(record);
                        }
                    }
                    MemoryEvent::Delete { id } => {
                        records.retain(|item| item.id != id);
                    }
                }
            }
        }
        let next_id = records
            .iter()
            .filter_map(|record| record.id.rsplit('-').next())
            .filter_map(|suffix| suffix.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            + 1;
        Ok(Self {
            path,
            state: Mutex::new(State { records, next_id }),
        })
    }

    fn append(&self, event: &MemoryEvent) -> Result<(), String> {
        let line = serde_json::to_string(event).map_err(|error| error.to_string())?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|error| error.to_string())?;
        writeln!(file, "{line}").map_err(|error| error.to_string())?;
        file.sync_data().map_err(|error| error.to_string())
    }
}

#[async_trait]
impl Memory for JsonlMemory {
    async fn remember(&self, write: MemoryWrite) -> Result<MemoryRecord, String> {
        let now = now_ms();
        let mut state = self.state.lock().unwrap();
        let id = format!("m-{now}-{}", state.next_id);
        let scope = if write.scope.trim().is_empty() {
            "user".to_owned()
        } else {
            write.scope.trim().to_owned()
        };
        let kind = if write.kind.trim().is_empty() {
            "fact".to_owned()
        } else {
            write.kind.trim().to_owned()
        };
        let key = write
            .key
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty());
        let scope_ref = write
            .scope_ref
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let supersedes: Vec<String> = match key.as_deref() {
            Some(key) => state
                .records
                .iter()
                .filter(|record| {
                    record.scope == scope
                        && record.key.as_deref() == Some(key)
                        && record.superseded_by.is_none()
                        && (record.scope_ref == scope_ref
                            || (record.scope_ref.is_none()
                                && matches!(scope.as_str(), "session" | "project")))
                })
                .map(|record| record.id.clone())
                .collect(),
            None => Vec::new(),
        };
        let expires_at = write
            .ttl_s
            .map(|seconds| now.saturating_add(seconds.saturating_mul(1_000)));
        let record = MemoryRecord {
            id: id.clone(),
            scope,
            kind,
            key,
            text: write.text.trim().to_owned(),
            source: write.source,
            created_at: now,
            updated_at: now,
            confidence: write.confidence.clamp(0.0, 1.0),
            expires_at,
            superseded_by: None,
            tags: write.tags,
            scope_ref,
        };
        // 单条事件同时落新记录和取代关系；失败时内存不变。
        self.append(&MemoryEvent::Replace {
            record: record.clone(),
            supersedes: supersedes.clone(),
        })?;
        for old in supersedes {
            if let Some(existing) = state.records.iter_mut().find(|item| item.id == old) {
                existing.superseded_by = Some(id.clone());
            }
        }
        state.next_id += 1;
        state.records.push(record.clone());
        Ok(record)
    }

    async fn recall(
        &self,
        query: &str,
        session: &str,
        project: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, String> {
        let now = now_ms();
        let terms = query_terms(query);
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let state = self.state.lock().unwrap();
        let mut scored: Vec<(f32, MemoryRecord)> = state
            .records
            .iter()
            .filter(|record| record.superseded_by.is_none())
            .filter(|record| record.expires_at.map(|at| at > now).unwrap_or(true))
            .filter(|record| match record.scope.as_str() {
                "user" => true,
                // 旧日志没有 scope_ref。保留旧版全局可见语义，新记录按作用域归属隔离。
                "session" => {
                    record.scope_ref.is_none() || record.scope_ref.as_deref() == Some(session)
                }
                "project" => {
                    record.scope_ref.is_none()
                        || (project.is_some() && record.scope_ref.as_deref() == project)
                }
                _ => false,
            })
            .filter_map(|record| {
                let haystack = format!(
                    "{} {} {}",
                    record.text,
                    record.key.as_deref().unwrap_or(""),
                    record.tags.join(" ")
                )
                .to_lowercase();
                let hits = terms
                    .iter()
                    .filter(|term| haystack.contains(term.as_str()))
                    .count();
                if hits == 0 {
                    return None;
                }
                let relevance = hits as f32 / terms.len() as f32;
                let age_days = now.saturating_sub(record.updated_at) as f32 / 86_400_000.0;
                let recency = 1.0 / (1.0 + age_days);
                let score = relevance + 0.2 * record.confidence + 0.1 * recency;
                Some((score, record.clone()))
            })
            .collect();
        scored.sort_by(|left, right| {
            right
                .0
                .partial_cmp(&left.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.1.updated_at.cmp(&left.1.updated_at))
        });
        Ok(scored
            .into_iter()
            .take(limit)
            .map(|(_, record)| record)
            .collect())
    }

    async fn forget(&self, id: &str) -> Result<bool, String> {
        let mut state = self.state.lock().unwrap();
        let Some(index) = state.records.iter().position(|record| record.id == id) else {
            return Ok(false);
        };
        self.append(&MemoryEvent::Delete { id: id.to_owned() })?;
        state.records.remove(index);
        Ok(true)
    }
}

/// 记忆写入工具。模型显式调用；出处由调用上下文填入。
pub struct RememberTool {
    memory: std::sync::Arc<dyn Memory>,
}

impl RememberTool {
    pub fn new(memory: std::sync::Arc<dyn Memory>) -> Self {
        Self { memory }
    }
}

#[async_trait]
impl agent_core::Tool for RememberTool {
    fn name(&self) -> &str {
        "remember"
    }

    fn description(&self) -> &str {
        "Store a durable fact or preference for later turns. Use only when the user asks to remember something or a fact is clearly durable."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "Fact or preference to store." },
                "key": { "type": "string", "description": "Optional stable key; a new value supersedes the old one." },
                "kind": { "type": "string", "description": "fact, preference, or project." },
                "scope": { "type": "string", "description": "user, project, or session. Defaults to user." },
                "ttl_s": { "type": "integer", "minimum": 0, "description": "Optional lifetime in seconds." }
            },
            "required": ["text"],
            "additionalProperties": false
        })
    }

    fn class(
        &self,
        _args: &serde_json::Value,
        _ctx: &agent_core::ToolCtx<'_>,
    ) -> agent_core::ExecClass {
        agent_core::ExecClass::Parallel
    }

    async fn call(
        &self,
        ctx: &agent_core::ToolCtx<'_>,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, agent_core::ToolError> {
        let object = args
            .as_object()
            .ok_or_else(|| agent_core::ToolError::invalid_args("arguments must be an object"))?;
        for key in object.keys() {
            if !matches!(key.as_str(), "text" | "key" | "kind" | "scope" | "ttl_s") {
                return Err(agent_core::ToolError::invalid_args(format!(
                    "unknown argument: {key}"
                )));
            }
        }
        let text = object
            .get("text")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| agent_core::ToolError::invalid_args("text is required"))?;
        let ttl_s = match object.get("ttl_s") {
            Some(value) => Some(value.as_u64().ok_or_else(|| {
                agent_core::ToolError::invalid_args("ttl_s must be a non-negative integer")
            })?),
            None => None,
        };
        let scope = match object.get("scope") {
            Some(value) => value
                .as_str()
                .ok_or_else(|| agent_core::ToolError::invalid_args("scope must be a string"))?
                .to_owned(),
            None => "user".to_owned(),
        };
        let scope_ref = match scope.as_str() {
            "user" => None,
            "session" => Some(ctx.session.to_owned()),
            "project" => Some(ctx.workspace.display().to_string()),
            other => {
                return Err(agent_core::ToolError::invalid_args(format!(
                    "scope must be user, project, or session; got {other:?}"
                )))
            }
        };
        let kind = match object.get("kind") {
            Some(value) => value
                .as_str()
                .ok_or_else(|| agent_core::ToolError::invalid_args("kind must be a string"))?
                .to_owned(),
            None => "fact".to_owned(),
        };
        let key = match object.get("key") {
            Some(value) => Some(
                value
                    .as_str()
                    .ok_or_else(|| agent_core::ToolError::invalid_args("key must be a string"))?
                    .to_owned(),
            ),
            None => None,
        };
        let record = self
            .memory
            .remember(MemoryWrite {
                scope,
                kind,
                key,
                text: text.to_owned(),
                source: format!("turn:{}:step:{}:call:{}", ctx.turn, ctx.step, ctx.call_id),
                ttl_s,
                tags: Vec::new(),
                confidence: 1.0,
                scope_ref,
            })
            .await
            .map_err(agent_core::ToolError::io)?;
        Ok(serde_json::json!({
            "id": record.id,
            "scope": record.scope,
            "kind": record.kind,
        }))
    }
}

/// 记忆删除工具。
pub struct ForgetTool {
    memory: std::sync::Arc<dyn Memory>,
}

impl ForgetTool {
    pub fn new(memory: std::sync::Arc<dyn Memory>) -> Self {
        Self { memory }
    }
}

#[async_trait]
impl agent_core::Tool for ForgetTool {
    fn name(&self) -> &str {
        "forget"
    }

    fn description(&self) -> &str {
        "Delete a stored memory by id when the user asks to forget it."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "id": { "type": "string", "description": "Memory id." } },
            "required": ["id"],
            "additionalProperties": false
        })
    }

    fn class(
        &self,
        _args: &serde_json::Value,
        _ctx: &agent_core::ToolCtx<'_>,
    ) -> agent_core::ExecClass {
        agent_core::ExecClass::Parallel
    }

    async fn call(
        &self,
        _ctx: &agent_core::ToolCtx<'_>,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, agent_core::ToolError> {
        let object = args
            .as_object()
            .ok_or_else(|| agent_core::ToolError::invalid_args("arguments must be an object"))?;
        for key in object.keys() {
            if key != "id" {
                return Err(agent_core::ToolError::invalid_args(format!(
                    "unknown argument: {key}"
                )));
            }
        }
        let id = object
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| agent_core::ToolError::invalid_args("id is required"))?;
        let removed = self
            .memory
            .forget(id)
            .await
            .map_err(agent_core::ToolError::io)?;
        Ok(serde_json::json!({ "forgotten": removed }))
    }
}

fn query_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut ascii = String::new();
    for ch in query.chars() {
        if ch.is_ascii_alphanumeric() {
            ascii.push(ch.to_ascii_lowercase());
        } else {
            if ascii.len() >= 2 {
                terms.push(std::mem::take(&mut ascii));
            } else {
                ascii.clear();
            }
            if !ch.is_ascii() && !ch.is_whitespace() && !ch.is_ascii_punctuation() {
                terms.push(ch.to_string());
            }
        }
    }
    if ascii.len() >= 2 {
        terms.push(ascii);
    }
    terms
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::Tool;
    use std::sync::Arc;

    fn root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("agent-memory-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        path
    }

    fn write(text: &str, key: Option<&str>) -> MemoryWrite {
        MemoryWrite {
            scope: "user".to_owned(),
            kind: "fact".to_owned(),
            key: key.map(str::to_owned),
            text: text.to_owned(),
            source: "test".to_owned(),
            ttl_s: None,
            tags: Vec::new(),
            confidence: 1.0,
            scope_ref: None,
        }
    }

    #[tokio::test]
    async fn remembers_recalls_and_supersedes() {
        let memory = JsonlMemory::open(root("basic")).unwrap();
        memory
            .remember(write("the project uses pnpm", Some("package_manager")))
            .await
            .unwrap();
        let new = memory
            .remember(write("the project uses bun", Some("package_manager")))
            .await
            .unwrap();
        let hits = memory
            .recall("which package manager", "s1", None, 5)
            .await
            .unwrap();
        let texts: Vec<&str> = hits.iter().map(|hit| hit.text.as_str()).collect();
        assert!(texts.contains(&"the project uses bun"));
        assert!(
            !texts.contains(&"the project uses pnpm"),
            "the superseded record must not be recalled"
        );
        assert_eq!(new.key.as_deref(), Some("package_manager"));
    }

    #[tokio::test]
    async fn ttl_expires_and_forget_removes() {
        let memory = JsonlMemory::open(root("ttl")).unwrap();
        let mut input = write("temporary note about zebra", None);
        input.ttl_s = Some(0);
        memory.remember(input).await.unwrap();
        let hits = memory.recall("zebra", "s1", None, 5).await.unwrap();
        assert!(hits.is_empty());
        let record = memory
            .remember(write("durable note about zebra", None))
            .await
            .unwrap();
        assert!(memory.forget(&record.id).await.unwrap());
        assert!(!memory.forget(&record.id).await.unwrap());
    }

    #[tokio::test]
    async fn state_survives_reopen() {
        let dir = root("reopen");
        {
            let memory = JsonlMemory::open(&dir).unwrap();
            memory
                .remember(write("alpha beta preference", None))
                .await
                .unwrap();
        }
        let memory = JsonlMemory::open(&dir).unwrap();
        let hits = memory.recall("alpha", "s1", None, 5).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "alpha beta preference");
    }

    #[tokio::test]
    async fn remember_tool_writes_provenance() {
        let memory: Arc<dyn Memory> = Arc::new(JsonlMemory::open(root("tool")).unwrap());
        let tool = RememberTool::new(memory.clone());
        let args = serde_json::json!({ "text": "prefers tabs", "key": "indent" });
        let call = agent_core::ToolCall {
            id: "c1".to_owned(),
            name: "remember".to_owned(),
            args: args.clone(),
            invalid: None,
        };
        let cancel = tokio_util::sync::CancellationToken::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let lease = agent_core::Lease {
            session: "s1".to_owned(),
            owner: "w1".to_owned(),
            token: "t1".to_owned(),
        };
        let ctx = agent_core::ToolCtx {
            turn: "t1",
            session: "s1",
            step: 2,
            call_id: &call.id,
            workspace: std::path::Path::new("."),
            lease: &lease,
            cancel: &cancel,
            deadline,
            call_timeout: std::time::Duration::from_secs(5),
            output: None,
        };
        tool.call(&ctx, &args).await.unwrap();
        let hits = memory.recall("tabs", "s1", None, 5).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source, "turn:t1:step:2:call:c1");
    }

    #[tokio::test]
    async fn scopes_isolate_sessions_and_projects() {
        let memory = JsonlMemory::open(root("scopes")).unwrap();
        let remember = |scope: &str, scope_ref: Option<&str>, text: &str| {
            let mut input = write(text, None);
            input.scope = scope.to_owned();
            input.scope_ref = scope_ref.map(str::to_owned);
            input
        };
        memory
            .remember(remember("session", Some("s1"), "zebra session one"))
            .await
            .unwrap();
        memory
            .remember(remember("session", Some("s2"), "zebra session two"))
            .await
            .unwrap();
        memory
            .remember(remember("project", Some("/w1"), "zebra project one"))
            .await
            .unwrap();
        memory
            .remember(remember("project", Some("/w2"), "zebra project two"))
            .await
            .unwrap();
        let hits = memory.recall("zebra", "s1", Some("/w1"), 10).await.unwrap();
        let texts: Vec<&str> = hits.iter().map(|hit| hit.text.as_str()).collect();
        assert!(texts.contains(&"zebra session one"));
        assert!(texts.contains(&"zebra project one"));
        assert!(!texts.contains(&"zebra session two"));
        assert!(!texts.contains(&"zebra project two"));
    }

    #[tokio::test]
    async fn legacy_scoped_records_stay_visible_and_are_superseded() {
        let dir = root("legacy-scope");
        fs::create_dir_all(&dir).unwrap();
        let legacy = MemoryRecord {
            id: "m-1-1".to_owned(),
            scope: "session".to_owned(),
            kind: "fact".to_owned(),
            key: Some("lang".to_owned()),
            text: "legacy zebra fact".to_owned(),
            source: "test".to_owned(),
            created_at: 1,
            updated_at: 1,
            confidence: 1.0,
            expires_at: None,
            superseded_by: None,
            tags: Vec::new(),
            scope_ref: None,
        };
        let event = MemoryEvent::Replace {
            record: legacy,
            supersedes: Vec::new(),
        };
        fs::write(
            dir.join("memory.jsonl"),
            format!("{}\n", serde_json::to_string(&event).unwrap()),
        )
        .unwrap();
        let memory = JsonlMemory::open(&dir).unwrap();
        let hits = memory.recall("zebra", "s1", None, 5).await.unwrap();
        assert_eq!(hits.len(), 1);
        let mut input = write("new zebra fact", Some("lang"));
        input.scope = "session".to_owned();
        input.scope_ref = Some("s1".to_owned());
        memory.remember(input).await.unwrap();
        let hits = memory.recall("zebra", "s1", None, 5).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "new zebra fact");
    }

    #[tokio::test]
    async fn corrupt_memory_log_is_reported() {
        let dir = root("corrupt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("memory.jsonl"), "{not json}\n").unwrap();
        let error = match JsonlMemory::open(&dir) {
            Ok(_) => panic!("corrupt memory log must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }
}
