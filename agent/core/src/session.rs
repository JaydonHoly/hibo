//! 会话级维护与摘要生成。入口维护在 turn 边界执行；摘要生成同时服务 turn 内压缩。

use crate::context::{
    estimate_messages, estimate_payload_bytes, estimate_tokens, summary_prompt, truncate_tokens,
    SUMMARY_SYSTEM_PROMPT,
};
use crate::model_call::invoke_model;
use crate::turn::{Deps, TurnCtx, TurnError};
use crate::{Lease, Message, ModelCallPurpose, ModelErrorKind, ModelRequest, SessionTurn, Usage};

/// 把超出保留条件的已结束 turn 折进会话摘要。
/// 摘要写入会话日志后再次调用不会重复触发模型调用。
pub(crate) async fn maintain_session(
    ctx: &TurnCtx,
    deps: &Deps,
    lease: &Lease,
) -> Result<(), TurnError> {
    let mut view = deps
        .store
        .session_view(&ctx.session)
        .await
        .map_err(TurnError::Store)?;
    let keep = ctx.context.session_keep_turns.max(1);
    let mut cut = view.turns.len().saturating_sub(keep);
    let summary_tokens = view.summary.as_deref().map(estimate_tokens).unwrap_or(0);
    let turn_tokens: Vec<u64> = view
        .turns
        .iter()
        .map(|turn| estimate_messages(&turn.messages))
        .collect();
    let turn_bytes: Vec<u64> = view
        .turns
        .iter()
        .map(|turn| estimate_payload_bytes(&turn.messages))
        .collect();
    let max_payload = ctx.context.max_request_body_bytes / 4;
    let mut kept_tokens = summary_tokens + turn_tokens[cut..].iter().sum::<u64>();
    let mut kept_bytes: u64 = turn_bytes[cut..].iter().sum();
    while cut < view.turns.len()
        && (kept_tokens > ctx.context.session_history_max_tokens || kept_bytes > max_payload)
    {
        kept_tokens -= turn_tokens[cut];
        kept_bytes -= turn_bytes[cut];
        cut += 1;
    }
    if cut == 0 {
        return Ok(());
    }
    let old: Vec<SessionTurn> = view.turns.drain(..cut).collect();
    let mut dropped = Vec::new();
    for turn in &old {
        dropped.extend(turn.messages.clone());
    }
    let mut covered = view.covered_turns.clone();
    covered.extend(old.iter().map(|turn| turn.turn.clone()));
    let previous = view.summary.as_deref();
    let available = ctx
        .context
        .window_tokens
        .saturating_sub(ctx.context.reserve_tokens)
        .saturating_sub(ctx.system_tokens);
    let char_budget = summary_char_budget(available);
    let (summary, usage) = summarize(ctx, deps, 0, previous, &dropped, char_budget).await?;
    let tokens_before = estimate_messages(&dropped);
    deps.store
        .save_session_summary(
            lease,
            &ctx.session,
            &summary,
            &covered,
            tokens_before,
            usage,
        )
        .await
        .map_err(TurnError::Store)?;
    Ok(())
}

/// 生成摘要。取消以外的失败退化为墓碑摘要；输出截断到 `summary_max_tokens`。
pub(crate) async fn summarize(
    ctx: &TurnCtx,
    deps: &Deps,
    step: u32,
    previous: Option<&str>,
    dropped: &[Message],
    char_budget: usize,
) -> Result<(String, Option<Usage>), TurnError> {
    let prompt = summary_prompt(previous, dropped, char_budget);
    let estimate = estimate_tokens(SUMMARY_SYSTEM_PROMPT) + 4 + estimate_tokens(&prompt);
    let request = Message::User {
        text: prompt,
        attachments: Vec::new(),
    };
    let messages = [request];
    let request = ModelRequest {
        turn_id: &ctx.turn,
        step,
        purpose: ModelCallPurpose::Summary,
        system: SUMMARY_SYSTEM_PROMPT,
        thinking: Some("off"),
        messages: &messages,
        tools: &[],
        cancel: &ctx.cancel,
    };
    let mut usage = None;
    let summary = match invoke_model(deps, request, estimate).await {
        Ok(response) if !response.text.trim().is_empty() => {
            usage = response.usage;
            response.text.trim().to_owned()
        }
        Err(error) if error.kind == ModelErrorKind::Cancelled => return Err(TurnError::Cancelled),
        _ => fallback_summary(previous, dropped.len()),
    };
    let summary = truncate_tokens(&summary, ctx.context.summary_max_tokens);
    Ok((summary, usage))
}

fn fallback_summary(previous: Option<&str>, dropped_messages: usize) -> String {
    let mut summary = String::new();
    if let Some(previous) = previous.filter(|text| !text.trim().is_empty()) {
        summary.push_str(previous.trim());
        summary.push('\n');
    }
    summary.push_str(&format!(
        "[{dropped_messages} earlier messages were compacted; summary unavailable]"
    ));
    summary
}

pub(crate) fn summary_char_budget(available_tokens: u64) -> usize {
    let available = usize::try_from(available_tokens).unwrap_or(usize::MAX);
    available.saturating_sub(512).clamp(512, 24_000)
}
