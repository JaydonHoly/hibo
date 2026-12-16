//! 模型客户端：按协议适配端点，把流式响应累积为一次完整回答。
//!
//! 实现 [`Model`] 端口。调用失败按可重试性分类，最多尝试 [`retry::MAX_ATTEMPTS`] 次。
//! `timeout_s` 限制单次等待；`call_total_timeout_s` 限制一次调用的总墙钟时间。
//! 本 crate 只发结构化诊断事件，不落盘：日志订阅者由 `agent-log` 初始化。

mod error;
mod protocol;
mod retry;
mod settings;
mod sse;

pub use settings::{
    is_thinking_level, AnthropicThinking, ClientSettings, MaxTokensField, ModelCompat, Protocol,
    SettingIssueKind, SettingsIssue, ThinkingFormat, DEFAULT_ANTHROPIC_MAX_TOKENS,
    MIN_THINKING_BUDGET,
};

use agent_core::{
    Model, ModelCallPurpose, ModelDeltaSink, ModelError, ModelErrorKind, ModelRequest,
    ModelResponse,
};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use error::{http_error, non_sse_error, sanitize_message};
use futures_util::StreamExt;
use protocol::{PreparedRequest, Progress};
use settings::ThinkingPlan;
use sse::SseParser;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

pub struct Client {
    protocol: Protocol,
    settings: ClientSettings,
    default_thinking: ThinkingPlan,
    http: reqwest::Client,
    timeout: Duration,
    total_timeout: Duration,
}

impl Client {
    pub fn new(settings: ClientSettings) -> Result<Self, ModelError> {
        settings.validate().map_err(|issue| {
            ModelError::new(
                ModelErrorKind::Protocol,
                format!("{}: {}", issue.field, issue.message),
            )
        })?;
        let protocol = Protocol::parse(&settings.provider).ok_or_else(|| {
            ModelError::new(
                ModelErrorKind::Protocol,
                format!(
                    "provider {:?} is not supported; use one of: {}",
                    settings.provider,
                    Protocol::IDS.join(", ")
                ),
            )
        })?;
        let http = reqwest::Client::builder().build().map_err(|error| {
            ModelError::new(
                ModelErrorKind::Network,
                format!("cannot build the HTTP client: {error}"),
            )
        })?;
        let timeout = settings.timeout();
        let total_timeout = settings.total_timeout();
        let default_thinking = settings.default_thinking(protocol)?;
        Ok(Self {
            protocol,
            default_thinking,
            timeout,
            total_timeout,
            settings,
            http,
        })
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("protocol", &self.protocol)
            .field("settings", &self.settings)
            .finish()
    }
}

struct Failure {
    error: ModelError,
    retry_after: Option<Duration>,
    status: Option<u16>,
}

impl Failure {
    fn plain(error: ModelError) -> Self {
        Self {
            error,
            retry_after: None,
            status: None,
        }
    }
}

#[derive(Clone, Copy)]
struct CallMeta<'a> {
    turn_id: &'a str,
    step: u32,
    purpose: ModelCallPurpose,
}

struct PendingRetry {
    failed_attempt: u32,
    code: &'static str,
    status: Option<u16>,
    delay_ms: u64,
}

#[async_trait]
impl Model for Client {
    async fn complete(&self, request: ModelRequest<'_>) -> Result<ModelResponse, ModelError> {
        self.complete_inner(request, None).await
    }

    async fn complete_stream(
        &self,
        request: ModelRequest<'_>,
        sink: &dyn ModelDeltaSink,
    ) -> Result<ModelResponse, ModelError> {
        let sink = (request.purpose == ModelCallPurpose::Step).then_some(sink);
        self.complete_inner(request, sink).await
    }
}

