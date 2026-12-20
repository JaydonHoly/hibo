//! 语言中立的本地 Agent Host：HTTP/JSON + SSE。
//!
//! Host 只做协议转换、调度与进程生命周期；状态和执行规则归 `agent-runtime`。

use agent_config::{prepare_home, Config};
use agent_runtime::{
    Agent, AgentError, CompletionRequest, Delivery, LiveEvent, SessionRun, ToolOutputStream,
    TurnStatus, UserInput,
};
use agent_store::SessionEventRecord;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const HEARTBEAT_SECONDS: u64 = 15;

#[derive(Clone, Debug)]
pub struct HostOptions {
    pub home: PathBuf,
    pub workspace: PathBuf,
}

pub struct Host {
    pub agent: Arc<Agent>,
    pub scheduler: Arc<Scheduler>,
    pub listener: TcpListener,
    pub port: u16,
    pub home: PathBuf,
    pub workspace: PathBuf,
    pub api_file: PathBuf,
    _lock: File,
}

impl Host {
    pub async fn bind(options: HostOptions) -> Result<Self, String> {
        let home = options.home;
        let workspace = std::path::absolute(&options.workspace)
            .map_err(|error| format!("resolve workspace: {error}"))?;
        prepare_home(&home).map_err(|error| error.to_string())?;
        let loaded = Config::load(&home).map_err(|error| error.to_string())?;
        let agent = Agent::open(loaded.config.agent_config(&workspace))
            .map_err(|error| error.to_string())?;
        let agent = Arc::new(agent);
        fs::create_dir_all(home.join("run")).map_err(|error| error.to_string())?;
        let lock_path = home.join("run").join("agent.lock");
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|error| format!("open host lock: {error}"))?;
        if lock.try_lock().is_err() {
            return Err("another hibo instance owns this home".to_owned());
        }
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|error| format!("bind loopback: {error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("local address: {error}"))?
            .port();
        let api_file = home.join("run").join("api.json");
        let started_at = ms_to_rfc(now_ms());
        let info = json!({
            "pid": std::process::id(),
            "port": port,
            "home": home.display().to_string(),
            "workspace": workspace.display().to_string(),
            "started_at": started_at,
        });
        write_private_json(&api_file, &info).map_err(|error| error.to_string())?;
        let scheduler = Arc::new(Scheduler {
            agent: agent.clone(),
            running: Mutex::new(HashSet::new()),
        });
        Ok(Self {
            agent,
            scheduler,
            listener,
            port,
            home,
            workspace,
            api_file,
            _lock: lock,
        })
    }

    pub fn recover(&self) {
        let sessions = self.agent.recoverable_sessions().unwrap_or_default();
        for session in sessions {
            self.scheduler.wake(&session);
        }
    }

    pub async fn serve(self) -> Result<(), String> {
        let host = Arc::new(self);
        host.recover();
        loop {
            let (stream, _) = host
                .listener
                .accept()
                .await
                .map_err(|error| error.to_string())?;
            let host = host.clone();
            tokio::spawn(async move {
                let _ = handle_connection(stream, host).await;
            });
        }
    }
}

pub struct Scheduler {
    agent: Arc<Agent>,
    running: Mutex<HashSet<String>>,
}

impl Scheduler {
    pub fn wake(self: &Arc<Self>, session: &str) {
        {
            let mut running = self.running.lock().unwrap();
            if !running.insert(session.to_owned()) {
                return;
            }
        }
        let this = self.clone();
        let session = session.to_owned();
        tokio::spawn(async move {
            this.run(session).await;
        });
    }

    async fn run(self: Arc<Self>, session: String) {
        loop {
            let outcome = self.agent.run_session(&session).await;
            let mut running = self.running.lock().unwrap();
            let idle = matches!(outcome, Ok(SessionRun::Idle { .. }));
            let pending = idle && self.agent.has_pending(&session).unwrap_or(false);
            if pending {
                drop(running);
                continue;
            }
            running.remove(&session);
            break;
        }
    }

}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn ms_to_rfc(ms: u64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms as i64)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

