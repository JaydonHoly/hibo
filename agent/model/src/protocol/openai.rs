//! OpenAI Chat Completions 协议。DeepSeek、Ollama、vLLM 等兼容端点共用。

use super::{incomplete, outcome_text, parse_arguments, protocol_error, Progress};
use crate::sse::SseEvent;
use crate::ModelSettings;
use agent_core::{Message, ModelError, ModelErrorKind, ModelResponse, ToolCall, ToolSpec};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub(crate) fn body(
    settings: &ModelSettings,
    system_prompt: &str,
    messages: &[Message],
    tools: &[ToolSpec],
) -> Result<Value, ModelError> {
    let mut entries = Vec::with_capacity(messages.len() + 1);
    if !system_prompt.is_empty() {
        entries.push(json!({ "role": "system", "content": system_prompt }));
    }
    for message in messages {
        entries.push(message_value(message)?);
    }

    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(settings.model.clone()));
    body.insert("stream".to_owned(), Value::Bool(true));
    body.insert("messages".to_owned(), Value::Array(entries));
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

fn message_value(message: &Message) -> Result<Value, ModelError> {
    Ok(match message {
        Message::User(text) => json!({ "role": "user", "content": text }),
        Message::Assistant { text, tool_calls } => {
            let mut value = json!({
                "role": "assistant",
                "content": if text.is_empty() { Value::Null } else { Value::String(text.clone()) },
            });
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
    calls: BTreeMap<usize, PartialCall>,
    finished: bool,
}

#[derive(Default)]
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
        }
    }

    pub(crate) fn push(&mut self, event: &SseEvent) -> Result<Progress, ModelError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(Progress::Continue);
        }
        if data == "[DONE]" {
            return self.build().map(Progress::Done);
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|error| protocol_error(format!("invalid stream event: {error}")))?;
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("provider returned an error");
            return Err(ModelError::new(
                ModelErrorKind::Protocol,
                message.to_owned(),
            ));
        }
        let Some(choice) = value.get("choices").and_then(|choices| choices.get(0)) else {
            return Ok(Progress::Continue);
        };
        if let Some(delta) = choice.get("delta") {
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                self.text.push_str(text);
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
        if choice
            .get("finish_reason")
            .is_some_and(|reason| !reason.is_null())
        {
            self.finished = true;
        }
        Ok(Progress::Continue)
    }

    pub(crate) fn finish(&mut self) -> Result<Progress, ModelError> {
        if !self.finished {
            return Err(incomplete());
        }
        self.build().map(Progress::Done)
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
            let args = parse_arguments(&arguments, &name)?;
            tool_calls.push(ToolCall { id, name, args });
        }
        Ok(ModelResponse {
            text: std::mem::take(&mut self.text),
            tool_calls,
        })
    }
}