impl Client {
    async fn complete_inner(
        &self,
        request: ModelRequest<'_>,
        sink: Option<&dyn ModelDeltaSink>,
    ) -> Result<ModelResponse, ModelError> {
        let meta = CallMeta {
            turn_id: request.turn_id,
            step: request.step,
            purpose: request.purpose,
        };
        let started = Instant::now();
        if request.cancel.is_cancelled() {
            return Err(self.fail(meta, 0, cancelled(), None, started));
        }
        let override_thinking = request
            .thinking
            .map(str::trim)
            .filter(|level| !level.is_empty());
        let override_plan = match override_thinking {
            Some(level) => match self.settings.override_thinking(self.protocol, level) {
                Ok(plan) => Some(plan),
                Err(error) => return Err(self.fail(meta, 0, error, None, started)),
            },
            None => None,
        };
        let thinking = override_plan.as_ref().unwrap_or(&self.default_thinking);
        let prepared = match PreparedRequest::build(
            self.protocol,
            &self.settings,
            thinking,
            request.system,
            request.messages,
            request.tools,
            self.settings.max_request_body_bytes,
        ) {
            Ok(prepared) => prepared,
            Err(error) => return Err(self.fail(meta, 0, error, None, started)),
        };

        let deadline = started + self.total_timeout;
        let seed = call_seed(request.turn_id);
        let mut attempt = 0;
        let mut last_error: Option<ModelError> = None;
        let mut pending_retry: Option<PendingRetry> = None;
        loop {
            if request.cancel.is_cancelled() {
                return Err(self.fail(meta, attempt, cancelled(), None, started));
            }
            if Instant::now() >= deadline {
                let error = self.total_timed_out(last_error.as_ref());
                return Err(self.fail(meta, attempt, error, None, started));
            }
            if let Some(retry) = pending_retry.take() {
                tracing::warn!(
                    event = "model.retry",
                    turn_id = %meta.turn_id,
                    step = meta.step,
                    purpose = meta.purpose.as_str(),
                    protocol = self.protocol.as_str(),
                    model = %self.settings.model,
                    attempt = retry.failed_attempt,
                    code = retry.code,
                    status = ?retry.status,
                    delay_ms = retry.delay_ms
                );
            }
            attempt += 1;
            if let Some(sink) = sink {
                sink.attempt_started(request.turn_id, request.step, attempt);
            }
            tracing::debug!(
                event = "model.request",
                turn_id = %meta.turn_id,
                step = meta.step,
                purpose = meta.purpose.as_str(),
                protocol = self.protocol.as_str(),
                model = %self.settings.model,
                attempt
            );
            match self
                .attempt(
                    &prepared,
                    request.cancel,
                    deadline,
                    sink,
                    request.turn_id,
                    request.step,
                    attempt,
                )
                .await
            {
                Ok(response) => {
                    tracing::debug!(
                        event = "model.done",
                        turn_id = %meta.turn_id,
                        step = meta.step,
                        purpose = meta.purpose.as_str(),
                        protocol = self.protocol.as_str(),
                        model = %self.settings.model,
                        attempts = attempt,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        text_len = response.text.chars().count(),
                        tool_calls = response.tool_calls.len(),
                        finish = ?response.finish
                    );
                    return Ok(response);
                }
                Err(failure) => {
                    let Failure {
                        error,
                        retry_after,
                        status,
                    } = failure;
                    let error = self.sanitize_error(error);
                    if !error.kind.retryable() || attempt >= retry::MAX_ATTEMPTS {
                        return Err(self.fail(meta, attempt, error, status, started));
                    }
                    let delay = retry::delay(attempt, retry_after, seed);
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() || remaining <= delay {
                        let error = self.total_timed_out(Some(&error));
                        return Err(self.fail(meta, attempt, error, status, started));
                    }
                    let code = error.kind.code();
                    tokio::select! {
                        _ = request.cancel.cancelled() => {
                            let error = cancelled();
                            return Err(self.fail(meta, attempt, error, None, started));
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }
                    if Instant::now() >= deadline {
                        let error = self.total_timed_out(Some(&error));
                        return Err(self.fail(meta, attempt, error, status, started));
                    }
                    last_error = Some(error);
                    pending_retry = Some(PendingRetry {
                        failed_attempt: attempt,
                        code,
                        status,
                        delay_ms: delay.as_millis() as u64,
                    });
                }
            }
        }
    }

    async fn attempt(
        &self,
        prepared: &PreparedRequest,
        cancel: &CancellationToken,
        deadline: Instant,
        sink: Option<&dyn ModelDeltaSink>,
        turn_id: &str,
        step: u32,
        attempt: u32,
    ) -> Result<ModelResponse, Failure> {
        let request = prepared.request(&self.http).map_err(Failure::plain)?;

        let remaining = self.remaining(deadline)?;
        let wait = self.timeout.min(remaining);
        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(Failure::plain(cancelled())),
            result = tokio::time::timeout(wait, self.http.execute(request)) => match result {
                Err(_) if wait == remaining => {
                    return Err(Failure::plain(self.total_timed_out(None)));
                }
                Err(_) => return Err(Failure::plain(self.timed_out())),
                Ok(Err(error)) => return Err(Failure::plain(transport_error(error))),
                Ok(Ok(response)) => response,
            },
        };

        if !response.status().is_success() {
            let status = response.status();
            let retry_after = retry_after(response.headers());
            let remaining = self.remaining(deadline)?;
            let wait = self.timeout.min(remaining);
            let body = tokio::select! {
                _ = cancel.cancelled() => return Err(Failure::plain(cancelled())),
                result = tokio::time::timeout(wait, read_error_body(response)) => match result {
                    Ok(Ok(body)) => body,
                    Err(_) if wait == remaining => {
                        return Err(Failure::plain(self.total_timed_out(None)));
                    }
                    _ => String::new(),
                },
            };
            return Err(Failure {
                error: http_error(status, &body),
                retry_after,
                status: Some(status.as_u16()),
            });
        }

        if let Some(content_type) = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
        {
            if !content_type
                .to_ascii_lowercase()
                .contains("text/event-stream")
            {
                return Err(Failure::plain(non_sse_error(content_type)));
            }
        }

        let mut stream = response.bytes_stream();
        let mut parser = SseParser::new();
        let mut wire = prepared.wire();
        let mut emitted_text = 0usize;
        let mut emitted_reasoning = 0usize;
        loop {
            let remaining = self.remaining(deadline)?;
            let wait = self.timeout.min(remaining);
            let next = stream.next();
            tokio::pin!(next);
            let chunk = tokio::select! {
                _ = cancel.cancelled() => return Err(Failure::plain(cancelled())),
                result = tokio::time::timeout(wait, &mut next) => match result {
                    Err(_) if wait == remaining => {
                        return Err(Failure::plain(self.total_timed_out(None)));
                    }
                    Err(_) => return Err(Failure::plain(self.timed_out())),
                    Ok(None) => break,
                    Ok(Some(Err(error))) => return Err(Failure::plain(transport_error(error))),
                    Ok(Some(Ok(chunk))) => chunk,
                },
            };
            for event in parser.push(&chunk).map_err(Failure::plain)? {
                let progress = wire.push(&event).map_err(Failure::plain)?;
                if let Some(sink) = sink {
                    let delta = wire.take_delta(&mut emitted_text, &mut emitted_reasoning);
                    if delta.text.is_some() || delta.reasoning.is_some() {
                        sink.delta(turn_id, step, attempt, delta);
                    }
                }
                if let Progress::Done(response) = progress {
                    return Ok(response);
                }
            }
        }

        match wire.finish().map_err(Failure::plain)? {
            Progress::Done(response) => Ok(response),
            Progress::Continue => Err(Failure::plain(protocol::incomplete())),
        }
    }