fn write_private_json(path: &Path, value: &Value) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error))?;
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&temp)?;
    file.write_all(text.as_bytes())?;
    file.sync_data()?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&temp, path)
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_request(stream: &mut TcpStream) -> Result<Request, (u16, String)> {
    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = find_header_end(&buffer) {
            break position;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Err((431, "request headers too large".to_owned()));
        }
        let read = tokio::time::timeout(Duration::from_secs(15), stream.read(&mut chunk))
            .await
            .map_err(|_| (408, "request timeout".to_owned()))?
            .map_err(|error| (400, error.to_string()))?;
        if read == 0 {
            return Err((400, "connection closed before request".to_owned()));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let header_text = String::from_utf8(buffer[..header_end].to_vec())
        .map_err(|_| (400, "request headers are not UTF-8".to_owned()))?;
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().ok_or((400, "missing request line".to_owned()))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or((400, "missing method".to_owned()))?
        .to_owned();
    let target = parts
        .next()
        .ok_or((400, "missing path".to_owned()))?
        .to_owned();
    let (raw_path, raw_query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target.as_str(), ""),
    };
    let path = percent_decode(raw_path);
    let mut query = HashMap::new();
    for pair in raw_query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(percent_decode(key), percent_decode(value));
    }
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        return Err((413, "request body too large".to_owned()));
    }
    let body_start = header_end + 4;
    let mut body = buffer[body_start..].to_vec();
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let take = remaining.min(chunk.len());
        let read = tokio::time::timeout(Duration::from_secs(60), stream.read(&mut chunk[..take]))
            .await
            .map_err(|_| (408, "request body timeout".to_owned()))?
            .map_err(|error| (400, error.to_string()))?;
        if read == 0 {
            return Err((400, "connection closed while reading body".to_owned()));
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Ok(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&text[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn write_json(stream: &mut TcpStream, status: u16, body: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(body)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error))?;
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reason_phrase(status),
        bytes.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

async fn write_empty(stream: &mut TcpStream, status: u16) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        reason_phrase(status)
    );
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await
}

async fn write_error(
    stream: &mut TcpStream,
    status: u16,
    code: &str,
    message: &str,
    retryable: bool,
    request_id: &str,
) -> std::io::Result<()> {
    write_json(
        stream,
        status,
        &json!({
            "error": {
                "code": code,
                "message": message,
                "retryable": retryable,
                "request_id": request_id,
            }
        }),
    )
    .await
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        504 => "Gateway Timeout",
        _ => "OK",
    }
}

