//! 上下文预算、分类与压缩规划。纯函数，不做 I/O。

use crate::{ContentPart, Message, Outcome, ThinkingBlock, ToolSpec};
use std::sync::Mutex;

/// 按模型校准估算值。供应商返回的 `usage.input_tokens` 是真实锚点。
pub struct ContextMeter {
    ratio: Mutex<f64>,
}

impl Default for ContextMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl ContextMeter {
    pub fn new() -> Self {
        Self {
            ratio: Mutex::new(1.0),
        }
    }

    /// 用一次真实调用校准：`estimated` 是发送前的原始估算，`actual_input` 是供应商报告的输入 token。
    pub fn record(&self, estimated: u64, actual_input: u64) {
        if estimated == 0 || actual_input == 0 {
            return;
        }
        let observed = (actual_input as f64 / estimated as f64).clamp(0.25, 8.0);
        let mut ratio = self.ratio.lock().unwrap();
        *ratio = (*ratio * 0.5 + observed * 0.5).clamp(0.25, 8.0);
    }

    /// 把原始估算换算成校准后的预计值。
    pub fn adjust(&self, estimated: u64) -> u64 {
        let ratio = *self.ratio.lock().unwrap();
        ((estimated as f64) * ratio).round() as u64
    }

    pub fn ratio(&self) -> f64 {
        *self.ratio.lock().unwrap()
    }
}

/// 上下文压力状态。软阈值前 10 个百分点预警，达到软阈值触发压缩。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextPressure {
    Normal,
    Warning,
    Compact,
}

pub fn context_pressure(projected: u64, available: u64, soft_percent: u8) -> ContextPressure {
    if available == 0 {
        return ContextPressure::Compact;
    }
    let soft = available.saturating_mul(soft_percent as u64) / 100;
    let warning_percent = soft_percent.saturating_sub(10).max(1);
    let warning = available.saturating_mul(warning_percent as u64) / 100;
    if projected > soft {
        ContextPressure::Compact
    } else if projected > warning {
        ContextPressure::Warning
    } else {
        ContextPressure::Normal
    }
}

/// 保守 token 估算：ASCII 约 4 字符一个 token，其他字符一个字符一个 token。
/// 供应商返回的 usage 可用于后续校准。
pub fn estimate_tokens(text: &str) -> u64 {
    let mut ascii = 0u64;
    let mut wide = 0u64;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            wide += 1;
        }
    }
    ascii.div_ceil(4) + wide
}

fn estimate_part(part: &ContentPart) -> u64 {
    match part {
        // 媒体 token 取决于尺寸或时长，不按 base64 长度算。没有探测值时用保守固定值，
        // 之后由 usage 校准修正。
        ContentPart::Image { media_type, .. } => 16 + estimate_tokens(media_type) + 1_600,
        ContentPart::Audio { media_type, .. } => 16 + estimate_tokens(media_type) + 2_000,
        ContentPart::File { name, text, .. } => 8 + estimate_tokens(name) + estimate_tokens(text),
        ContentPart::Unsupported {
            name,
            kind,
            reason,
            artifact,
        } => {
            8 + estimate_tokens(name)
                + estimate_tokens(kind)
                + estimate_tokens(reason)
                + estimate_tokens(artifact)
        }
    }
}

fn outcome_text(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Ok(value) => value.to_string(),
        Outcome::Err(message) => message.clone(),
        Outcome::Timeout => "tool timed out".to_owned(),
        Outcome::Cancelled => "tool cancelled".to_owned(),
    }
}

pub fn estimate_message(message: &Message) -> u64 {
    match message {
        Message::User { text, attachments } => {
            4 + estimate_tokens(text) + attachments.iter().map(estimate_part).sum::<u64>()
        }
        Message::Context(text) | Message::Skill(text) => 4 + estimate_tokens(text),
        Message::Assistant {
            text,
            reasoning,
            thinking,
            tool_calls,
        } => {
            let thinking_tokens: u64 = thinking
                .iter()
                .map(|block| match block {
                    ThinkingBlock::Thinking {
                        thinking,
                        signature,
                    } => estimate_tokens(thinking) + estimate_tokens(signature),
                    ThinkingBlock::Redacted { data } => 4 + estimate_tokens(data),
                })
                .sum();
            let call_tokens: u64 = tool_calls
                .iter()
                .map(|call| {
                    4 + estimate_tokens(&call.id)
                        + estimate_tokens(&call.name)
                        + estimate_tokens(&call.args.to_string())
                })
                .sum();
            4 + estimate_tokens(text)
                + reasoning.as_deref().map(estimate_tokens).unwrap_or(0)
                + thinking_tokens
                + call_tokens
        }
        Message::Tool { call_id, outcome } => {
            4 + estimate_tokens(call_id) + estimate_tokens(&outcome_text(outcome))
        }
    }
}