    fn remaining(&self, deadline: Instant) -> Result<Duration, Failure> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            Err(Failure::plain(self.total_timed_out(None)))
        } else {
            Ok(remaining)
        }
    }

    fn sanitize_error(&self, mut error: ModelError) -> ModelError {
        error.message = sanitize_message(&error.message, self.settings.api_key.as_deref());
        error
    }

    fn fail(
        &self,
        meta: CallMeta<'_>,
        attempts: u32,
        error: ModelError,
        status: Option<u16>,
        started: Instant,
    ) -> ModelError {
        let error = self.sanitize_error(error);
        self.log_error(meta, attempts, &error, status, started.elapsed());
        error
    }

    fn log_error(
        &self,
        meta: CallMeta<'_>,
        attempts: u32,
        error: &ModelError,
        status: Option<u16>,
        elapsed: Duration,
    ) {
        if error.kind == ModelErrorKind::Cancelled {
            tracing::debug!(
                event = "model.error",
                turn_id = %meta.turn_id,
                step = meta.step,
                purpose = meta.purpose.as_str(),
                protocol = self.protocol.as_str(),
                model = %self.settings.model,
                attempts,
                code = error.kind.code(),
                status = ?status,
                retryable = error.kind.retryable(),
                elapsed_ms = elapsed.as_millis() as u64
            );
        } else {
            tracing::error!(
                event = "model.error",
                turn_id = %meta.turn_id,
                step = meta.step,
                purpose = meta.purpose.as_str(),
                protocol = self.protocol.as_str(),
                model = %self.settings.model,
                attempts,
                code = error.kind.code(),
                status = ?status,
                retryable = error.kind.retryable(),
                elapsed_ms = elapsed.as_millis() as u64
            );
        }
    }

    fn timed_out(&self) -> ModelError {
        ModelError::new(
            ModelErrorKind::Timeout,
            format!(
                "provider did not respond within {}s",
                self.timeout.as_secs()
            ),
        )
    }

    fn total_timed_out(&self, last: Option<&ModelError>) -> ModelError {
        let mut message = format!(
            "model call exceeded the total timeout of {}s",
            self.total_timeout.as_secs()
        );
        if let Some(error) = last {
            message.push_str(&format!("; last error: {}", error.message));
        }
        ModelError::new(ModelErrorKind::Timeout, message)
    }
}

