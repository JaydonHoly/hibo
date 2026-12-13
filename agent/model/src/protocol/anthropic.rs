//! Anthropic Messages 协议。Claude 端点。

use super::{done, incomplete, outcome_text, parse_arguments, protocol_error, Progress};
use crate::sse::SseEvent;
use crate::ModelSettings;
use agent_core::{
    Message, ModelError, ModelErrorKind, ModelResponse, Outcome, ToolCall, ToolSpec, Usage,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Messages 协议要求 max_tokens。配置没有该项，取一个能覆盖普通回答的值。
const MAX_TOKENS: u64 = 8192;

pub(crate) fn body(
    settings: &ModelSettings,
    system_prompt: &str,
    messages: &[Message],
    tools: &[ToolSpec],
) -> Result<Value, ModelError> {
    let mut body = json!({
        "model": settings.model,
        "max_tokens": settings.max_tokens.unwrap_or(MAX_TOKENS),
        "messages": messages_value(messages)?,
        "stream": true,
    });
    if !system_prompt.is_empty() {
        body["system"] = Value::String(system_prompt.to_owned());
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.parameters,
                    })
                })
                .collect(),
        );
    }
    Ok(body)
}

fn messages_value(messages: &[Message]) -> Result<Vec<Value>, ModelError> {
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        match message {
            Message::User(text) => out.push(json!({
                "role": "user",
                "content": [{ "type": "text", "text": text }],
            })),
            Message::Assistant {
                text, tool_calls, ..
            } => {
                let mut content = Vec::with_capacity(tool_calls.len() + 1);
                if !text.is_empty() {
                    content.push(json!({ "type": "text", "text": text }));
                }
                for call in tool_calls {
                    content.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": call.args,
                    }));
                }
                if !content.is_empty() {
                    out.push(json!({ "role": "assistant", "content": content }));
                }
            }
            Message::Tool { call_id, outcome } => push_tool_result(
                &mut out,
                json!({
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "content": outcome_text(outcome),
                    "is_error": !matches!(outcome, Outcome::Ok(_)),
                }),
            ),
        }
    }
    Ok(out)
}

/// 同一批的工具结果要放进同一条 user 消息，协议不接受拆成多条。
fn push_tool_result(out: &mut Vec<Value>, block: Value) {
    if let Some(content) = out
        .last_mut()
        .and_then(|message| message.get_mut("content"))
        .and_then(Value::as_array_mut)
    {
        if content
            .last()
            .and_then(|block| block.get("type").and_then(Value::as_str))
            == Some("tool_result")
        {
            content.push(block);
            return;
        }
    }
    out.push(json!({ "role": "user", "content": [block] }));
}

pub(crate) struct Accumulator {
    text: String,
    calls: BTreeMap<usize, PartialCall>,
    finished: bool,
    stop_reason: Option<String>,
    usage: Option<Usage>,
}

struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl Accumulator {
    pub(crate) fn new() -> Self {
        Self {
            text: String::new(),
            calls: BTreeMap::new(),
            finished: false,
            stop_reason: None,
            usage: None,
        }
    }

    pub(crate) fn push(&mut self, event: &SseEvent) -> Result<Progress, ModelError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(Progress::Continue);
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|error| protocol_error(format!("invalid stream event: {error}")))?;
        match value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "message_start" => {
                if let Some(usage) = value.pointer("/message/usage") {
                    self.merge_usage(usage);
                }
            }
            "content_block_start" => {
                let index = index_of(&value)?;
                let block = value
                    .get("content_block")
                    .ok_or_else(|| protocol_error("content block start has no block"))?;
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    self.calls.insert(
                        index,
                        PartialCall {
                            id: string_or_empty(block.get("id")).to_owned(),
                            name: string_or_empty(block.get("name")).to_owned(),
                            arguments: String::new(),
                        },
                    );
                }
            }
            "content_block_delta" => {
                let index = index_of(&value)?;
                let Some(delta) = value.get("delta") else {
                    return Err(protocol_error("content block delta has no delta"));
                };
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            self.text.push_str(text);
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(chunk) = delta.get("partial_json").and_then(Value::as_str) {
                            let call = self.calls.get_mut(&index).ok_or_else(|| {
                                protocol_error("tool argument delta without a tool call")
                            })?;
                            call.arguments.push_str(chunk);
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(usage) = value.get("usage") {
                    self.merge_usage(usage);
                }
                if let Some(reason) = value
                    .get("delta")
                    .and_then(|delta| delta.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.finished = true;
                    self.stop_reason = Some(reason.to_owned());
                }
            }
            "message_stop" => return done(self.build()?),
            "error" => {
                let error = value.get("error");
                let kind = error_kind(string_or_empty(error.and_then(|error| error.get("type"))));
                let message = error
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("provider returned an error");
                return Err(ModelError::new(kind, message.to_owned()));
            }
            _ => {}
        }
        Ok(Progress::Continue)
    }

    pub(crate) fn finish(&mut self) -> Result<Progress, ModelError> {
        if !self.finished {
            return Err(incomplete());
        }
        done(self.build()?)
    }

    fn build(&mut self) -> Result<ModelResponse, ModelError> {
        let mut tool_calls = Vec::with_capacity(self.calls.len());
        for (_, call) in std::mem::take(&mut self.calls) {
            let PartialCall {
                id,
                name,
                arguments,
            } = call;
            if name.is_empty() {
                return Err(protocol_error("provider sent a tool call without a name"));
            }
            if id.is_empty() {
                return Err(protocol_error("provider sent a tool call without an id"));
            }
            let (args, invalid) = match parse_arguments(&arguments, &name) {
                Ok(args) => (args, None),
                Err(reason) => (Value::Object(Default::default()), Some(reason)),
            };
            tool_calls.push(ToolCall {
                id,
                name,
                args,
                invalid,
            });
        }
        Ok(ModelResponse {
            text: std::mem::take(&mut self.text),
            reasoning: None,
            tool_calls,
            stop_reason: self.stop_reason.take(),
            usage: self.usage.take(),
        })
    }

    fn merge_usage(&mut self, value: &Value) {
        let input = value.get("input_tokens").and_then(Value::as_u64);
        let output = value.get("output_tokens").and_then(Value::as_u64);
        if input.is_none() && output.is_none() {
            return;
        }
        let usage = self.usage.get_or_insert_with(Usage::default);
        if let Some(input) = input {
            usage.input_tokens = input;
        }
        if let Some(output) = output {
            usage.output_tokens = output;
        }
    }
}

fn index_of(value: &Value) -> Result<usize, ModelError> {
    value
        .get("index")
        .and_then(Value::as_u64)
        .map(|index| index as usize)
        .ok_or_else(|| protocol_error("stream event has no content index"))
}

fn string_or_empty(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or_default()
}

fn error_kind(kind: &str) -> ModelErrorKind {
    match kind {
        "authentication_error" | "permission_error" => ModelErrorKind::Auth,
        "rate_limit_error" => ModelErrorKind::RateLimited,
        "overloaded_error" | "api_error" => ModelErrorKind::Server,
        "timeout_error" => ModelErrorKind::Timeout,
        _ => ModelErrorKind::Protocol,
    }
}
