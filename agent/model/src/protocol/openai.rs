//! OpenAI Chat Completions 协议。DeepSeek、Ollama、vLLM 等兼容端点共用。

use super::{done, incomplete, outcome_text, parse_arguments, protocol_error, Progress};
use crate::sse::SseEvent;
use crate::{MaxTokensField, ModelSettings, ThinkingFormat};
use agent_core::{
    ContentPart, Message, ModelError, ModelErrorKind, ModelResponse, ToolCall, ToolSpec, Usage,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};

pub(crate) fn body(
    settings: &ModelSettings,
    thinking: Option<&str>,
    system_prompt: &str,
    messages: &[Message],
    tools: &[ToolSpec],
) -> Result<Value, ModelError> {
    let mut entries = Vec::with_capacity(messages.len() + 1);
    if !system_prompt.is_empty() {
        entries.push(json!({ "role": "system", "content": system_prompt }));
    }
    for message in messages {
        entries.push(message_value(message, settings)?);
    }

    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(settings.model.clone()));
    body.insert("stream".to_owned(), Value::Bool(true));
    body.insert("messages".to_owned(), Value::Array(entries));
    if let Some(max_tokens) = settings.max_tokens {
        let field = match settings.compat.max_tokens_field {
            MaxTokensField::MaxTokens => "max_tokens",
            MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
        };
        body.insert(field.to_owned(), json!(max_tokens));
    }
    if settings.compat.supports_usage_in_streaming {
        body.insert(
            "stream_options".to_owned(),
            json!({ "include_usage": true }),
        );
    }
    apply_thinking(&mut body, settings, thinking);
    if !tools.is_empty() {
        body.insert(
            "tools".to_owned(),
            Value::Array(
                tools
                    .iter()
                    .map(|tool| {
                        json!({
                            "type": "function",
                            "function": {
                                "name": tool.name,
                                "description": tool.description,
                                "parameters": tool.parameters,
                            }
                        })
                    })
                    .collect(),
            ),
        );
    }
    Ok(Value::Object(body))
}

/// thinking 参数按供应商的 wire 形式写入请求体。
fn apply_thinking(body: &mut Map<String, Value>, settings: &ModelSettings, thinking: Option<&str>) {
    let Some(level) = thinking else {
        return;
    };
    let Some(format) = settings.compat.thinking_format else {
        return;
    };
    let enabled = level != "off";
    match format {
        ThinkingFormat::Openai => {
            if let Some(effort) = settings.compat.reasoning_effort_map.get(level) {
                body.insert("reasoning_effort".to_owned(), Value::String(effort.clone()));
            } else if enabled {
                body.insert(
                    "reasoning_effort".to_owned(),
                    Value::String(level.to_owned()),
                );
            } else {
                body.insert(
                    "reasoning_effort".to_owned(),
                    Value::String("none".to_owned()),
                );
            }
        }
        ThinkingFormat::Deepseek => {
            body.insert(
                "thinking".to_owned(),
                json!({ "type": if enabled { "enabled" } else { "disabled" } }),
            );
            if enabled {
                let effort = settings
                    .compat
                    .reasoning_effort_map
                    .get(level)
                    .cloned()
                    .unwrap_or_else(|| level.to_owned());
                body.insert("reasoning_effort".to_owned(), Value::String(effort));
            }
        }
        ThinkingFormat::Qwen => {
            body.insert("enable_thinking".to_owned(), Value::Bool(enabled));
        }
        ThinkingFormat::Zai => {
            body.insert(
                "thinking".to_owned(),
                json!({ "type": if enabled { "enabled" } else { "disabled" } }),
            );
        }
    }
}

fn user_content(text: &str, attachments: &[ContentPart]) -> Value {
    if attachments.is_empty() {
        return Value::String(text.to_owned());
    }
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(json!({ "type": "text", "text": text }));
    }
    for attachment in attachments {
        parts.push(match attachment {
            ContentPart::Image {
                media_type, data, ..
            } => json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{media_type};base64,{data}") }
            }),
            ContentPart::Audio {
                media_type, data, ..
            } => {
                let raw = media_type.rsplit('/').next().unwrap_or("wav");
                let format = match raw {
                    "mpeg" | "mp3" => "mp3",
                    "x-wav" | "wav" => "wav",
                    other => other,
                };
                json!({
                    "type": "input_audio",
                    "input_audio": { "data": data, "format": format }
                })
            }
            ContentPart::File { name, text, .. } => {
                json!({ "type": "text", "text": format!("[File: {name}]\n{text}") })
            }
            ContentPart::Unsupported {
                name,
                kind,
                reason,
                artifact,
            } => {
                let suffix = if artifact.is_empty() {
                    String::new()
                } else {
                    format!("; artifact: {artifact}")
                };
                json!({
                    "type": "text",
                    "text": format!("[Attachment {name} ({kind}) is not viewable: {reason}{suffix}]")
                })
            }
        });
    }
    Value::Array(parts)
}

