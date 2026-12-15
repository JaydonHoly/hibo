use crate::context::{
    assemble_prefix, context_pressure, estimate_messages, estimate_observation,
    estimate_payload_bytes, estimate_tools, plan_kept_step, ContextMeter, ContextPressure,
    PrefixDegrade, PrefixSources,
};
use crate::session::{summarize, summary_char_budget};
use crate::{
    ContextLimits, EndReason, Executor, Memory, Message, Model, ModelError, ModelErrorKind,
    ModelResponse, Observation, Outcome, SessionView, SkillCatalog, Store, ToolCall, ToolCtx,
    ToolError, ToolSpec, Toolbox,
};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// 一次 turn 所需的全部端口。由 runtime 组装，循环只读。
pub struct Deps {
    pub store: Arc<dyn Store>,
    pub model: Arc<dyn Model>,
    pub tools: Arc<dyn Toolbox>,
    pub executor: Executor,
    /// 长期记忆。为 `None` 时不检索也不注入。
    pub memory: Option<Arc<dyn Memory>>,
    /// Skill 目录。为 `None` 时不注入目录；已激活 Skill 仍来自会话日志。
    pub skills: Option<Arc<dyn SkillCatalog>>,
    /// 按模型校准的上下文估算器。所有 turn 共享。
    pub meter: Arc<ContextMeter>,
}

#[derive(Clone)]
pub struct TurnCtx {
    pub turn: String,
    pub session: String,
    pub owner: String,
    pub cancel: CancellationToken,
    pub budget: Duration,
    /// 单次工具调用上限。
    pub call_timeout: Duration,
    /// 一个 turn 最多执行的工具批数。到上限后由模型收尾并终止；已冻结的批次仍会执行。
    pub max_steps: u32,
    /// 默认目录：相对路径基准与 shell 的 cwd。不是权限边界。
    pub workspace: PathBuf,
    /// 覆盖模型默认 thinking 级别；`None` 用配置默认值。
    pub thinking: Option<String>,
    /// 上下文预算与压缩参数。
    pub context: ContextLimits,
    /// 系统提示词的估算 token。由组合根填入。
    pub system_tokens: u64,
}

#[derive(Debug)]
pub enum TurnError {
    Cancelled,
    Busy(String),
    Incomplete,
    Store(String),
    Model(ModelError),
}

impl fmt::Display for TurnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TurnError::Cancelled => write!(f, "turn cancelled"),
            TurnError::Busy(session) => write!(f, "session busy: {session}"),
            TurnError::Incomplete => write!(f, "batch incomplete; turn is resumable"),
            TurnError::Store(message) => write!(f, "store: {message}"),
            TurnError::Model(message) => write!(f, "model: {message}"),
        }
    }
}

impl std::error::Error for TurnError {}

/// 跑完一个 turn。进入前拿会话租约，退出时释放。
/// 前置：turn 已在 store 中存在。
/// 后置：成功表示 turn 已终止（`TurnState.end` 说明原因），或已推进到下一可恢复点。
pub async fn run_turn(ctx: &TurnCtx, deps: &Deps) -> Result<(), TurnError> {
    let lease = deps
        .store
        .acquire(&ctx.session, &ctx.owner)
        .await
        .map_err(TurnError::Busy)?;

    let heartbeat = LeaseHeartbeat::start(deps.store.clone(), lease.clone(), ctx.cancel.clone());
    let result = async {
        let state = deps.store.load(&ctx.turn).await.map_err(TurnError::Store)?;
        if state.end.is_none() && !state.session_maintained {
            deps.store
                .mark_session_maintained(&ctx.turn)
                .await
                .map_err(TurnError::Store)?;
            crate::session::maintain_session(ctx, deps).await?;
        }
        run_loop(ctx, deps).await
    }
    .await;
    let lease_lost = heartbeat.stop().await;
    let released = deps.store.release(&lease).await;

    // 续租失败说明会话可能已被接管。已完成的结果保留；未完成的结果按 busy 上报。
    let result = if lease_lost && !matches!(result, Ok(())) {
        Err(TurnError::Busy("session lease was lost".to_owned()))
    } else {
        result
    };

    match (result, released) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(message)) => Err(TurnError::Store(message)),
        (Err(error), _) => Err(error),
    }
}

