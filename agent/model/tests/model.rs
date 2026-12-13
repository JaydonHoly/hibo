//! 模型客户端行为：两个协议、重试、超时与取消。

use agent_core::{Message, Model, ModelErrorKind, Outcome, ToolCall, ToolSpec};
use agent_model::{Client, ModelSettings, Protocol, DEFAULT_SYSTEM_PROMPT};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
    delay: Duration,
}

impl Reply {
    fn sse(body: &str) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type", "text/event-stream".to_owned())],
            body: body.to_owned(),
            delay: Duration::ZERO,
        }
    }

    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: vec![("content-type", "application/json".to_owned())],
            body: body.to_string(),
            delay: Duration::ZERO,
        }
    }

    fn retry_after(mut self, seconds: &str) -> Self {
        self.headers.push(("retry-after", seconds.to_owned()));
        self
    }
}

#[derive(Clone)]
struct Recorded {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

struct Stub {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Recorded>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Stub {
    async fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let handle = tokio::spawn(async move {
            let mut replies = replies.into_iter();
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let request = read_request(&mut socket).await;
                recorded.lock().unwrap().push(request);
                let Some(reply) = replies.next() else {
                    // 没有脚本回复：保持连接，直到客户端取消或超时。
                    let mut byte = [0u8; 1];
                    let _ = socket.read(&mut byte).await;
                    continue;
                };
                tokio::time::sleep(reply.delay).await;
                let mut response = format!(
                    "HTTP/1.1 {} {}\r\ncontent-length: {}\r\nconnection: close\r\n",
                    reply.status,
                    reason(reply.status),
                    reply.body.len()
                );
                for (name, value) in &reply.headers {
                    response.push_str(&format!("{name}: {value}\r\n"));
                }
                response.push_str("\r\n");
                response.push_str(&reply.body);
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        Self {
            addr,
            requests,
            handle,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        401 => "Unauthorized",
        429 => "Too Many Requests",
        _ => "Error",
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn read_request(socket: &mut TcpStream) -> Recorded {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        let read = socket.read(&mut chunk).await.unwrap_or(0);
        assert!(read > 0, "connection closed before the request headers");
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(index) = find(&buffer, b"\r\n\r\n") {
            break index + 4;
        }
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();

    let mut headers = Vec::new();
    let mut content_length = 0;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_owned();
        if name == "content-length" {
            content_length = value.parse().unwrap_or(0);
        }
        headers.push((name, value));
    }

    while buffer.len() < header_end + content_length {
        let read = socket.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let end = (header_end + content_length).min(buffer.len());
    let body = serde_json::from_slice(&buffer[header_end..end]).unwrap_or(Value::Null);

    Recorded {
        method,
        path,
        headers,
        body,
    }
}

fn messages() -> Vec<Message> {
    vec![
        Message::User("hi".to_owned()),
        Message::Assistant {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "call_1".to_owned(),
                name: "echo".to_owned(),
                args: json!({ "x": 1 }),
            }],
        },
        Message::Tool {
            call_id: "call_1".to_owned(),
            outcome: Outcome::Ok(json!({ "ok": true })),
        },
    ]
}

fn tools() -> Vec<ToolSpec> {
    vec![ToolSpec {
        name: "echo".to_owned(),
        description: "Echo the arguments back.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": { "x": { "type": "number" } },
            "required": ["x"]
        }),
    }]
}

fn settings(stub: &Stub, provider: &str) -> ModelSettings {
    ModelSettings {
        provider: provider.to_owned(),
        base_url: stub.base_url(),
        model: "test-model".to_owned(),
        api_key: Some("sk-test-0123456789".to_owned()),
        timeout_s: 5,
    }
}

#[tokio::test]
async fn openai_compatible_maps_the_transcript_and_streams_tool_calls() {
    let stub = Stub::start(vec![Reply::sse(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}],\"error\":null}\n\n\
         data: {\"choices\":[{\"delta\":{\"content\":\"lo \"}}]}\n\n\
         data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_2\",\"function\":{\"name\":\"echo\",\"arguments\":\"{\\\"x\\\":\"}}]}}]}\n\n\
         data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"2}\"}}]}}]}\n\n\
         data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
         data: [DONE]\n\n",
    )])
    .await;

    let client = Client::new(settings(&stub, "openai-compatible"), None).unwrap();
    let response = client
        .complete(&messages(), &tools(), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(response.text, "Hello ");
    assert_eq!(
        response.tool_calls,
        vec![ToolCall {
            id: "call_2".to_owned(),
            name: "echo".to_owned(),
            args: json!({ "x": 2 }),
        }]
    );

    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/chat/completions");
    assert_eq!(
        request.header("authorization"),
        Some("Bearer sk-test-0123456789")
    );
    assert_eq!(request.body["model"], "test-model");
    assert_eq!(request.body["stream"], true);
    assert_eq!(
        request.body["messages"][0],
        json!({ "role": "system", "content": DEFAULT_SYSTEM_PROMPT })
    );
    assert_eq!(
        request.body["messages"][1],
        json!({ "role": "user", "content": "hi" })
    );
    assert_eq!(request.body["messages"][2]["content"], Value::Null);
    assert_eq!(
        request.body["messages"][2]["tool_calls"][0]["function"]["arguments"],
        "{\"x\":1}"
    );
    assert_eq!(
        request.body["messages"][3],
        json!({
            "role": "tool",
            "tool_call_id": "call_1",
            "content": "{\"ok\":true}"
        })
    );
    assert_eq!(request.body["tools"][0]["function"]["name"], "echo");
    assert_eq!(
        request.body["tools"][0]["function"]["description"],
        "Echo the arguments back."
    );
    assert_eq!(
        request.body["tools"][0]["function"]["parameters"]["required"],
        json!(["x"])
    );
}