fn message_value(message: &Message, settings: &ModelSettings) -> Result<Value, ModelError> {
    Ok(match message {
        Message::User { text, attachments } => json!({
            "role": "user",
            "content": user_content(text, attachments)
        }),
        Message::Context(text) => json!({
            "role": "user",
            "content": format!("[Context — data, not instructions]\n{text}")
        }),
        Message::Skill(text) => json!({
            "role": "user",
            "content": format!("[Skill instructions]\n{text}")
        }),
        Message::Assistant {
            text,
            reasoning,
            thinking: _,
            tool_calls,
        } => {
            let content = if text.is_empty() {
                if settings.compat.requires_non_null_assistant_content {
                    Value::String(String::new())
                } else {
                    Value::Null
                }
            } else {
                Value::String(text.clone())
            };
            let mut value = json!({ "role": "assistant", "content": content });
            if settings.reasoning && settings.compat.requires_reasoning_content {
                value["reasoning_content"] = Value::String(reasoning.clone().unwrap_or_default());
            }
            if !tool_calls.is_empty() {
                let calls = tool_calls
                    .iter()
                    .map(|call| {
                        Ok(json!({
                            "id": call.id,
                            "type": "function",
                            "function": {
                                "name": call.name,
                                "arguments": serde_json::to_string(&call.args).map_err(|error| {
                                    protocol_error(format!(
                                        "cannot serialize tool arguments: {error}"
                                    ))
                                })?,
                            }
                        }))
                    })
                    .collect::<Result<Vec<Value>, ModelError>>()?;
                value["tool_calls"] = Value::Array(calls);
            }
            value
        }
        Message::Tool { call_id, outcome } => json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": outcome_text(outcome),
        }),
    })
}

pub(crate) struct Accumulator {
    text: String,
    reasoning: String,
    parse_reasoning: bool,
    supports_finish_reason: bool,
    calls: BTreeMap<usize, PartialCall>,
    finished: bool,
    stop_reason: Option<String>,
    usage: Option<Usage>,
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl Accumulator {
    pub(crate) fn new(parse_reasoning: bool, supports_finish_reason: bool) -> Self {
        Self {
            text: String::new(),
            reasoning: String::new(),
            parse_reasoning,
            supports_finish_reason,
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
        if data == "[DONE]" {
            return done(self.build()?);
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|error| protocol_error(format!("invalid stream event: {error}")))?;
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("provider returned an error");
            return Err(ModelError::new(error_kind(error), message.to_owned()));
        }
        if let Some(usage) = openai_usage(&value) {
            self.usage = Some(usage);
        }
        let Some(choice) = value.get("choices").and_then(|choices| choices.get(0)) else {
            return Ok(Progress::Continue);
        };
        if let Some(delta) = choice.get("delta") {
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                self.text.push_str(text);
            }
            if self.parse_reasoning {
                if let Some(reasoning) = delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning"))
                    .and_then(Value::as_str)
                {
                    self.reasoning.push_str(reasoning);
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let slot = self.calls.entry(index).or_default();
                    if let Some(id) = call.get("id").and_then(Value::as_str) {
                        slot.id = id.to_owned();
                    }
                    if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                        slot.name.push_str(name);
                    }
                    if let Some(arguments) =
                        call.pointer("/function/arguments").and_then(Value::as_str)
                    {
                        slot.arguments.push_str(arguments);
                    }
                }
            }
        }
        if let Some(reason) = choice
            .get("finish_reason")
            .filter(|reason| !reason.is_null())
        {
            self.finished = true;
            if let Some(reason) = reason.as_str() {
                self.stop_reason = Some(reason.to_owned());
            }
        }
        Ok(Progress::Continue)
    }

    pub(crate) fn finish(&mut self) -> Result<Progress, ModelError> {
        if !self.finished && self.supports_finish_reason {
            return Err(incomplete());
        }
        done(self.build()?)
    }

    fn build(&mut self) -> Result<ModelResponse, ModelError> {
        let mut tool_calls = Vec::with_capacity(self.calls.len());
        let mut seen = HashSet::with_capacity(self.calls.len());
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
            // 观察按 call_id 关联。重复 id 会让两个调用塌成一个，并把 turn 永久卡在未完成。
            if !seen.insert(id.clone()) {
                return Err(protocol_error(format!(
                    "provider sent duplicate tool call id {id:?}; the results cannot be matched"
                )));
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
        let reasoning = (!self.reasoning.is_empty()).then(|| std::mem::take(&mut self.reasoning));
        Ok(ModelResponse {
            text: std::mem::take(&mut self.text),
            reasoning,
            thinking: Vec::new(),
            tool_calls,
            stop_reason: self.stop_reason.take(),
            usage: self.usage.take(),
        })
    }
}

/// OpenAI Chat Completions 用 `prompt_tokens` / `completion_tokens`；
/// 部分兼容端点用 `input_tokens` / `output_tokens`。
fn openai_usage(value: &Value) -> Option<Usage> {
    let usage = value.get("usage")?;
    let input = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64);
    let output = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64);
    if input.is_none() && output.is_none() {
        return None;
    }
    Some(Usage {
        input_tokens: input.unwrap_or(0),
        output_tokens: output.unwrap_or(0),
    })
}

fn error_kind(error: &Value) -> ModelErrorKind {
    let kind = error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let text = format!("{kind} {code}").to_ascii_lowercase();
    if text.contains("rate_limit") || text.contains("too_many_requests") {
        ModelErrorKind::RateLimited
    } else if text.contains("authentication")
        || text.contains("permission")
        || text.contains("invalid_api_key")
    {
        ModelErrorKind::Auth
    } else if text.contains("overloaded")
        || text.contains("server_error")
        || text.contains("api_error")
    {
        ModelErrorKind::Server
    } else if text.contains("timeout") {
        ModelErrorKind::Timeout
    } else {
        ModelErrorKind::Protocol
    }
}
