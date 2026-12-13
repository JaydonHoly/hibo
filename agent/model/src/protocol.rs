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
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<Self, ModelError> {
        let url = protocol.endpoint(&settings.base_url);
        let mut headers = vec![("accept".to_owned(), "text/event-stream".to_owned())];
        let (body, state) = match protocol {
            Protocol::OpenAiCompatible => {
                if let Some(key) = &settings.api_key {
                    headers.push(("authorization".to_owned(), format!("Bearer {key}")));
                }
                let body = openai::body(settings, system_prompt, messages, tools)?;
                (body, State::OpenAi(openai::Accumulator::new()))
            }
            Protocol::Anthropic => {
                if let Some(key) = &settings.api_key {
                    headers.push(("x-api-key".to_owned(), key.clone()));
                }
                headers.push(("anthropic-version".to_owned(), "2023-06-01".to_owned()));
                let body = anthropic::body(settings, system_prompt, messages, tools)?;
                (body, State::Anthropic(anthropic::Accumulator::new()))
            }
        };
        Ok(Self {
            url,
            headers,
            body,
            state,
        })
    }

    pub(crate) fn send(&self, http: &reqwest::Client) -> Result<reqwest::Request, ModelError> {
        let mut builder = http.post(&self.url);
        for (name, value) in &self.headers {
            builder = builder.header(name, value);
        }
        builder.json(&self.body).build().map_err(|error| {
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

pub(crate) fn outcome_text(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Ok(value) => value.to_string(),
        Outcome::Err(message) => message.clone(),
        Outcome::Timeout => "tool timed out".to_owned(),
        Outcome::Cancelled => "tool cancelled".to_owned(),
    }
}

/// 工具参数是模型流式拼出的 JSON 文本。空串按无参数处理。
pub(crate) fn parse_arguments(raw: &str, name: &str) -> Result<Value, ModelError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    serde_json::from_str(raw).map_err(|error| {
        protocol_error(format!(
            "tool call {name:?} has invalid JSON arguments: {error}"
        ))
    })
}