fn cancelled() -> ModelError {
    ModelError::new(ModelErrorKind::Cancelled, "model call cancelled")
}

fn call_seed(turn_id: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    turn_id.hash(&mut hasher);
    hasher.finish()
}

fn transport_error(error: reqwest::Error) -> ModelError {
    let kind = if error.is_timeout() {
        ModelErrorKind::Timeout
    } else {
        ModelErrorKind::Network
    };
    ModelError::new(kind, format!("provider transport failed: {error}"))
}

/// 非 2xx 响应只需要状态码与一小段错误说明。限制读取量，避免异常供应商
/// 用超大错误体消耗内存。
async fn read_error_body(mut response: reqwest::Response) -> Result<String, reqwest::Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.is_empty() {
            continue;
        }
        if body.len() >= MAX_ERROR_BODY_BYTES {
            break;
        }
        let take = chunk.len().min(MAX_ERROR_BODY_BYTES - body.len());
        body.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    retry_after_value(value, Utc::now())
}

/// 支持 delta-seconds 与 IMF-fixdate 两种常见形式。其他格式退回指数退避。
fn retry_after_value(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let when = NaiveDateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S GMT").ok()?;
    let when = Utc.from_utc_datetime(&when);
    Some(
        when.signed_duration_since(now)
            .to_std()
            .unwrap_or(Duration::ZERO),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;

    #[test]
    fn retry_after_parses_seconds_and_dates() {
        let now = Utc::now();
        assert_eq!(
            retry_after_value("120", now),
            Some(Duration::from_secs(120))
        );

        let future = now + ChronoDuration::seconds(30);
        let value = future.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        let parsed = retry_after_value(&value, now).expect("future date");
        assert!(parsed >= Duration::from_secs(29), "{parsed:?}");
        assert!(parsed <= Duration::from_secs(30), "{parsed:?}");

        let past = now - ChronoDuration::seconds(30);
        let value = past.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        assert_eq!(retry_after_value(&value, now), Some(Duration::ZERO));
        assert_eq!(retry_after_value("not a date", now), None);
    }
}