async fn handle_connection(mut stream: TcpStream, host: Arc<Host>) -> Result<(), String> {
    let request = match read_request(&mut stream).await {
        Ok(request) => request,
        Err((status, message)) => {
            let _ = write_error(&mut stream, status, "invalid_argument", &message, false, "").await;
            return Ok(());
        }
    };
    let request_id = request
        .headers
        .get("x-request-id")
        .cloned()
        .unwrap_or_else(|| {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            format!("req-{}-{}", now_ms(), NEXT.fetch_add(1, Ordering::Relaxed))
        });
    let method = request.method.clone();
    let path = request.path.clone();

    if method == "GET" && path == "/health" {
        let _ = write_json(&mut stream, 200, &json!({"status": "ok"})).await;
        return Ok(());
    }

    let segments: Vec<&str> = path
        .trim_start_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    match (method.as_str(), segments.as_slice()) {
        ("POST", ["complete"]) => {
            match parse_complete_request(&request.body) {
                Ok(completion) => match host.agent.complete_once(completion).await {
                    Ok(response) => {
                        let body = json!({
                            "text": response.text,
                            "finish": response.finish,
                            "usage": response.usage,
                        });
                        let _ = write_json(&mut stream, 200, &body).await;
                    }
                    Err(error) => {
                        let status = status_for_error(&error);
                        let _ = write_error(
                            &mut stream,
                            status,
                            &error.code,
                            &error.message,
                            error.retryable,
                            &request_id,
                        )
                        .await;
                    }
                },
                Err(message) => {
                    let _ = write_error(
                        &mut stream,
                        400,
                        "invalid_argument",
                        &message,
                        false,
                        &request_id,
                    )
                    .await;
                }
            }
        }
        ("POST", ["attachments"]) => {
            let name = request
                .headers
                .get("x-file-name")
                .cloned()
                .unwrap_or_else(|| "attachment".to_owned());
            let media_type = request.headers.get("content-type").map(String::as_str);
            match host.agent.add_attachment(&name, media_type, &request.body) {
                Ok(record) => {
                    let body = json!({
                        "id": record.attachment_id,
                        "name": record.name,
                        "media_type": record.media_type,
                        "size": record.size,
                    });
                    let _ = write_json(&mut stream, 201, &body).await;
                }
                Err(error) => {
                    let status = status_for_error(&error);
                    let _ = write_error(
                        &mut stream,
                        status,
                        &error.code,
                        &error.message,
                        error.retryable,
                        &request_id,
                    )
                    .await;
                }
            }
        }
        ("POST", ["sessions", session, "messages"]) => {
            match parse_message_request(&request.body) {
                Ok((client_id, delivery, input)) => {
                    match host
                        .agent
                        .submit_message(session, &client_id, delivery, input)
                        .await
                    {
                        Ok(receipt) => {
                            host.scheduler.wake(session);
                            let body = json!({
                                "message_id": receipt.message_id,
                                "seq": receipt.seq,
                            });
                            let _ = write_json(&mut stream, 202, &body).await;
                        }
                        Err(error) => {
                            let status = status_for_error(&error);
                            let _ = write_error(
                                &mut stream,
                                status,
                                &error.code,
                                &error.message,
                                error.retryable,
                                &request_id,
                            )
                            .await;
                        }
                    }
                }
                Err(message) => {
                    let _ = write_error(
                        &mut stream,
                        400,
                        "invalid_argument",
                        &message,
                        false,
                        &request_id,
                    )
                    .await;
                }
            }
        }
        ("POST", ["sessions", session, "cancel"]) => {
            match host.agent.cancel_active_turn(session).await {
                Ok(status) => {
                    let label = match status {
                        Some(TurnStatus::Running) => "running",
                        Some(TurnStatus::Canceled) => "canceled",
                        Some(TurnStatus::Completed) => "completed",
                        Some(TurnStatus::Failed) => "failed",
                        None => "idle",
                    };
                    let _ = write_json(&mut stream, 202, &json!({"status": label})).await;
                }
                Err(error) => {
                    let status = status_for_error(&error);
                    let _ = write_error(
                        &mut stream,
                        status,
                        &error.code,
                        &error.message,
                        error.retryable,
                        &request_id,
                    )
                    .await;
                }
            }
        }
        ("POST", ["sessions", session, "resume"]) => {
            host.scheduler.wake(session);
            let _ = write_json(&mut stream, 202, &json!({"accepted": true})).await;
        }
        ("GET", ["sessions", session]) => {
            match host.agent.session_snapshot(session).await {
                Ok(snapshot) => {
                    let turns: Vec<Value> = snapshot
                        .turns
                        .into_iter()
                        .map(|turn| {
                            json!({
                                "turn_id": turn.turn_id,
                                "status": turn.status,
                                "text": turn.final_text,
                                "usage": turn.usage,
                            })
                        })
                        .collect();
                    let blocked = snapshot.blocked.map(|blocked| {
                        json!({
                            "turn_id": blocked.turn_id,
                            "code": blocked.code,
                            "message": blocked.message,
                            "retryable": blocked.retryable,
                        })
                    });
                    let _ = write_json(
                        &mut stream,
                        200,
                        &json!({"turns": turns, "blocked": blocked}),
                    )
                    .await;
                }
                Err(error) => {
                    let status = status_for_error(&error);
                    let _ = write_error(
                        &mut stream,
                        status,
                        &error.code,
                        &error.message,
                        error.retryable,
                        &request_id,
                    )
                    .await;
                }
            }
        }
        ("DELETE", ["sessions", session]) => {
            match host.agent.purge_session_data(session) {
                Ok(()) => {
                    let _ = write_empty(&mut stream, 204).await;
                }
                Err(error) => {
                    let status = status_for_error(&error);
                    let _ = write_error(
                        &mut stream,
                        status,
                        &error.code,
                        &error.message,
                        error.retryable,
                        &request_id,
                    )
                    .await;
                }
            }
        }
        ("GET", ["sessions", session, "events"]) => {
            let after = cursor_from_request(&request);
            let sse = accepts_sse(&request.headers);
            let turn_filter = request.query.get("turn_id").map(String::as_str);
            let _ = stream_session_events(
                &mut stream,
                &host,
                session,
                after,
                sse,
                turn_filter,
            )
            .await;
        }
        _ => {
            let _ = write_error(
                &mut stream,
                404,
                "not_found",
                "unknown endpoint",
                false,
                &request_id,
            )
            .await;
        }
    }
    let _ = stream.flush().await;
    Ok(())
}

