//! 供应商协议：请求映射、鉴权头与流事件累积。

mod anthropic;
mod openai;

use crate::{ModelSettings, Protocol};
use agent_core::{Message, ModelError, ModelErrorKind, ModelResponse, Outcome, ToolSpec};
use serde_json::Value;

pub(crate) enum Progress {
    Continue,
    Done(ModelResponse),
}

pub(crate) struct Wire {
    url: String,
    headers: Vec<(String, String)>,
    body: Value,
    max_body_bytes: u64,
    state: State,
}

enum State {
    OpenAi(openai::Accumulator),
    Anthropic(anthropic::Accumulator),
}

impl Wire {
    pub(crate) fn new(
        protocol: Protocol,
        settings: &ModelSettings,
        thinking: Option<&str>,
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolSpec],
        max_body_bytes: u64,
    ) -> Result<Self, ModelError> {
        let url = protocol.endpoint(&settings.base_url);
        let mut headers = vec![("accept".to_owned(), "text/event-stream".to_owned())];
        let (body, state) = match protocol {
            Protocol::OpenAiCompatible => {
                if let Some(key) = &settings.api_key {
                    headers.push(("authorization".to_owned(), format!("Bearer {key}")));
                }
                let body = openai::body(settings, thinking, system_prompt, messages, tools)?;
                (
                    body,
                    State::OpenAi(openai::Accumulator::new(
                        settings.reasoning,
                        settings.compat.supports_finish_reason,
                    )),
                )
            }
            Protocol::Anthropic => {
                if let Some(key) = &settings.api_key {
                    headers.push(("x-api-key".to_owned(), key.clone()));
                }
                headers.push(("anthropic-version".to_owned(), "2023-06-01".to_owned()));
                let body = anthropic::body(settings, thinking, system_prompt, messages, tools)?;
                (body, State::Anthropic(anthropic::Accumulator::new()))
            }
        };
        Ok(Self {
            url,
            headers,
            body,
            max_body_bytes,
            state,
        })
    }

    pub(crate) fn send(&self, http: &reqwest::Client) -> Result<reqwest::Request, ModelError> {
        let body = serde_json::to_vec(&self.body).map_err(|error| {
            ModelError::new(
                ModelErrorKind::Protocol,
                format!("cannot serialize the provider request: {error}"),
            )
        })?;
        let size = body.len() as u64;
        if size > self.max_body_bytes {
            return Err(ModelError::new(
                ModelErrorKind::ContextTooLarge,
                format!(
                    "request body is {size} bytes, limit is {} bytes",
                    self.max_body_bytes
                ),
            ));
        }

        let mut builder = http
            .post(&self.url)
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        for (name, value) in &self.headers {
            builder = builder.header(name, value);
        }
        builder.body(body).build().map_err(|error| {
            ModelError::new(
                ModelErrorKind::Protocol,
                format!("cannot build the provider request; check base_url and api_key: {error}"),
            )
        })
    }

    pub(crate) fn push(&mut self, event: &crate::sse::SseEvent) -> Result<Progress, ModelError> {
        match &mut self.state {
            State::OpenAi(accumulator) => accumulator.push(event),
            State::Anthropic(accumulator) => accumulator.push(event),
        }
    }

    pub(crate) fn finish(&mut self) -> Result<Progress, ModelError> {
        match &mut self.state {
            State::OpenAi(accumulator) => accumulator.finish(),
            State::Anthropic(accumulator) => accumulator.finish(),
        }
    }
}

pub(crate) fn protocol_error(message: impl Into<String>) -> ModelError {
    ModelError::new(ModelErrorKind::Protocol, message)
}

pub(crate) fn incomplete() -> ModelError {
    ModelError::new(
        ModelErrorKind::Incomplete,
        "stream ended before the provider finished the response",
    )
}

/// 终止事件之后的统一校验。空回答既不是正常结果，也不是可交付的最终回答。
pub(crate) fn done(response: ModelResponse) -> Result<Progress, ModelError> {
    if response.text.trim().is_empty() && response.tool_calls.is_empty() {
        if matches!(
            response.stop_reason.as_deref(),
            Some("content_filter" | "refusal")
        ) {
            return Err(protocol_error("provider filtered the response"));
        }
        return Err(ModelError::new(
            ModelErrorKind::Incomplete,
            "provider returned an empty response",
        ));
    }
    Ok(Progress::Done(response))
}

pub(crate) fn outcome_text(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Ok(value) => value.to_string(),
        Outcome::Err(message) => message.clone(),
        Outcome::Timeout => "tool timed out".to_owned(),
        Outcome::Cancelled => "tool cancelled".to_owned(),
    }
}

/// 工具参数是模型流式拼出的 JSON 文本。空串按无参数处理。
/// 解析失败不终止调用；原因随调用返回，Turn 会把它作为错误观察回灌给模型。
pub(crate) fn parse_arguments(raw: &str, name: &str) -> Result<Value, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    serde_json::from_str(raw).map_err(|error| {
        format!(
            "tool call {name:?} has invalid JSON arguments: {error}; retry the call with valid JSON"
        )
    })
}
