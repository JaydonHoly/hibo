//! 供应商错误文本的脱敏、截断与分类。所有对外错误文本都先经过这里。

use agent_core::{ModelError, ModelErrorKind};
use serde_json::Value;

const MAX_MESSAGE_CHARS: usize = 300;

/// 先脱敏再截断。供应商回显的 api_key 完整替换后再限制长度，避免跨边界残留前缀。
pub(crate) fn sanitize_message(text: &str, api_key: Option<&str>) -> String {
    let redacted = redact(text, api_key);
    truncate(&redacted, MAX_MESSAGE_CHARS)
}

fn redact(text: &str, api_key: Option<&str>) -> String {
    let key = api_key.map(str::trim).filter(|key| key.len() >= 8);
    match key {
        Some(key) if text.contains(key) => text.replace(key, "[redacted]"),
        _ => text.to_owned(),
    }
}

pub(crate) fn truncate(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    if limit == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(limit - 1).collect();
    out.push('…');
    out
}

pub(crate) fn non_sse_error(content_type: &str) -> ModelError {
    ModelError::new(
        ModelErrorKind::Protocol,
        format!(
            "provider returned content-type {content_type:?} instead of text/event-stream; check base_url"
        ),
    )
}

pub(crate) fn http_error(status: reqwest::StatusCode, body: &str) -> ModelError {
    let mut kind = match status.as_u16() {
        401 | 403 => ModelErrorKind::Auth,
        408 => ModelErrorKind::Timeout,
        429 => ModelErrorKind::RateLimited,
        500..=599 => ModelErrorKind::Server,
        _ => ModelErrorKind::Protocol,
    };
    let parsed = ParsedError::parse(body);
    if is_context_too_large(status.as_u16(), &parsed) {
        kind = ModelErrorKind::ContextTooLarge;
    }
    let message = match parsed.message.filter(|value| !value.is_empty()) {
        Some(detail) => format!("provider returned {status}: {detail}"),
        None => format!("provider returned {status}"),
    };
    ModelError::new(kind, message)
}

struct ParsedError {
    /// 结构化错误消息原文。截断与脱敏由调用方统一处理。
    message: Option<String>,
    /// JSON 中的 code/type 字段（含顶层平铺形式），仅用于分类。
    code_text: String,
    /// 原始错误体的小写形式，仅用于分类。分类可读原始体，但错误文本只回显 message。
    text_lower: String,
}

impl ParsedError {
    fn parse(body: &str) -> Self {
        match serde_json::from_str::<Value>(body) {
            Ok(value) => {
                let message_value = value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("error").and_then(Value::as_str))
                    .or_else(|| value.get("message").and_then(Value::as_str));
                let mut code_parts = Vec::new();
                for pointer in ["/error/code", "/error/type", "/code", "/type"] {
                    if let Some(code) = value.pointer(pointer).and_then(Value::as_str) {
                        code_parts.push(code.to_ascii_lowercase());
                    }
                }
                Self {
                    message: message_value.map(str::to_owned),
                    code_text: code_parts.join(" "),
                    text_lower: body.to_ascii_lowercase(),
                }
            }
            Err(_) => Self {
                message: None,
                code_text: String::new(),
                text_lower: body.to_ascii_lowercase(),
            },
        }
    }
}

fn is_context_too_large(status: u16, parsed: &ParsedError) -> bool {
    if status == 413 {
        return true;
    }
    if !matches!(status, 400 | 422) {
        return false;
    }
    if has_context_code(&parsed.code_text) {
        return true;
    }
    if status == 422 && parsed.text_lower.contains("request too large") {
        return true;
    }
    CONTEXT_PHRASES
        .iter()
        .any(|needle| parsed.text_lower.contains(needle))
}

/// 流内 error 事件的结构化分类。没有 HTTP 状态时只按 code/type 与上下文短语判断。
pub(crate) fn stream_error_is_context(type_text: &str, message: &str) -> bool {
    let code_text = type_text.to_ascii_lowercase();
    if has_context_code(&code_text) {
        return true;
    }
    let text_lower = message.to_ascii_lowercase();
    CONTEXT_PHRASES
        .iter()
        .any(|needle| text_lower.contains(needle))
}

fn has_context_code(code_text: &str) -> bool {
    code_text.contains("context_length")
        || code_text.contains("context_window")
        || code_text.contains("prompt_too_long")
}

const CONTEXT_PHRASES: &[&str] = &[
    "context length",
    "context_length",
    "context window",
    "context_window",
    "context limit",
    "maximum context",
    "too many tokens",
    "tokens in messages",
    "prompt is too long",
    "prompt length",
    "input is too long",
    "input length",
    "reduce the length",
    "maximum input",
    "上下文",
];