fn accepts_sse(headers: &HashMap<String, String>) -> bool {
    headers
        .get("accept")
        .map(|value| value.to_ascii_lowercase().contains("text/event-stream"))
        .unwrap_or(false)
}

fn cursor_from_request(request: &Request) -> u64 {
    let raw = request
        .query
        .get("after")
        .or_else(|| request.query.get("cursor"))
        .cloned()
        .or_else(|| request.headers.get("last-event-id").cloned());
    raw.and_then(|value| value.parse::<u64>().ok()).unwrap_or(0)
}

fn parse_complete_request(body: &[u8]) -> Result<CompletionRequest, String> {
    let value: Value =
        serde_json::from_slice(body).map_err(|error| format!("invalid JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "request body must be a JSON object".to_owned())?;
    let prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .ok_or_else(|| "prompt is required".to_owned())?
        .to_owned();
    let system = match object.get("system") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err("system must be a string".to_owned()),
    };
    let thinking = match object.get("thinking") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err("thinking must be a string".to_owned()),
    };
    Ok(CompletionRequest {
        system,
        prompt,
        thinking,
    })
}

fn next_client_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!(
        "auto-{}-{}",
        now_ms(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn parse_message_request(body: &[u8]) -> Result<(String, Delivery, UserInput), String> {
    let value: Value =
        serde_json::from_slice(body).map_err(|error| format!("invalid JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "request body must be a JSON object".to_owned())?;
    let client_id = match object.get("client_id") {
        None | Some(Value::Null) => next_client_id(),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err("client_id must not be empty".to_owned());
            }
            trimmed.to_owned()
        }
        Some(_) => return Err("client_id must be a string".to_owned()),
    };
    let delivery = match object
        .get("delivery")
        .and_then(Value::as_str)
        .unwrap_or("steer")
    {
        "steer" => Delivery::Steer,
        "interrupt" => Delivery::Interrupt,
        "next_turn" => Delivery::NextTurn,
        other => return Err(format!("unsupported delivery: {other}")),
    };
    let text = match object.get("text") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err("text must be a string".to_owned()),
    };
    let attachment_ids = match object.get("attachments") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "attachments must be strings".to_owned())
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(Value::Null) | None => Vec::new(),
        Some(_) => return Err("attachments must be an array".to_owned()),
    };
    Ok((
        client_id,
        delivery,
        UserInput {
            text,
            attachment_ids,
        },
    ))
}

fn status_for_error(error: &AgentError) -> u16 {
    match error.code.as_str() {
        "invalid_argument" => 400,
        "not_found" => 404,
        "idempotency_conflict" | "busy" => 409,
        "context_too_large" => 413,
        "rate_limited" => 429,
        "auth" | "network" | "incomplete" | "server" | "protocol" => 502,
        "timeout" => 504,
        _ => 500,
    }
}

fn record_envelope(record: &SessionEventRecord) -> Value {
    let mut data = serde_json::to_value(&record.event).unwrap_or(Value::Null);
    let event_type = data
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .replace('_', ".");
    if let Some(object) = data.as_object_mut() {
        object.remove("type");
        object.remove("turn_id");
        if event_type == "turn.ended" {
            if let Some(Value::Object(end)) = object.remove("end") {
                for (key, value) in end {
                    object.insert(key, value);
                }
            }
        }
    }
    json!({
        "seq": record.seq,
        "type": event_type,
        "ts": ms_to_rfc(record.ts),
        "turn_id": record.event.turn_id(),
        "data": data,
    })
}

fn delta_envelope(turn_id: &str, step: u32, attempt: u32, delta: &agent_runtime::LiveEvent) -> Option<Value> {
    let LiveEvent::Delta {
        turn_id: event_turn,
        step: event_step,
        attempt: event_attempt,
        delta,
        ..
    } = delta
    else {
        return None;
    };
    let _ = (turn_id, step, attempt);
    let mut data = serde_json::Map::new();
    data.insert("turn_id".to_owned(), Value::String(event_turn.clone()));
    data.insert("step".to_owned(), json!(event_step));
    data.insert("attempt".to_owned(), json!(event_attempt));
    if let Some(text) = &delta.text {
        data.insert("text".to_owned(), Value::String(text.clone()));
    }
    if let Some(reasoning) = &delta.reasoning {
        data.insert("reasoning".to_owned(), Value::String(reasoning.clone()));
    }
    Some(json!({
        "seq": null,
        "type": "model.delta",
        "ts": ms_to_rfc(now_ms()),
        "turn_id": event_turn,
        "data": Value::Object(data),
    }))
}