pub fn estimate_messages(messages: &[Message]) -> u64 {
    messages.iter().map(estimate_message).sum()
}

pub fn estimate_tools(tools: &[ToolSpec]) -> u64 {
    tools
        .iter()
        .map(|tool| {
            4 + estimate_tokens(&tool.name)
                + estimate_tokens(&tool.description)
                + estimate_tokens(&tool.parameters.to_string())
        })
        .sum()
}

/// 上下文中一条内容的预算分类。用于按类统计与装配决策。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextKind {
    Task,
    Attachment,
    Instruction,
    Summary,
    Dialog,
    ToolFeedback,
    ModelFeedback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextTrust {
    Instruction,
    Data,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextItem {
    pub kind: ContextKind,
    pub trust: ContextTrust,
    pub pinned: bool,
    pub tokens: u64,
}

/// 按消息类别拆出预算项。用户消息与摘要钉住；工具和模型反馈可压缩。
pub fn context_items(messages: &[Message]) -> Vec<ContextItem> {
    let mut items = Vec::new();
    for message in messages {
        match message {
            Message::User { text, attachments } => {
                items.push(ContextItem {
                    kind: ContextKind::Task,
                    trust: ContextTrust::Instruction,
                    pinned: true,
                    tokens: 4 + estimate_tokens(text),
                });
                for attachment in attachments {
                    items.push(ContextItem {
                        kind: ContextKind::Attachment,
                        trust: ContextTrust::Data,
                        pinned: true,
                        tokens: estimate_part(attachment),
                    });
                }
            }
            Message::Context(text) => items.push(ContextItem {
                kind: ContextKind::Summary,
                trust: ContextTrust::Data,
                pinned: true,
                tokens: 4 + estimate_tokens(text),
            }),
            Message::Skill(text) => items.push(ContextItem {
                kind: ContextKind::Instruction,
                trust: ContextTrust::Instruction,
                pinned: true,
                tokens: 4 + estimate_tokens(text),
            }),
            Message::Assistant {
                text,
                reasoning,
                thinking,
                tool_calls,
            } => items.push(ContextItem {
                kind: ContextKind::ModelFeedback,
                trust: ContextTrust::Data,
                pinned: false,
                tokens: estimate_message(&Message::Assistant {
                    text: text.clone(),
                    reasoning: reasoning.clone(),
                    thinking: thinking.clone(),
                    tool_calls: tool_calls.clone(),
                }),
            }),
            Message::Tool { .. } => items.push(ContextItem {
                kind: ContextKind::ToolFeedback,
                trust: ContextTrust::Data,
                pinned: false,
                tokens: estimate_message(message),
            }),
        }
    }
    items
}

/// 选择压缩后保留的起始 step。丢弃更早的 step，尽量留下 `keep_recent_tokens`。
/// 返回 1..=steps；没有任何可丢的内容时返回 `None`。
pub fn plan_kept_step(
    step_starts: &[usize],
    messages: &[Message],
    steps: u32,
    keep_recent_tokens: u64,
) -> Option<u32> {
    let steps = steps as usize;
    if steps == 0 {
        return None;
    }
    let mut per_step = Vec::with_capacity(steps);
    for step in 0..steps {
        let start = *step_starts.get(step)?;
        let end = if step + 1 < steps {
            *step_starts.get(step + 1)?
        } else {
            messages.len()
        };
        if start > end || end > messages.len() {
            return None;
        }
        per_step.push(estimate_messages(&messages[start..end]));
    }
    let mut suffix = vec![0u64; steps + 1];
    for step in (0..steps).rev() {
        suffix[step] = suffix[step + 1].saturating_add(per_step[step]);
    }
    let mut chosen = 1;
    for k in 1..=steps {
        if suffix[k] >= keep_recent_tokens {
            chosen = k;
        }
    }
    Some(chosen as u32)
}

/// 构造压缩摘要请求。`previous` 是上一份摘要；`dropped` 是被替换的原始消息。
/// 输出受 `char_budget` 限制，避免摘要请求本身超窗。
pub fn summary_prompt(previous: Option<&str>, dropped: &[Message], char_budget: usize) -> String {
    let mut prompt = String::from(
        "You compress earlier steps of an agent run into a concise checkpoint. \
         Keep the user's constraints, decisions, modified files, tool outcomes, and open items. \
         Do not invent facts. Output only the summary.\n\n",
    );
    if let Some(previous) = previous.filter(|text| !text.trim().is_empty()) {
        prompt.push_str("Previous summary:\n");
        push_bounded(&mut prompt, previous, char_budget / 3);
        prompt.push_str("\n\n");
    }
    prompt.push_str("Steps to compress:\n");
    for message in dropped {
        let line = render_message(message);
        if prompt.chars().count() >= char_budget {
            break;
        }
        let remaining = char_budget.saturating_sub(prompt.chars().count());
        push_bounded(&mut prompt, &line, remaining);
        prompt.push('\n');
    }
    prompt
}

fn render_message(message: &Message) -> String {
    match message {
        Message::User { text, attachments } => {
            let mut out = format!("user: {text}");
            for attachment in attachments {
                match attachment {
                    ContentPart::Image { .. } => out.push_str(" [image]"),
                    ContentPart::Audio { .. } => out.push_str(" [audio]"),
                    ContentPart::File { name, .. } => out.push_str(&format!(" [file {name}]")),
                    ContentPart::Unsupported { name, .. } => {
                        out.push_str(&format!(" [unsupported {name}]"))
                    }
                }
            }
            out
        }
        Message::Context(text) => format!("context: {text}"),
        Message::Skill(text) => format!("skill: {text}"),
        Message::Assistant {
            text, tool_calls, ..
        } => {
            let mut out = format!("assistant: {text}");
            for call in tool_calls {
                out.push_str(&format!(" [call {} {}({})]", call.id, call.name, call.args));
            }
            out
        }
        Message::Tool { call_id, outcome } => {
            format!("tool {call_id}: {}", outcome_text(outcome))
        }
    }
}

fn push_bounded(out: &mut String, text: &str, limit: usize) {
    if limit == 0 {
        return;
    }
    let count = text.chars().count();
    if count <= limit {
        out.push_str(text);
        return;
    }
    out.extend(text.chars().take(limit.saturating_sub(1)));
    out.push('…');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolCall;

    fn user(text: &str) -> Message {
        Message::User {
            text: text.to_owned(),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn estimates_grow_with_content() {
        assert!(estimate_tokens("hello world") > 0);
        assert!(estimate_tokens("你好") >= 2);
        assert!(estimate_tokens("a".repeat(400).as_str()) >= 100);
    }

    #[test]
    fn items_classify_pins_and_trust() {
        let messages = vec![
            user("hi"),
            Message::Assistant {
                text: "done".to_owned(),
                reasoning: None,
                thinking: Vec::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".to_owned(),
                    name: "a".to_owned(),
                    args: serde_json::json!({}),
                    invalid: None,
                }],
            },
            Message::Tool {
                call_id: "c1".to_owned(),
                outcome: Outcome::Ok(serde_json::json!(1)),
            },
        ];
        let items = context_items(&messages);
        assert_eq!(items[0].kind, ContextKind::Task);
        assert!(items[0].pinned);
        assert_eq!(items[0].trust, ContextTrust::Instruction);
        assert_eq!(items[1].kind, ContextKind::ModelFeedback);
        assert!(!items[1].pinned);
        assert_eq!(items[2].kind, ContextKind::ToolFeedback);
        assert_eq!(
            estimate_messages(&messages),
            items.iter().map(|item| item.tokens).sum::<u64>()
        );
    }

    #[test]
    fn kept_step_keeps_recent_tokens() {
        let messages = vec![
            user("hi"),
            Message::Assistant {
                text: "a".repeat(400),
                reasoning: None,
                thinking: Vec::new(),
                tool_calls: Vec::new(),
            },
            Message::Assistant {
                text: "b".repeat(400),
                reasoning: None,
                thinking: Vec::new(),
                tool_calls: Vec::new(),
            },
        ];
        let step_starts = vec![1, 2];
        let chosen = plan_kept_step(&step_starts, &messages, 2, 10).unwrap();
        assert_eq!(chosen, 1, "keep the newest step and drop the oldest");
        let all = plan_kept_step(&step_starts, &messages, 2, 1_000_000).unwrap();
        assert_eq!(all, 1, "at least one step is dropped when compacting");
    }

    #[test]
    fn summary_prompt_is_bounded() {
        let dropped = vec![user(&"x".repeat(10_000))];
        let prompt = summary_prompt(Some("old summary"), &dropped, 500);
        assert!(prompt.chars().count() <= 500 + 20);
        assert!(prompt.contains("old summary"));
    }

    #[test]
    fn meter_calibrates_from_actual_usage() {
        let meter = ContextMeter::new();
        assert_eq!(meter.adjust(100), 100);
        meter.record(100, 200);
        assert_eq!(meter.adjust(100), 150);
        meter.record(100, 100);
        assert!(meter.ratio() < 1.5 && meter.ratio() > 1.0);
    }

    #[test]
    fn pressure_warns_before_compacting() {
        assert_eq!(context_pressure(50, 100, 80), ContextPressure::Normal);
        assert_eq!(context_pressure(75, 100, 80), ContextPressure::Warning);
        assert_eq!(context_pressure(81, 100, 80), ContextPressure::Compact);
    }
}