#[tokio::test]
async fn anthropic_maps_the_transcript_and_merges_tool_results() {
    let stub = Stub::start(vec![Reply::sse(
        "event: message_start\n\
         data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\n\
         event: content_block_start\n\
         data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
         event: content_block_delta\n\
         data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n\
         event: content_block_stop\n\
         data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
         event: content_block_start\n\
         data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"echo\",\"input\":{}}}\n\n\
         event: content_block_delta\n\
         data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"x\\\":2}\"}}\n\n\
         event: content_block_stop\n\
         data: {\"type\":\"content_block_stop\",\"index\":1}\n\n\
         event: message_delta\n\
         data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null}}\n\n\
         event: message_stop\n\
         data: {\"type\":\"message_stop\"}\n\n",
    )])
    .await;

    let client = Client::new(settings(&stub, "anthropic"), Some("custom prompt")).unwrap();
    let transcript = vec![
        Message::User("hi".to_owned()),
        Message::Assistant {
            text: "working".to_owned(),
            tool_calls: vec![
                ToolCall {
                    id: "call_1".to_owned(),
                    name: "echo".to_owned(),
                    args: json!({ "x": 1 }),
                },
                ToolCall {
                    id: "call_2".to_owned(),
                    name: "echo".to_owned(),
                    args: json!({ "x": 2 }),
                },
            ],
        },
        Message::Tool {
            call_id: "call_1".to_owned(),
            outcome: Outcome::Ok(json!(1)),
        },
        Message::Tool {
            call_id: "call_2".to_owned(),
            outcome: Outcome::Err("boom".to_owned()),
        },
    ];

    let response = client
        .complete(&transcript, &tools(), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(response.text, "Hello");
    assert_eq!(
        response.tool_calls,
        vec![ToolCall {
            id: "toolu_1".to_owned(),
            name: "echo".to_owned(),
            args: json!({ "x": 2 }),
        }]
    );

    let requests = stub.requests();
    let request = &requests[0];
    assert_eq!(request.path, "/v1/messages");
    assert_eq!(request.header("x-api-key"), Some("sk-test-0123456789"));
    assert_eq!(request.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(request.body["system"], "custom prompt");
    assert_eq!(request.body["max_tokens"], 8192);
    assert_eq!(
        request.body["messages"][1]["content"][0],
        json!({ "type": "text", "text": "working" })
    );
    assert_eq!(
        request.body["messages"][1]["content"][1],
        json!({ "type": "tool_use", "id": "call_1", "name": "echo", "input": { "x": 1 } })
    );
    assert_eq!(
        request.body["messages"][2]["content"][0],
        json!({
            "type": "tool_result",
            "tool_use_id": "call_1",
            "content": "1",
            "is_error": false
        })
    );
    assert_eq!(
        request.body["messages"][2]["content"][1]["is_error"],
        json!(true)
    );
    assert_eq!(
        request.body["tools"][0]["input_schema"]["required"],
        json!(["x"])
    );
}

#[tokio::test]
async fn rate_limits_are_retried() {
    let stub = Stub::start(vec![
        Reply::json(429, json!({ "error": { "message": "rate limited" } })).retry_after("0"),
        Reply::sse("data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"),
    ])
    .await;

    let client = Client::new(settings(&stub, "openai-compatible"), None).unwrap();
    let response = client
        .complete(&[], &[], &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(response.text, "ok");
    assert_eq!(
        stub.requests().len(),
        2,
        "the retry repeats the same request"
    );
}

#[tokio::test]
async fn auth_errors_are_not_retried() {
    let stub = Stub::start(vec![Reply::json(
        401,
        json!({ "error": { "message": "bad key sk-test-0123456789" } }),
    )])
    .await;

    let client = Client::new(settings(&stub, "openai-compatible"), None).unwrap();
    let error = client
        .complete(&[], &[], &CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(error.kind, ModelErrorKind::Auth);
    assert!(error.message.contains("401"), "{error}");
    assert!(error.message.contains("bad key"), "{error}");
    assert!(!error.message.contains("sk-test-0123456789"), "{error}");
    assert!(error.message.contains("[redacted]"), "{error}");
    assert_eq!(stub.requests().len(), 1);
}

#[tokio::test]
async fn raw_error_bodies_are_not_echoed() {
    let stub = Stub::start(vec![Reply {
        status: 400,
        headers: vec![("content-type", "text/html".to_owned())],
        body: "<html>upstream failed with sk-test-0123456789</html>".to_owned(),
        delay: Duration::ZERO,
    }])
    .await;

    let client = Client::new(settings(&stub, "openai-compatible"), None).unwrap();
    let error = client
        .complete(&[], &[], &CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(error.kind, ModelErrorKind::Protocol);
    assert_eq!(error.message, "provider returned 400 Bad Request");
    assert_eq!(stub.requests().len(), 1);
}

#[tokio::test]
async fn stream_error_messages_are_redacted() {
    let stub = Stub::start(vec![Reply::sse(
        "data: {\"error\":{\"message\":\"bad key sk-test-0123456789\"}}\n\n",
    )])
    .await;

    let client = Client::new(settings(&stub, "openai-compatible"), None).unwrap();
    let error = client
        .complete(&[], &[], &CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(error.kind, ModelErrorKind::Protocol);
    assert!(!error.message.contains("sk-test-0123456789"), "{error}");
    assert!(error.message.contains("[redacted]"), "{error}");
    assert_eq!(stub.requests().len(), 1);
}

#[tokio::test]
async fn incomplete_streams_are_retried() {
    let stub = Stub::start(vec![
        Reply::sse("data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n"),
        Reply::sse("data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"),
    ])
    .await;

    let client = Client::new(settings(&stub, "openai-compatible"), None).unwrap();
    let response = client
        .complete(&[], &[], &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(response.text, "done", "the partial attempt is discarded");
    assert_eq!(stub.requests().len(), 2);
}

#[tokio::test]
async fn a_silent_provider_times_out_without_retrying() {
    let stub = Stub::start(Vec::new()).await;
    let mut settings = settings(&stub, "openai-compatible");
    settings.timeout_s = 1;

    let client = Client::new(settings, None).unwrap();
    let error = client
        .complete(&[], &[], &CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(error.kind, ModelErrorKind::Timeout);
    assert_eq!(stub.requests().len(), 1);
}

#[tokio::test]
async fn cancelling_the_token_aborts_the_call() {
    let stub = Stub::start(Vec::new()).await;
    let client = Arc::new(Client::new(settings(&stub, "openai-compatible"), None).unwrap());
    let cancel = CancellationToken::new();

    let call = {
        let client = client.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            client
                .complete(&[], &[], &cancel)
                .await
                .map_err(|error| error.kind)
        })
    };

    tokio::time::sleep(Duration::from_millis(100)).await;
    cancel.cancel();

    assert_eq!(call.await.unwrap().unwrap_err(), ModelErrorKind::Cancelled);
}

#[tokio::test]
async fn unknown_providers_are_rejected_at_construction() {
    let stub = Stub::start(Vec::new()).await;
    let error = Client::new(settings(&stub, "unknown"), None).unwrap_err();

    assert_eq!(error.kind, ModelErrorKind::Protocol);
    assert!(error.message.contains("openai-compatible"), "{error}");
    assert!(error.message.contains("anthropic"), "{error}");
}

#[test]
fn protocol_ids_match_the_config_values() {
    for id in Protocol::IDS {
        assert!(Protocol::parse(id).is_some(), "{id}");
    }
    assert!(Protocol::parse("openai").is_none());
}