async fn write_chunk(stream: &mut TcpStream, payload: &[u8]) -> std::io::Result<()> {
    let head = format!("{:x}\r\n", payload.len());
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(payload).await?;
    stream.write_all(b"\r\n").await?;
    stream.flush().await
}

async fn begin_sse(stream: &mut TcpStream) -> std::io::Result<()> {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nX-Accel-Buffering: no\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n";
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await
}

async fn send_durable_sse(
    stream: &mut TcpStream,
    record: &SessionEventRecord,
) -> std::io::Result<()> {
    let envelope = record_envelope(record);
    let event_type = envelope
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let payload = format!(
        "id: {}\nevent: {}\ndata: {}\n\n",
        record.seq,
        event_type,
        serde_json::to_string(&envelope).unwrap_or_else(|_| "{}".to_owned())
    );
    write_chunk(stream, payload.as_bytes()).await
}

fn tool_output_envelope(
    turn_id: &str,
    step: u32,
    call_id: &str,
    stream: ToolOutputStream,
    text: &str,
) -> Value {
    json!({
        "seq": null,
        "type": "tool.output.delta",
        "ts": ms_to_rfc(now_ms()),
        "turn_id": turn_id,
        "data": {
            "turn_id": turn_id,
            "step": step,
            "call_id": call_id,
            "stream": stream.as_str(),
            "text": text,
        },
    })
}

async fn send_live_sse(
    stream: &mut TcpStream,
    event_type: &str,
    envelope: &Value,
) -> std::io::Result<()> {
    let payload = format!(
        "event: {event_type}\ndata: {}\n\n",
        serde_json::to_string(envelope).unwrap_or_else(|_| "{}".to_owned())
    );
    write_chunk(stream, payload.as_bytes()).await
}

async fn end_sse(stream: &mut TcpStream) -> std::io::Result<()> {
    stream.write_all(b"0\r\n\r\n").await?;
    stream.flush().await
}

fn matches_turn(record: &SessionEventRecord, turn_filter: Option<&str>) -> bool {
    turn_filter
        .map(|turn| record.event.turn_id() == Some(turn))
        .unwrap_or(true)
}