/// 后台续租。`stop` 返回是否在停止前丢失了租约。
struct LeaseHeartbeat {
    cancel: CancellationToken,
    handle: tokio::task::JoinHandle<bool>,
}

impl LeaseHeartbeat {
    fn start(store: Arc<dyn Store>, lease: crate::Lease, turn_cancel: CancellationToken) -> Self {
        let cancel = CancellationToken::new();
        let interval = (store.lease_ttl() / 3).max(Duration::from_millis(1));
        let token = cancel.clone();
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = token.cancelled() => return false,
                    _ = tokio::time::sleep(interval) => {}
                }
                if store.renew(&lease).await.is_err() {
                    turn_cancel.cancel();
                    return true;
                }
            }
        });
        Self { cancel, handle }
    }

    async fn stop(mut self) -> bool {
        self.cancel.cancel();
        (&mut self.handle).await.unwrap_or(false)
    }
}

impl Drop for LeaseHeartbeat {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn run_loop(ctx: &TurnCtx, deps: &Deps) -> Result<(), TurnError> {
    let mut overflow_retry_step: Option<u32> = None;
    loop {
        if ctx.cancel.is_cancelled() {
            return Err(TurnError::Cancelled);
        }

        let state = deps.store.load(&ctx.turn).await.map_err(TurnError::Store)?;
        if state.end.is_some() {
            return Ok(());
        }

        let specs = deps.tools.specs();

        let response = match state.frozen.clone() {
            Some(frozen) => frozen,
            None => {
                let messages = match prepare_messages(ctx, deps, &state, &specs).await? {
                    ContextReady::Messages(messages) => messages,
                    ContextReady::Exhausted(notice) => {
                        deps.store
                            .end(&ctx.turn, EndReason::ContextExhausted, &notice)
                            .await
                            .map_err(TurnError::Store)?;
                        return Ok(());
                    }
                };
                let response = match deps
                    .model
                    .complete(
                        &ctx.turn,
                        ctx.thinking.as_deref(),
                        &messages,
                        &specs,
                        &ctx.cancel,
                    )
                    .await
                {
                    Ok(response) => response,
                    Err(error) if error.kind == ModelErrorKind::ContextTooLarge => {
                        match recover_overflow(
                            ctx,
                            deps,
                            &messages,
                            &specs,
                            &mut overflow_retry_step,
                        )
                        .await?
                        {
                            OverflowAction::Continue => continue,
                            OverflowAction::Ended => return Ok(()),
                        }
                    }
                    Err(error) => return Err(model_failure(error)),
                };
                overflow_retry_step = None;
                if let Some(usage) = response.usage {
                    let estimate = estimate_tokens_before(ctx, &messages, &specs).max(1);
                    deps.meter.record(estimate, usage.input_tokens);
                    tracing::debug!(
                        event = "context.usage",
                        turn_id = %ctx.turn,
                        step = state.step,
                        estimated = estimate,
                        input_tokens = usage.input_tokens,
                        output_tokens = usage.output_tokens,
                        ratio = deps.meter.ratio()
                    );
                }
                // 观察按 call_id 关联。重复 id 无法一一对应，冻结后推进会永远失败。
                // 协议实现已拒绝，这里拦住其他 Model 实现，避免写出无法推进的状态。
                if let Some(id) = duplicate_tool_call_id(&response.tool_calls) {
                    return Err(TurnError::Model(ModelError::new(
                        ModelErrorKind::Protocol,
                        format!("model returned duplicate tool call id {id:?}"),
                    )));
                }
                // 上限只拦新的工具批。已冻结的批次照常执行，文字回答直接终止。
                if !response.tool_calls.is_empty() && state.step >= ctx.max_steps {
                    match wrap_up(ctx, deps, &messages).await? {
                        WrapOutcome::Text(closing) => {
                            deps.store
                                .end(&ctx.turn, EndReason::StepLimit, &closing)
                                .await
                                .map_err(TurnError::Store)?;
                            return Ok(());
                        }
                        WrapOutcome::ContextTooLarge => {
                            match recover_overflow(
                                ctx,
                                deps,
                                &messages,
                                &specs,
                                &mut overflow_retry_step,
                            )
                            .await?
                            {
                                OverflowAction::Continue => continue,
                                OverflowAction::Ended => return Ok(()),
                            }
                        }
                    }
                }
                // 文字回答被截断时先让模型重写一版。冻结的是最终交付的那一版。
                let response = if response.tool_calls.is_empty() {
                    match fit_within_limit(ctx, deps, &messages, response).await? {
                        FitOutcome::Response(response) => response,
                        FitOutcome::ContextTooLarge => {
                            match recover_overflow(
                                ctx,
                                deps,
                                &messages,
                                &specs,
                                &mut overflow_retry_step,
                            )
                            .await?
                            {
                                OverflowAction::Continue => continue,
                                OverflowAction::Ended => return Ok(()),
                            }
                        }
                    }
                } else {
                    response
                };
                deps.store
                    .freeze(&ctx.turn, state.step, &response)
                    .await
                    .map_err(TurnError::Store)?;
                response
            }
        };

        if response.tool_calls.is_empty() {
            deps.store
                .end(&ctx.turn, end_reason(&response), &response.text)
                .await
                .map_err(TurnError::Store)?;
            return Ok(());
        }

        let pending: Vec<ToolCall> = response
            .tool_calls
            .iter()
            .filter(|call| !state.done.iter().any(|done| done.call_id == call.id))
            .cloned()
            .collect();

        if !pending.is_empty() {
            let attempted = |call: &ToolCall| state.attempts.iter().any(|id| id == &call.id);
            let runnable: Vec<ToolCall> = pending
                .iter()
                .filter(|call| call.invalid.is_none() && !attempted(call))
                .cloned()
                .collect();

            let mut outcomes = HashMap::new();
            if !runnable.is_empty() {
                // 先登记，再执行。崩溃后这些调用只报不确定，不自动重跑。
                let calls: Vec<String> = runnable.iter().map(|call| call.id.clone()).collect();
                deps.store
                    .attempt(&ctx.turn, state.step, &calls)
                    .await
                    .map_err(TurnError::Store)?;

                let deadline = Instant::now() + ctx.budget;
                let call_timeout = ctx.call_timeout;
                let step = state.step;

                let class_tools = deps.tools.clone();
                let class_turn = ctx.turn.clone();
                let class_session = ctx.session.clone();
                let class_workspace = ctx.workspace.clone();
                let class_cancel = ctx.cancel.child_token();
                let class_of = move |call: &ToolCall| {
                    let call_ctx = ToolCtx {
                        turn: &class_turn,
                        session: &class_session,
                        step,
                        call_id: &call.id,
                        workspace: &class_workspace,
                        cancel: &class_cancel,
                        deadline,
                        call_timeout,
                    };
                    class_tools.class_of(call, &call_ctx)
                };

                let run_tools = deps.tools.clone();
                let run_turn = ctx.turn.clone();
                let run_session = ctx.session.clone();
                let run_workspace = ctx.workspace.clone();
                let run_cancel = ctx.cancel.child_token();
                let run = move |call: ToolCall| {
                    let tools = run_tools.clone();
                    let turn = run_turn.clone();
                    let session = run_session.clone();
                    let workspace = run_workspace.clone();
                    let cancel = run_cancel.clone();
                    async move {
                        let call_id = call.id.clone();
                        let call_ctx = ToolCtx {
                            turn: &turn,
                            session: &session,
                            step,
                            call_id: &call_id,
                            workspace: &workspace,
                            cancel: &cancel,
                            deadline,
                            call_timeout,
                        };
                        tools
                            .run(&call_ctx, call)
                            .await
                            .map_err(describe_tool_error)
                    }
                };

                let results = deps
                    .executor
                    .execute(
                        runnable.clone(),
                        class_of,
                        ctx.cancel.child_token(),
                        ctx.budget,
                        run,
                    )
                    .await;

                for (call, outcome) in runnable.into_iter().zip(results) {
                    outcomes.insert(call.id, outcome);
                }
            }

            // 保持模型给出的调用顺序。无效参数只写错误观察；已开始的调用只报不确定。
            let mut observations: Vec<Observation> = pending
                .into_iter()
                .map(|call| {
                    let outcome = if let Some(reason) = call.invalid {
                        Outcome::Err(ToolError::invalid_args(reason).to_string())
                    } else if attempted(&call) {
                        Outcome::Err(ToolError::uncertain(
                            "tool call started before the process stopped; the result is unknown. \
                             Check the state before running it again",
                        )
                        .to_string())
                    } else {
                        outcomes.remove(&call.id).unwrap_or_else(|| {
                            Outcome::Err(ToolError::io("tool result missing").to_string())
                        })
                    };
                    Observation {
                        call_id: call.id,
                        outcome,
                    }
                })
                .collect();
            cap_batch_observations(&mut observations);

            deps.store
                .append(&ctx.turn, state.step, &observations)
                .await
                .map_err(TurnError::Store)?;
        }

        let advanced = deps
            .store
            .advance(&ctx.turn, state.step, response.tool_calls.len())
            .await
            .map_err(TurnError::Store)?;

        if !advanced {
            return Err(TurnError::Incomplete);
        }
    }
}

fn estimate_tokens_before(ctx: &TurnCtx, messages: &[Message], specs: &[ToolSpec]) -> u64 {
    ctx.system_tokens + estimate_tools(specs) + estimate_messages(messages)
}

fn tools_payload_bytes(specs: &[ToolSpec]) -> u64 {
    specs
        .iter()
        .map(|spec| {
            (spec.name.len() + spec.description.len() + spec.parameters.to_string().len() + 64)
                as u64
        })
        .sum()
}

/// 单个工具批的累计观察 token 上限。超出时后续观察改为 `limit` 错误，不静默截断原文。
const MAX_BATCH_OBSERVATION_TOKENS: u64 = 40_000;

fn cap_batch_observations(observations: &mut [Observation]) {
    let mut total = 0u64;
    for observation in observations.iter_mut() {
        let cost = estimate_observation(&observation.call_id, &observation.outcome);
        if total.saturating_add(cost) > MAX_BATCH_OBSERVATION_TOKENS {
            observation.outcome = Outcome::Err(
                ToolError::limit(format!(
                    "batch observation budget of {MAX_BATCH_OBSERVATION_TOKENS} tokens exceeded; \
                     result omitted. Repeat this call in a smaller batch or page the output."
                ))
                .to_string(),
            );
        }
        total = total.saturating_add(estimate_observation(
            &observation.call_id,
            &observation.outcome,
        ));
    }
}

/// 装配一次模型调用的消息。每次调用都按当前状态重建前缀。
async fn prepare_messages(
    ctx: &TurnCtx,
    deps: &Deps,
    state: &crate::TurnState,
    specs: &[ToolSpec],
) -> Result<ContextReady, TurnError> {
    let session = deps
        .store
        .session_view(&ctx.session)
        .await
        .map_err(TurnError::Store)?;
    let sources = load_prefix_sources(ctx, deps, state, session).await;
    context_messages(ctx, deps, state, &sources, specs).await
}

enum ContextReady {
    Messages(Vec<Message>),
    Exhausted(String),
}

async fn load_prefix_sources(
    ctx: &TurnCtx,
    deps: &Deps,
    state: &crate::TurnState,
    session: SessionView,
) -> PrefixSources {
    let SessionView {
        summary,
        turns,
        active_skills,
        ..
    } = session;
    let mut disabled_skills = Vec::new();
    let active_skills = active_skills
        .into_iter()
        .filter(|skill| {
            let disabled = deps
                .skills
                .as_ref()
                .is_some_and(|catalog| catalog.is_disabled(&skill.name));
            if disabled {
                disabled_skills.push(skill.name.clone());
            }
            !disabled
        })
        .collect();
    let catalog = deps
        .skills
        .as_ref()
        .map(|skills| skills.catalog_prompt())
        .unwrap_or_default();
    let mut memory_hits = Vec::new();
    if let Some(memory) = &deps.memory {
        let query = current_user_text(state);
        if !query.is_empty() {
            let project = ctx.workspace.display().to_string();
            match memory
                .recall(
                    &query,
                    &ctx.session,
                    Some(&project),
                    ctx.context.memory_top_k,
                )
                .await
            {
                Ok(hits) => memory_hits = hits,
                Err(error) => tracing::warn!(
                    event = "context.memory_failed",
                    turn_id = %ctx.turn,
                    step = state.step,
                    error = %error
                ),
            }
        }
    }
    PrefixSources {
        catalog,
        summary,
        active_skills,
        turns,
        memory_hits,
        disabled_skills,
    }
}

fn log_degrade(ctx: &TurnCtx, step: u32, degrade: &PrefixDegrade) {
    if degrade.is_empty() {
        return;
    }
    tracing::warn!(
        event = "context.degrade",
        turn_id = %ctx.turn,
        step,
        catalog_truncated = degrade.catalog_truncated,
        catalog_omitted = degrade.catalog_omitted,
        summary_truncated = degrade.summary_truncated,
        summary_omitted = degrade.summary_omitted,
        memory_omitted = degrade.memory_omitted,
        session_turns_omitted = degrade.session_turns_omitted,
        active_skills_omitted = ?degrade.active_skills_omitted,
        disabled_skills = ?degrade.disabled_skills,
        notices_omitted = degrade.notices_omitted
    );
}

/// 在预算内准备要发给模型的消息。按固定顺序降级前缀组件，再压缩当前 turn 旧 step。
async fn context_messages(
    ctx: &TurnCtx,
    deps: &Deps,
    state: &crate::TurnState,
    sources: &PrefixSources,
    specs: &[ToolSpec],
) -> Result<ContextReady, TurnError> {
    let available = ctx
        .context
        .window_tokens
        .saturating_sub(ctx.context.reserve_tokens);
    let tools_tokens = estimate_tools(specs);
    let body_limit = ctx.context.max_request_body_bytes.saturating_mul(3) / 4;
    let mut current = state.clone();
    loop {
        let ratio = deps.meter.ratio().max(0.25);
        let raw_limit = ((available as f64) / ratio).floor() as u64;
        let raw_input_budget = raw_limit
            .saturating_sub(ctx.system_tokens)
            .saturating_sub(tools_tokens);
        let view = current.view_messages();
        let view_tokens = estimate_messages(&view);
        let prefix_budget = raw_input_budget.saturating_sub(view_tokens);
        let built = assemble_prefix(sources, &ctx.context, prefix_budget);
        log_degrade(ctx, current.step, &built.degrade);
        let mut messages = built.messages;
        messages.extend(view);
        let raw = estimate_tokens_before(ctx, &messages, specs);
        let projected = deps.meter.adjust(raw);
        let pressure = context_pressure(projected, available, ctx.context.soft_percent);
        let fixed_payload = ctx
            .system_tokens
            .saturating_mul(4)
            .saturating_add(tools_payload_bytes(specs))
            .saturating_add(256);
        let payload = estimate_payload_bytes(&messages).saturating_add(fixed_payload);
        let over_body = payload > body_limit;
        if !over_body {
            match pressure {
                ContextPressure::Normal => {
                    return Ok(ContextReady::Messages(messages));
                }
                ContextPressure::Warning => {
                    tracing::warn!(
                        event = "context.warning",
                        turn_id = %ctx.turn,
                        step = current.step,
                        projected = projected,
                        available = available,
                        ratio = deps.meter.ratio()
                    );
                    return Ok(ContextReady::Messages(messages));
                }
                ContextPressure::Compact => {}
            }
        }
        let current_kept = current
            .compaction
            .as_ref()
            .map(|compaction| compaction.kept_from_step)
            .unwrap_or(0);
        let planned = plan_kept_step(
            &current.step_starts,
            &current.messages,
            current.step,
            ctx.context.keep_recent_tokens,
        );
        let next = match planned {
            Some(planned) if planned > current_kept && planned <= current.step => planned,
            _ if current_kept < current.step => current.step,
            _ => 0,
        };
        if next > current_kept && next <= current.step {
            tracing::warn!(
                event = "context.compact",
                turn_id = %ctx.turn,
                step = current.step,
                kept_from_step = next,
                projected = projected,
                available = available,
                payload = payload,
                body_limit = body_limit
            );
            compact_turn(ctx, deps, &current, next, raw).await?;
            current = deps.store.load(&ctx.turn).await.map_err(TurnError::Store)?;
            continue;
        }
        if over_body {
            tracing::warn!(
                event = "context.exhausted",
                turn_id = %ctx.turn,
                step = current.step,
                reason = "request_body",
                payload = payload,
                body_limit = body_limit,
                projected = projected,
                available = available
            );
            return Ok(ContextReady::Exhausted(local_body_exhausted_notice()));
        }
        if projected > available {
            tracing::warn!(
                event = "context.exhausted",
                turn_id = %ctx.turn,
                step = current.step,
                reason = "token_budget",
                projected = projected,
                available = available
            );
            return Ok(ContextReady::Exhausted(local_exhausted_notice()));
        }
        tracing::warn!(
            event = "context.warning",
            turn_id = %ctx.turn,
            step = current.step,
            projected = projected,
            available = available,
            ratio = deps.meter.ratio(),
            reason = "no_compactable_steps"
        );
        return Ok(ContextReady::Messages(messages));
    }
}

/// 生成摘要并写压缩事件。摘要失败时退化为墓碑摘要，不让 turn 失败。
async fn compact_turn(
    ctx: &TurnCtx,
    deps: &Deps,
    state: &crate::TurnState,
    kept_from_step: u32,
    tokens_before: u64,
) -> Result<(), TurnError> {
    let previous_kept = state
        .compaction
        .as_ref()
        .map(|compaction| compaction.kept_from_step)
        .unwrap_or(0);
    let start = state
        .step_starts
        .get(previous_kept as usize)
        .copied()
        .unwrap_or(1)
        .max(1);
    let end = state
        .step_starts
        .get(kept_from_step as usize)
        .copied()
        .unwrap_or(state.messages.len())
        .min(state.messages.len());
    let dropped: &[Message] = if start <= end {
        &state.messages[start..end]
    } else {
        &[]
    };
    let previous = state
        .compaction
        .as_ref()
        .map(|compaction| compaction.summary.as_str());
    let available = ctx
        .context
        .window_tokens
        .saturating_sub(ctx.context.reserve_tokens)
        .saturating_sub(ctx.system_tokens);
    let char_budget = summary_char_budget(available);
    let (summary, usage) = summarize(ctx, deps, previous, dropped, char_budget).await?;
    deps.store
        .compact(
            &ctx.turn,
            state.step,
            kept_from_step,
            &summary,
            tokens_before,
            usage,
        )
        .await
        .map_err(TurnError::Store)
}

fn current_user_text(state: &crate::TurnState) -> String {
    state
        .messages
        .iter()
        .find_map(|message| match message {
            Message::User { text, .. } => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}
/// 取消不是供应商失败。模型端把取消作为 `ModelErrorKind::Cancelled` 返回，
/// 这里归一为 turn 级取消，调用方只按一个变体判断。
fn model_failure(error: ModelError) -> TurnError {
    if error.kind == ModelErrorKind::Cancelled {
        TurnError::Cancelled
    } else {
        TurnError::Model(error)
    }
}

/// 观察文本以稳定错误码开头。可重试的码再补一个提示，供模型决定是否原样重发。
fn describe_tool_error(error: ToolError) -> String {
    if error.retryable {
        format!("{error} (retryable)")
    } else {
        error.to_string()
    }
}

/// 供应商说明输出被截断时，回答不完整，但仍然交付。
fn end_reason(response: &ModelResponse) -> EndReason {
    match response.stop_reason.as_deref() {
        Some("length" | "max_tokens") => EndReason::Truncated,
        _ => EndReason::Complete,
    }
}

/// 返回第一个重复的 `call_id`。没有重复时返回 `None`。
fn duplicate_tool_call_id(calls: &[ToolCall]) -> Option<String> {
    let mut seen = HashSet::with_capacity(calls.len());
    for call in calls {
        if !seen.insert(call.id.as_str()) {
            return Some(call.id.clone());
        }
    }
    None
}

/// 被输出上限截断时的回灌说明。模型看到它才会重写一版。
const TRUNCATED_NOTICE: &str = "Your previous answer was cut off by the output token limit. \
Write the complete answer again so that it fits within the limit.";

enum OverflowAction {
    Continue,
    Ended,
}

/// 供应商报超窗时的统一恢复：压缩一次后重试；已重试或无可压缩内容则终止。
async fn recover_overflow(
    ctx: &TurnCtx,
    deps: &Deps,
    messages: &[Message],
    specs: &[ToolSpec],
    overflow_retry_step: &mut Option<u32>,
) -> Result<OverflowAction, TurnError> {
    let current = deps.store.load(&ctx.turn).await.map_err(TurnError::Store)?;
    let current_kept = current
        .compaction
        .as_ref()
        .map(|compaction| compaction.kept_from_step)
        .unwrap_or(0);
    if *overflow_retry_step != Some(current.step) && current.step > current_kept {
        let planned = plan_kept_step(
            &current.step_starts,
            &current.messages,
            current.step,
            ctx.context.keep_recent_tokens,
        )
        .unwrap_or(current_kept + 1);
        let kept = planned.max(current_kept + 1).min(current.step);
        let tokens = estimate_tokens_before(ctx, messages, specs);
        compact_turn(ctx, deps, &current, kept, tokens).await?;
        *overflow_retry_step = Some(current.step);
        return Ok(OverflowAction::Continue);
    }
    deps.store
        .end(
            &ctx.turn,
            EndReason::ContextExhausted,
            &context_exhausted_notice(),
        )
        .await
        .map_err(TurnError::Store)?;
    Ok(OverflowAction::Ended)
}

enum FitOutcome {
    Response(ModelResponse),
    ContextTooLarge,
}

/// 输出被截断时，把截断原因告诉模型，让它重写一版落在上限内的回答。
/// 只重试一次：仍被截断、回答为空或调用失败时，交付原文并保留 `truncated`。
async fn fit_within_limit(
    ctx: &TurnCtx,
    deps: &Deps,
    messages: &[Message],
    response: ModelResponse,
) -> Result<FitOutcome, TurnError> {
    if end_reason(&response) != EndReason::Truncated {
        return Ok(FitOutcome::Response(response));
    }
    let mut retry = messages.to_vec();
    retry.push(Message::Assistant {
        text: response.text.clone(),
        reasoning: response.reasoning.clone(),
        thinking: response.thinking.clone(),
        tool_calls: Vec::new(),
    });
    retry.push(Message::User {
        text: TRUNCATED_NOTICE.to_owned(),
        attachments: Vec::new(),
    });
    match deps
        .model
        .complete(&ctx.turn, ctx.thinking.as_deref(), &retry, &[], &ctx.cancel)
        .await
    {
        Ok(candidate) if !candidate.text.trim().is_empty() && candidate.tool_calls.is_empty() => {
            Ok(FitOutcome::Response(candidate))
        }
        Err(error) if error.kind == ModelErrorKind::Cancelled => Err(TurnError::Cancelled),
        Err(error) if error.kind == ModelErrorKind::ContextTooLarge => {
            Ok(FitOutcome::ContextTooLarge)
        }
        _ => Ok(FitOutcome::Response(response)),
    }
}

enum WrapOutcome {
    Text(String),
    ContextTooLarge,
}

/// 到上限后由模型收尾，用户拿到的是一句完整的结束语，不是中断。
/// 模型不给文字或供应商失败时，用系统提示说明发生了什么。
async fn wrap_up(
    ctx: &TurnCtx,
    deps: &Deps,
    messages: &[Message],
) -> Result<WrapOutcome, TurnError> {
    let closing = deps
        .model
        .complete(
            &ctx.turn,
            ctx.thinking.as_deref(),
            messages,
            &[],
            &ctx.cancel,
        )
        .await;
    match closing {
        Ok(response) if !response.text.trim().is_empty() => Ok(WrapOutcome::Text(response.text)),
        Err(error) if error.kind == ModelErrorKind::Cancelled => Err(TurnError::Cancelled),
        Err(error) if error.kind == ModelErrorKind::ContextTooLarge => {
            Ok(WrapOutcome::ContextTooLarge)
        }
        _ => Ok(WrapOutcome::Text(step_limit_notice(ctx.max_steps))),
    }
}

/// 模型无法给出结束语时的兜底文案。说明发生了什么，以及怎么继续。
fn step_limit_notice(limit: u32) -> String {
    format!(
        "Stopped after {limit} tool batches because limits.max_steps was reached. \
         Raise limits.max_steps to allow more batches in one turn."
    )
}

fn context_exhausted_notice() -> String {
    "Stopped because the context did not fit after compaction. Start a new turn with a narrower task, \
     or raise the model context window in config.toml."
        .to_owned()
}

fn local_exhausted_notice() -> String {
    "Stopped because the current request and attachments exceed the model context window \
     even after local context reduction. Start a new turn with a smaller message or attachments, \
     or raise context_window in config.toml."
        .to_owned()
}

fn local_body_exhausted_notice() -> String {
    "Stopped because the current request and attachments exceed the model request body limit \
     even after local context reduction. Start a new turn with smaller attachments, \
     or raise max_request_body_bytes in config.toml."
        .to_owned()
}
