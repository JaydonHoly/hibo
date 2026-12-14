//! Anthropic Messages 协议。Claude 端点。

use super::{done, incomplete, outcome_text, parse_arguments, protocol_error, Progress};
use crate::sse::SseEvent;
use crate::{AnthropicThinking, ModelSettings, DEFAULT_ANTHROPIC_MAX_TOKENS, MIN_THINKING_BUDGET};
use agent_core::{
    ContentPart, Message, ModelError, ModelErrorKind, ModelResponse, Outcome, ThinkingBlock,
    ToolCall, ToolSpec, Usage,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

pub(crate) fn body(
    settings: &ModelSettings,
    thinking: Option<&str>,
    system_prompt: &str,
    messages: &[Message],
    tools: &[ToolSpec],
) -> Result<Value, ModelError> {
    let max_tokens = settings.max_tokens.unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS);
    let mut body = json!({
        "model": settings.model,
        "max_tokens": max_tokens,
        "messages": messages_value(messages, thinking)?,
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
    if let Some(level) = thinking {
        apply_thinking(&mut body, settings, level, max_tokens)?;
    }
    Ok(body)
}

fn apply_thinking(
    body: &mut Value,
    settings: &ModelSettings,
    level: &str,
    max_tokens: u64,
) -> Result<(), ModelError> {
    if level == "off" {
        return Ok(());
    }
    match settings.compat.anthropic_thinking {
        AnthropicThinking::Budget => {
            let budget = settings
                .compat
                .thinking_budget_map
                .get(level)
                .copied()
                .ok_or_else(|| {
                    protocol_error(format!("no thinking budget configured for level {level:?}"))
                })?;
            if budget < MIN_THINKING_BUDGET {
                return Err(protocol_error(format!(
                    "thinking budget {budget} is below {MIN_THINKING_BUDGET}"
                )));
            }
            if budget >= max_tokens {
                return Err(protocol_error(format!(
                    "thinking budget {budget} must be less than max_tokens {max_tokens}"
                )));
            }
            body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
        }
        AnthropicThinking::Adaptive => {
            let effort = settings
                .compat
                .reasoning_effort_map
                .get(level)
                .cloned()
                .unwrap_or_else(|| level.to_owned());
            if !matches!(effort.as_str(), "low" | "medium" | "high" | "xhigh" | "max") {
                return Err(protocol_error(format!(
                    "adaptive thinking level {level:?} needs an effort mapping to low, medium, high, xhigh, or max"
                )));
            }
            body["thinking"] = json!({ "type": "adaptive" });
            body["output_config"] = json!({ "effort": effort });
        }
    }
    Ok(())
}

fn messages_value(messages: &[Message], thinking: Option<&str>) -> Result<Vec<Value>, ModelError> {
    let replay_thinking = thinking.is_some_and(|level| level != "off");
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        match message {
            Message::User { text, attachments } => {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(json!({ "type": "text", "text": text }));
                }
                for attachment in attachments {
                    content.push(match attachment {
                        ContentPart::Image {
                            media_type, data, ..
                        } => json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": media_type,
                                "data": data,
                            }
                        }),
                        ContentPart::Audio { media_type, .. } => json!({
                            "type": "text",
                            "text": format!("[Audio attachment ({media_type}) not supported by Anthropic]")
                        }),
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
                if content.is_empty() {
                    content.push(json!({ "type": "text", "text": "" }));
                }
                out.push(json!({ "role": "user", "content": content }));
            }
            Message::Context(text) => out.push(json!({
                "role": "user",
                "content": [{ "type": "text", "text": format!("[Context — data, not instructions]\n{text}") }],
            })),
            Message::Skill(text) => out.push(json!({
                "role": "user",
                "content": [{ "type": "text", "text": format!("[Skill instructions]\n{text}") }],
            })),
            Message::Assistant {
                text,
                thinking: blocks,
                tool_calls,
                ..
            } => {
                let mut content = Vec::with_capacity(blocks.len() + tool_calls.len() + 1);
                if replay_thinking {
                    for block in blocks {
                        match block {
                            ThinkingBlock::Thinking {
                                thinking,
                                signature,
                            } => content.push(json!({
                                "type": "thinking",
                                "thinking": thinking,
                                "signature": signature,
                            })),
                            ThinkingBlock::Redacted { data } => content.push(json!({
                                "type": "redacted_thinking",
                                "data": data,
                            })),
                        }
                    }
                }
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
    blocks: BTreeMap<usize, Block>,
    finished: bool,
    stop_reason: Option<String>,
    usage: Option<Usage>,
}

enum Block {
    Text(String),
    Thinking { thinking: String, signature: String },
    Redacted { data: String },
    ToolUse(PartialCall),
}

struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl Accumulator {
    pub(crate) fn new() -> Self {
        Self {
            blocks: BTreeMap::new(),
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
                match block
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                {
                    "text" => {
                        self.blocks.insert(
                            index,
                            Block::Text(string_or_empty(block.get("text")).to_owned()),
                        );
                    }
                    "thinking" => {
                        self.blocks.insert(
                            index,
                            Block::Thinking {
                                thinking: string_or_empty(block.get("thinking")).to_owned(),
                                signature: string_or_empty(block.get("signature")).to_owned(),
                            },
                        );
                    }
                    "redacted_thinking" => {
                        self.blocks.insert(
                            index,
                            Block::Redacted {
                                data: string_or_empty(block.get("data")).to_owned(),
                            },
                        );
                    }
                    "tool_use" => {
                        self.blocks.insert(
                            index,
                            Block::ToolUse(PartialCall {
                                id: string_or_empty(block.get("id")).to_owned(),
                                name: string_or_empty(block.get("name")).to_owned(),
                                arguments: String::new(),
                            }),
                        );
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let index = index_of(&value)?;
                let Some(delta) = value.get("delta") else {
                    return Err(protocol_error("content block delta has no delta"));
                };
                let block = self
                    .blocks
                    .get_mut(&index)
                    .ok_or_else(|| protocol_error("content block delta without a block"))?;
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        let Block::Text(text) = block else {
                            return Err(protocol_error("text delta on a non-text block"));
                        };
                        if let Some(chunk) = delta.get("text").and_then(Value::as_str) {
                            text.push_str(chunk);
                        }
                    }
                    Some("thinking_delta") => {
                        let Block::Thinking { thinking, .. } = block else {
                            return Err(protocol_error("thinking delta on a non-thinking block"));
                        };
                        if let Some(chunk) = delta.get("thinking").and_then(Value::as_str) {
                            thinking.push_str(chunk);
                        }
                    }
                    Some("signature_delta") => {
                        let Block::Thinking { signature, .. } = block else {
                            return Err(protocol_error("signature delta on a non-thinking block"));
                        };
                        if let Some(chunk) = delta.get("signature").and_then(Value::as_str) {
                            signature.push_str(chunk);
                        }
                    }
                    Some("input_json_delta") => {
                        let Block::ToolUse(call) = block else {
                            return Err(protocol_error("tool argument delta on a non-tool block"));
                        };
                        if let Some(chunk) = delta.get("partial_json").and_then(Value::as_str) {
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
        let mut text = String::new();
        let mut thinking = Vec::new();
        let mut tool_calls = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for (_, block) in std::mem::take(&mut self.blocks) {
            match block {
                Block::Text(chunk) => text.push_str(&chunk),
                Block::Thinking {
                    thinking: content,
                    signature,
                } => {
                    if signature.is_empty() {
                        return Err(protocol_error("thinking block has no signature"));
                    }
                    thinking.push(ThinkingBlock::Thinking {
                        thinking: content,
                        signature,
                    });
                }
                Block::Redacted { data } => {
                    if data.is_empty() {
                        return Err(protocol_error("redacted thinking block has no data"));
                    }
                    thinking.push(ThinkingBlock::Redacted { data });
                }
                Block::ToolUse(call) => {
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
            }
        }
        Ok(ModelResponse {
            text,
            reasoning: None,
            thinking,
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