async fn stream_session_events(
    stream: &mut TcpStream,
    host: &Arc<Host>,
    session: &str,
    after: u64,
    sse: bool,
    turn_filter: Option<&str>,
) -> Result<(), String> {
    if !sse {
        let events = host
            .agent
            .session_events(session, after)
            .map_err(|error| error.to_string())?;
        let envelopes: Vec<Value> = events
            .iter()
            .filter(|record| matches_turn(record, turn_filter))
            .map(record_envelope)
            .collect();
        write_json(stream, 200, &json!({"events": envelopes}))
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }
    let mut receiver = host.agent.live_subscribe();
    begin_sse(stream)
        .await
        .map_err(|error| error.to_string())?;
    let replay = host
        .agent
        .session_events(session, after)
        .map_err(|error| error.to_string())?;
    let mut last_seq = after;
    for record in &replay {
        if record.seq <= last_seq || !matches_turn(record, turn_filter) {
            continue;
        }
        send_durable_sse(stream, record)
            .await
            .map_err(|error| error.to_string())?;
        last_seq = record.seq;
    }
    let mut heartbeat = tokio::time::interval(Duration::from_secs(HEARTBEAT_SECONDS));
    heartbeat.tick().await;
    loop {
        tokio::select! {
            message = receiver.recv() => {
                match message {
                    Ok(LiveEvent::Durable { session: event_session, record }) => {
                        if event_session != session || record.seq <= last_seq {
                            continue;
                        }
                        if !matches_turn(&record, turn_filter) {
                            continue;
                        }
                        if send_durable_sse(stream, &record).await.is_err() {
                            break;
                        }
                        last_seq = record.seq;
                    }
                    Ok(LiveEvent::Delta { session: event_session, turn_id, step, attempt, delta }) => {
                        if event_session != session {
                            continue;
                        }
                        if let Some(turn) = turn_filter {
                            if turn_id != turn {
                                continue;
                            }
                        }
                        let delta_event = LiveEvent::Delta { session: event_session, turn_id: turn_id.clone(), step, attempt, delta };
                        if let Some(envelope) = delta_envelope(&turn_id, step, attempt, &delta_event) {
                            if send_live_sse(stream, "model.delta", &envelope).await.is_err() {
                                break;
                            }
                        }
                    }
                    Ok(LiveEvent::ToolOutput { session: event_session, turn_id, step, call_id, stream: tool_stream, text }) => {
                        if event_session != session {
                            continue;
                        }
                        if let Some(turn) = turn_filter {
                            if turn_id != turn {
                                continue;
                            }
                        }
                        let envelope = tool_output_envelope(&turn_id, step, &call_id, tool_stream, &text);
                        if send_live_sse(stream, "tool.output.delta", &envelope).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let replay = host.agent.session_events(session, last_seq).unwrap_or_default();
                        for record in &replay {
                            if record.seq <= last_seq || !matches_turn(record, turn_filter) {
                                continue;
                            }
                            if send_durable_sse(stream, record).await.is_err() {
                                return Ok(());
                            }
                            last_seq = record.seq;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = heartbeat.tick() => {
                if write_chunk(stream, b": ping\n\n").await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = end_sse(stream).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(code: &str) -> AgentError {
        AgentError::new(code, "test")
    }

    #[test]
    fn model_error_codes_map_to_http_statuses() {
        assert_eq!(status_for_error(&error("invalid_argument")), 400);
        assert_eq!(status_for_error(&error("context_too_large")), 413);
        assert_eq!(status_for_error(&error("rate_limited")), 429);
        for code in ["auth", "network", "incomplete", "server", "protocol"] {
            assert_eq!(status_for_error(&error(code)), 502);
        }
        assert_eq!(status_for_error(&error("timeout")), 504);
    }

    #[test]
    fn complete_request_parses_optional_fields() {
        let request = parse_complete_request(br#"{"prompt":"hi"}"#).unwrap();
        assert_eq!(request.system, "");
        assert!(request.thinking.is_none());

        let request =
            parse_complete_request(br#"{"prompt":"hi","system":"s","thinking":"off"}"#).unwrap();
        assert_eq!(request.system, "s");
        assert_eq!(request.thinking.as_deref(), Some("off"));

        assert!(parse_complete_request(br#"{"prompt":1}"#).is_err());
        assert!(parse_complete_request(br#"{"prompt":"hi","system":1}"#).is_err());
        assert!(parse_complete_request(br#"{"prompt":"hi","thinking":1}"#).is_err());
        assert!(parse_complete_request(b"[]").is_err());
    }

    #[test]
    fn tool_output_envelope_is_live_only_and_snake_case() {
        let envelope = tool_output_envelope("t1", 2, "call_1", ToolOutputStream::Stderr, "oops\n");
        assert_eq!(envelope["seq"], Value::Null);
        assert_eq!(envelope["type"], "tool.output.delta");
        assert_eq!(envelope["turn_id"], "t1");
        assert_eq!(
            envelope["data"],
            json!({
                "turn_id": "t1",
                "step": 2,
                "call_id": "call_1",
                "stream": "stderr",
                "text": "oops\n",
            })
        );
    }

    #[test]
    fn message_request_is_flat_and_client_id_is_optional() {
        let (client_id, delivery, input) =
            parse_message_request(br#"{"text":"hi","attachments":["att_1"]}"#).unwrap();
        assert!(!client_id.is_empty());
        assert_eq!(delivery, Delivery::Steer);
        assert_eq!(input.text, "hi");
        assert_eq!(input.attachment_ids, vec!["att_1"]);

        let (client_id, delivery, input) = parse_message_request(
            br#"{"client_id":"c1","delivery":"interrupt","text":"stop"}"#,
        )
        .unwrap();
        assert_eq!(client_id, "c1");
        assert_eq!(delivery, Delivery::Interrupt);
        assert_eq!(input.text, "stop");

        assert!(parse_message_request(br#"{"text":1}"#).is_err());
        assert!(parse_message_request(br#"{"text":"hi","attachments":[1]}"#).is_err());
        assert!(parse_message_request(br#"{"client_id":"  ","text":"hi"}"#).is_err());
    }
}

