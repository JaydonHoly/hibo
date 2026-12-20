use crate::context::{
    assemble_prefix, context_pressure, estimate_messages, estimate_observation,
    estimate_payload_bytes, estimate_tools, plan_kept_step, ContextMeter, ContextPressure,
    PrefixDegrade, PrefixSources,
};
use crate::model_call::invoke_model;
use crate::session::{summarize, summary_char_budget};
use crate::{
    AcquireError, CompactionTrigger, ContextLimits, EndReason, Executor, FinishKind, Lease,
    LeaseState, Memory, Message, Model, ModelCallPurpose, ModelDeltaSink, ModelError,
    ModelErrorKind, ModelRequest, ModelResponse, Observation, Outcome, SessionView, SkillCatalog,
    Store, ToolCall, ToolCtx, ToolError, ToolOutputSink, ToolOutputStream, ToolSpec, Toolbox,
};
use async_trait::async_trait;
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// 循环安全点的钩子。模型调用前调用。用于执行层注入用户插话与检测打断。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookDecision {
    Continue,
    Cancel,
}

#[async_trait]
pub trait TurnHook: Send + Sync {
    /// 前置：已持有会话租约，state 为当前持久状态。
    /// 可以写入新的用户消息事件；返回 Cancel 时循环以 TurnError::Cancelled 退出。
    async fn before_model(
        &self,
        ctx: &TurnCtx,
        state: &crate::TurnState,
        lease: &Lease,
    ) -> Result<HookDecision, TurnError>;
}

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
    /// 模型调用前的执行层钩子。
    pub hook: Option<Arc<dyn TurnHook>>,
    /// 模型实时增量接收方。为 `None` 时使用非流式调用。
    pub delta: Option<Arc<dyn ModelDeltaSink>>,
    /// 工具实时输出接收方。为 `None` 时不发送工具输出增量。
    pub tool_output: Option<Arc<dyn ToolOutputSink>>,
}

#[derive(Clone)]
pub struct TurnCtx {
    pub turn: String,
    pub session: String,
    pub owner: String,
    pub cancel: CancellationToken,
    pub budget: Duration,
    /// 一个 turn 最多执行的工具批数。到上限后由模型收尾并终止；已冻结的批次仍会执行。
    pub max_steps: u32,
    /// 默认目录：相对路径基准与 shell 的 cwd。不是权限边界。
    pub workspace: PathBuf,
    /// 覆盖模型默认 thinking 级别；`None` 用配置默认值。
    pub thinking: Option<String>,
    /// 上下文预算与压缩参数。
    pub context: ContextLimits,
    /// 本次 turn 使用的最终系统提示词。由组合根填入。
    pub system_prompt: String,
    /// 系统提示词的估算 token。由组合根填入。
    pub system_tokens: u64,
}

struct BatchCall {
    turn: String,
    session: String,
    step: u32,
    workspace: PathBuf,
    lease: Lease,
    cancel: CancellationToken,
    deadline: Instant,
    call_timeout: Duration,
    output: Option<Arc<dyn ToolOutputSink>>,
}

impl BatchCall {
    fn ctx<'a>(&'a self, call_id: &'a str) -> ToolCtx<'a> {
        ToolCtx {
            turn: &self.turn,
            session: &self.session,
            step: self.step,
            call_id,
            workspace: &self.workspace,
            lease: &self.lease,
            cancel: &self.cancel,
            deadline: self.deadline,
            call_timeout: self.call_timeout,
            output: self.output.clone(),
        }
    }
}

/// 批级输出闸门。批执行结束后关闭，丢弃迟到或遗留的输出，保证 `tool.result` 之后不再出现该批增量。
struct ToolOutputGate {
    inner: Arc<dyn ToolOutputSink>,
    open: std::sync::Mutex<bool>,
}

impl ToolOutputGate {
    fn new(inner: Arc<dyn ToolOutputSink>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            open: std::sync::Mutex::new(true),
        })
    }

    fn close(&self) {
        *self.open.lock().unwrap() = false;
    }
}

impl ToolOutputSink for ToolOutputGate {
    fn delta(
        &self,
        session: &str,
        turn_id: &str,
        step: u32,
        call_id: &str,
        stream: ToolOutputStream,
        text: &str,
    ) {
        let open = self.open.lock().unwrap();
        if *open {
            self.inner
                .delta(session, turn_id, step, call_id, stream, text);
        }
    }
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
/// 后置：返回 `Ok` 表示 turn 已终止（`TurnState.end` 说明原因）。
/// 返回错误时 turn 可能停在可恢复点；调用方可按原 turn 恢复。
pub async fn run_turn(ctx: &TurnCtx, deps: &Deps) -> Result<(), TurnError> {
    let lease =
        deps.store
            .acquire(&ctx.session, &ctx.owner)
            .await
            .map_err(|error| match error {
                AcquireError::Held(owner) => TurnError::Busy(format!("held by {owner}")),
                AcquireError::Store(message) => TurnError::Store(message),
            })?;

    let heartbeat = LeaseHeartbeat::start(deps.store.clone(), lease.clone(), ctx.cancel.clone());
    let result = async {
        let state = deps.store.load(&ctx.turn).await.map_err(TurnError::Store)?;
        if state.end.is_some() {
            return Ok(());
        }
        if !state.session_maintained {
            deps.store
                .mark_session_maintained(&lease, &ctx.turn)
                .await
                .map_err(TurnError::Store)?;
            crate::session::maintain_session(ctx, deps, &lease).await?;
        }
        run_loop(ctx, deps, &lease).await
    }
    .await;
    let mut lease_failure = heartbeat.stop().await;
    if lease_failure.is_none() && result.is_err() {
        if let Ok(LeaseState::Lost) = deps.store.lease_state(&lease).await {
            lease_failure = Some(LeaseFailure::Lost("lease is gone or taken over".to_owned()));
        }
    }
    let released = deps.store.release(&lease).await;

    // 租约丢失/被接管按 busy 上报；仅过期未接管或存储失败按 store 错误上报。已完成的结果保留。
    let result = if let Some(failure) = lease_failure {
        if matches!(result, Ok(())) {
            result
        } else {
            match failure {
                LeaseFailure::Lost(reason) => {
                    Err(TurnError::Busy(format!("session lease was lost: {reason}")))
                }
                LeaseFailure::Store(message) => Err(TurnError::Store(message)),
            }
        }
    } else {
        result
    };

    match (result, released) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(message)) => Err(TurnError::Store(message)),
        (Err(error), _) => Err(error),
    }
}

/// 后台续租失败分类。`Lost` 表示租约已被接管或丢失；`Store` 表示仅过期未接管或存储失败。
enum LeaseFailure {
    Lost(String),
    Store(String),
}

/// 后台续租。`stop` 返回停止前最后一次续租失败的结果。
struct LeaseHeartbeat {
    cancel: CancellationToken,
    handle: tokio::task::JoinHandle<Option<LeaseFailure>>,
}

impl LeaseHeartbeat {
    fn start(store: Arc<dyn Store>, lease: crate::Lease, turn_cancel: CancellationToken) -> Self {
        let cancel = CancellationToken::new();
        let interval = (store.lease_ttl() / 3).max(Duration::from_millis(1));
        let token = cancel.clone();
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = token.cancelled() => return None,
                    _ = tokio::time::sleep(interval) => {}
                }
                if let Err(error) = store.renew(&lease).await {
                    turn_cancel.cancel();
                    let failure = match store.lease_state(&lease).await {
                        Ok(LeaseState::Lost) => LeaseFailure::Lost(error),
                        _ => LeaseFailure::Store(error),
                    };
                    return Some(failure);
                }
            }
        });
        Self { cancel, handle }
    }

    async fn stop(mut self) -> Option<LeaseFailure> {
        self.cancel.cancel();
        (&mut self.handle).await.unwrap_or(None)
    }
}

impl Drop for LeaseHeartbeat {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn run_loop(ctx: &TurnCtx, deps: &Deps, lease: &Lease) -> Result<(), TurnError> {
    loop {
        if ctx.cancel.is_cancelled() {
            return Err(TurnError::Cancelled);
        }

        let mut state = deps.store.load(&ctx.turn).await.map_err(TurnError::Store)?;
        if state.is_terminal() {
            return Ok(());
        }

        if state.frozen.is_none() {
            if let Some(hook) = &deps.hook {
                if hook.before_model(ctx, &state, lease).await? == HookDecision::Cancel {
                    return Err(TurnError::Cancelled);
                }
                state = deps.store.load(&ctx.turn).await.map_err(TurnError::Store)?;
                if state.is_terminal() {
                    return Ok(());
                }
                if ctx.cancel.is_cancelled() {
                    return Err(TurnError::Cancelled);
                }
            }
        }

        let specs = deps.tools.specs();

        let response = match state.frozen.clone() {
            Some(frozen) => frozen,
            None => {
                let messages = match prepare_messages(ctx, deps, &state, &specs, lease).await? {
                    ContextReady::Messages(messages) => messages,
                    ContextReady::Exhausted(notice) => {
                        if ctx.cancel.is_cancelled() {
                            return Err(TurnError::Cancelled);
                        }
                        deps.store
                            .end(lease, &ctx.turn, EndReason::ContextExhausted, &notice)
                            .await
                            .map_err(TurnError::Store)?;
                        return Ok(());
                    }
                };
                let request = ModelRequest {
                    turn_id: &ctx.turn,
                    step: state.step,
                    purpose: ModelCallPurpose::Step,
                    system: &ctx.system_prompt,
                    thinking: ctx.thinking.as_deref(),
                    messages: &messages,
                    tools: &specs,
                    cancel: &ctx.cancel,
                };
                let estimate = estimate_tokens_before(ctx, &messages, &specs);
                let response = match invoke_model(deps, request, estimate).await {
                    Ok(response) => response,
                    Err(error) if error.kind == ModelErrorKind::ContextTooLarge => {
                        match recover_overflow(ctx, deps, &messages, &specs, lease).await? {
                            OverflowAction::Continue => continue,
                            OverflowAction::Ended => return Ok(()),
                        }
                    }
                    Err(error) => return Err(model_failure(error)),
                };
                if ctx.cancel.is_cancelled() {
                    return Err(TurnError::Cancelled);
                }
                // 上限只拦新的工具批。已冻结的批次照常执行，文字回答直接终止。
                if !response.tool_calls.is_empty() && state.step >= ctx.max_steps {
                    let closing = wrap_up(ctx, deps, state.step, &messages).await?;
                    deps.store
                        .end(lease, &ctx.turn, EndReason::StepLimit, &closing)
                        .await
                        .map_err(TurnError::Store)?;
                    return Ok(());
                }
                // 文字回答被截断时先让模型重写一版。冻结的是最终交付的那一版。
                let response = if response.tool_calls.is_empty() {
                    fit_within_limit(ctx, deps, state.step, &messages, response).await?
                } else {
                    response
                };
                deps.store
                    .freeze(lease, &ctx.turn, state.step, &response)
                    .await
                    .map_err(TurnError::Store)?;
                response
            }
        };

        if response.tool_calls.is_empty() {
            if ctx.cancel.is_cancelled() {
                return Err(TurnError::Cancelled);
            }
            deps.store
                .end(lease, &ctx.turn, end_reason(&response), &response.text)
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
                    .attempt(lease, &ctx.turn, state.step, &calls)
                    .await
                    .map_err(TurnError::Store)?;

                let deadline = Instant::now() + ctx.budget;
                let output_gate = deps.tool_output.clone().map(ToolOutputGate::new);
                let output: Option<Arc<dyn ToolOutputSink>> = output_gate
                    .clone()
                    .map(|gate| gate as Arc<dyn ToolOutputSink>);
                let batch = Arc::new(BatchCall {
                    turn: ctx.turn.clone(),
                    session: ctx.session.clone(),
                    step: state.step,
                    workspace: ctx.workspace.clone(),
                    lease: lease.clone(),
                    cancel: ctx.cancel.child_token(),
                    deadline,
                    call_timeout: deps.executor.call_timeout(),
                    output,
                });

                let class_tools = deps.tools.clone();
                let class_batch = batch.clone();
                let class_of = move |call: &ToolCall| {
                    let call_ctx = class_batch.ctx(&call.id);
                    class_tools.class_of(call, &call_ctx)
                };

                let run_tools = deps.tools.clone();
                let run_batch = batch.clone();
                let run = move |call: ToolCall| {
                    let tools = run_tools.clone();
                    let batch = run_batch.clone();
                    async move {
                        let call_id = call.id.clone();
                        let call_ctx = batch.ctx(&call_id);
                        tools
                            .run(&call_ctx, call)
                            .await
                            .map_err(describe_tool_error)
                    }
                };

                let results = deps
                    .executor
                    .execute_until(
                        tokio::time::Instant::from_std(deadline),
                        runnable.clone(),
                        class_of,
                        batch.cancel.clone(),
                        run,
                    )
                    .await;
                if let Some(gate) = &output_gate {
                    gate.close();
                }

                for (call, outcome) in runnable.into_iter().zip(results) {
                    outcomes.insert(call.id, outcome);
                }
            }

            // 保持模型给出的调用顺序。无效参数只写错误观察；已尝试的调用只报可能已开始。
            let mut observations: Vec<Observation> = pending
                .into_iter()
                .map(|call| {
                    let outcome = if let Some(reason) = call.invalid {
                        let reason = format!("{reason}; retry the call with valid JSON");
                        Outcome::Err(ToolError::invalid_args(reason).to_string())
                    } else if attempted(&call) {
                        Outcome::Err(ToolError::uncertain(
                            "tool call may have started before the process stopped; the result is \
                             unknown. Check the state before running it again",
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
            cap_batch_observations(&state.done, &mut observations);

            deps.store
                .append(lease, &ctx.turn, state.step, &observations)
                .await
                .map_err(TurnError::Store)?;
        }

        let advanced = deps
            .store
            .advance(lease, &ctx.turn, state.step, response.tool_calls.len())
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

fn limit_observation() -> Outcome {
    Outcome::Err(
        ToolError::limit(format!(
            "batch observation budget of {MAX_BATCH_OBSERVATION_TOKENS} tokens exceeded; \
             result omitted. Repeat this call in a smaller batch or page the output."
        ))
        .to_string(),
    )
}

/// `prior` 是同批已落盘的观察。每条观察最终要么保留原文，要么替换为 limit 错误；
/// 为剩余位置预留两者中较小的成本，超出上限时优先保留能放下的原文。
fn cap_batch_observations(prior: &[Observation], observations: &mut [Observation]) {
    let mut total: u64 = prior
        .iter()
        .map(|observation| estimate_observation(&observation.call_id, &observation.outcome))
        .sum();
    let limit = limit_observation();
    let compact_limit = Outcome::Err("limit".to_owned());
    let actual: Vec<u64> = observations
        .iter()
        .map(|observation| estimate_observation(&observation.call_id, &observation.outcome))
        .collect();
    let floors: Vec<u64> = observations
        .iter()
        .map(|observation| estimate_observation(&observation.call_id, &limit))
        .collect();
    let compact_floors: Vec<u64> = observations
        .iter()
        .map(|observation| estimate_observation(&observation.call_id, &compact_limit))
        .collect();
    let mut suffix_min = vec![0u64; observations.len() + 1];
    for idx in (0..observations.len()).rev() {
        let minimum = actual[idx].min(compact_floors[idx]);
        suffix_min[idx] = suffix_min[idx + 1].saturating_add(minimum);
    }
    for (idx, observation) in observations.iter_mut().enumerate() {
        let available = MAX_BATCH_OBSERVATION_TOKENS
            .saturating_sub(total)
            .saturating_sub(suffix_min[idx + 1]);
        if actual[idx] <= available {
            total = total.saturating_add(actual[idx]);
        } else if floors[idx] <= available {
            observation.outcome = limit.clone();
            total = total.saturating_add(floors[idx]);
        } else if compact_floors[idx] <= available || compact_floors[idx] < actual[idx] {
            observation.outcome = compact_limit.clone();
            total = total.saturating_add(compact_floors[idx]);
        } else {
            total = total.saturating_add(actual[idx]);
        }
    }
}

/// 装配一次模型调用的消息。每次调用都按当前状态重建前缀。
async fn prepare_messages(
    ctx: &TurnCtx,
    deps: &Deps,
    state: &crate::TurnState,
    specs: &[ToolSpec],
    lease: &Lease,
) -> Result<ContextReady, TurnError> {
    let session = deps
        .store
        .session_view(&ctx.session)
        .await
        .map_err(TurnError::Store)?;
    let sources = load_prefix_sources(ctx, deps, state, session).await;
    context_messages(ctx, deps, state, &sources, specs, lease).await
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
    lease: &Lease,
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
            compact_turn(
                ctx,
                deps,
                &current,
                next,
                raw,
                CompactionTrigger::Budget,
                lease,
            )
            .await?;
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
    trigger: CompactionTrigger,
    lease: &Lease,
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
    let (summary, usage) = summarize(ctx, deps, state.step, previous, dropped, char_budget).await?;
    deps.store
        .compact(
            lease,
            &ctx.turn,
            state.step,
            kept_from_step,
            &summary,
            tokens_before,
            usage,
            trigger,
        )
        .await
        .map_err(TurnError::Store)
}

fn current_user_text(state: &crate::TurnState) -> String {
    state.latest_user_text()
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
    match response.finish {
        FinishKind::Truncated => EndReason::Truncated,
        FinishKind::Normal => EndReason::Complete,
    }
}

/// 被输出上限截断时的回灌说明。模型看到它才会重写一版。
const TRUNCATED_NOTICE: &str = "Your previous answer was cut off by the output token limit. \
Write the complete answer again so that it fits within the limit.";

enum OverflowAction {
    Continue,
    Ended,
}

/// 供应商报超窗时的统一恢复：同一 step 只压缩重试一次；已重试或无可压缩内容则终止。
async fn recover_overflow(
    ctx: &TurnCtx,
    deps: &Deps,
    messages: &[Message],
    specs: &[ToolSpec],
    lease: &Lease,
) -> Result<OverflowAction, TurnError> {
    let current = deps.store.load(&ctx.turn).await.map_err(TurnError::Store)?;
    let current_kept = current
        .compaction
        .as_ref()
        .map(|compaction| compaction.kept_from_step)
        .unwrap_or(0);
    if current.overflow_retried_step != Some(current.step) && current.step > current_kept {
        let planned = plan_kept_step(
            &current.step_starts,
            &current.messages,
            current.step,
            ctx.context.keep_recent_tokens,
        )
        .unwrap_or(current_kept + 1);
        let kept = planned.max(current_kept + 1).min(current.step);
        let tokens = estimate_tokens_before(ctx, messages, specs);
        compact_turn(
            ctx,
            deps,
            &current,
            kept,
            tokens,
            CompactionTrigger::OverflowRetry,
            lease,
        )
        .await?;
        return Ok(OverflowAction::Continue);
    }
    deps.store
        .end(
            lease,
            &ctx.turn,
            EndReason::ContextExhausted,
            &context_exhausted_notice(),
        )
        .await
        .map_err(TurnError::Store)?;
    Ok(OverflowAction::Ended)
}

/// 输出被截断时，把截断原因告诉模型，让它重写一版落在上限内的回答。
/// 只重试一次：候选非空且不带工具调用时交付候选（仍截断也交付并记 `truncated`）；
/// 候选为空、带工具调用或调用失败时交付原回答并保留 `truncated`。
async fn fit_within_limit(
    ctx: &TurnCtx,
    deps: &Deps,
    step: u32,
    messages: &[Message],
    response: ModelResponse,
) -> Result<ModelResponse, TurnError> {
    if response.finish != FinishKind::Truncated {
        return Ok(response);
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
    let estimate = estimate_tokens_before(ctx, &retry, &[]);
    let request = ModelRequest {
        turn_id: &ctx.turn,
        step,
        purpose: ModelCallPurpose::TruncatedRewrite,
        system: &ctx.system_prompt,
        thinking: ctx.thinking.as_deref(),
        messages: &retry,
        tools: &[],
        cancel: &ctx.cancel,
    };
    match invoke_model(deps, request, estimate).await {
        Ok(candidate) if !candidate.text.trim().is_empty() && candidate.tool_calls.is_empty() => {
            Ok(candidate)
        }
        Err(error) if error.kind == ModelErrorKind::Cancelled => Err(TurnError::Cancelled),
        _ => Ok(response),
    }
}

/// 到上限后由模型收尾，用户拿到的是一句完整的结束语，不是中断。
/// 模型不给文字或供应商失败时，用系统提示说明发生了什么。
async fn wrap_up(
    ctx: &TurnCtx,
    deps: &Deps,
    step: u32,
    messages: &[Message],
) -> Result<String, TurnError> {
    let estimate = estimate_tokens_before(ctx, messages, &[]);
    let request = ModelRequest {
        turn_id: &ctx.turn,
        step,
        purpose: ModelCallPurpose::WrapUp,
        system: &ctx.system_prompt,
        thinking: ctx.thinking.as_deref(),
        messages,
        tools: &[],
        cancel: &ctx.cancel,
    };
    match invoke_model(deps, request, estimate).await {
        Ok(response)
            if !response.text.trim().is_empty() && response.finish != FinishKind::Truncated =>
        {
            Ok(response.text)
        }
        Err(error) if error.kind == ModelErrorKind::Cancelled => Err(TurnError::Cancelled),
        _ => Ok(step_limit_notice(ctx.max_steps)),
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn observation(call_id: &str, text_bytes: usize) -> Observation {
        Observation {
            call_id: call_id.to_owned(),
            outcome: Outcome::Ok(Value::String("x".repeat(text_bytes))),
        }
    }

    fn total(observations: &[Observation]) -> u64 {
        observations
            .iter()
            .map(|observation| estimate_observation(&observation.call_id, &observation.outcome))
            .sum()
    }

    #[test]
    fn cap_counts_prior_done_observations() {
        let prior = vec![observation("c0", 159_000)];
        let mut pending = vec![observation("c1", 4_000), observation("c2", 4_000)];
        let before = total(&prior);
        assert!(before < MAX_BATCH_OBSERVATION_TOKENS);
        cap_batch_observations(&prior, &mut pending);
        assert!(
            before + total(&pending) <= MAX_BATCH_OBSERVATION_TOKENS,
            "prior {before} + pending {} exceeds the cap",
            total(&pending)
        );
        assert!(pending.iter().all(|item| matches!(
            &item.outcome,
            Outcome::Err(message) if message.contains("batch observation budget")
        )));
    }

    #[test]
    fn replacement_limit_error_does_not_push_the_batch_over_the_cap() {
        let mut observations = vec![observation("c0", 159_968), observation("c1", 0)];
        let before = total(&observations[..1]);
        assert!(before <= MAX_BATCH_OBSERVATION_TOKENS);
        cap_batch_observations(&[], &mut observations);
        assert!(
            total(&observations) <= MAX_BATCH_OBSERVATION_TOKENS,
            "capped total {} exceeds the cap",
            total(&observations)
        );
        assert!(matches!(
            &observations[0].outcome,
            Outcome::Err(message) if message.contains("batch observation budget")
        ));
    }

    #[test]
    fn cap_keeps_batches_that_fit_with_many_small_observations() {
        let mut observations: Vec<Observation> = (0..1054)
            .map(|index| Observation {
                call_id: format!("{index:04}"),
                outcome: Outcome::Ok(Value::Bool(true)),
            })
            .collect();
        let expected = total(&observations);
        assert!(expected <= MAX_BATCH_OBSERVATION_TOKENS);
        cap_batch_observations(&[], &mut observations);
        assert_eq!(total(&observations), expected);
        assert!(observations
            .iter()
            .all(|item| matches!(item.outcome, Outcome::Ok(_))));
    }

    #[test]
    fn cap_keeps_a_large_observation_when_the_batch_still_fits() {
        let mut observations = vec![observation("c0", 126_000)];
        observations.extend((0..250).map(|index| Observation {
            call_id: format!("{index:04}"),
            outcome: Outcome::Ok(Value::Bool(true)),
        }));
        let expected = total(&observations);
        assert!(expected <= MAX_BATCH_OBSERVATION_TOKENS);
        cap_batch_observations(&[], &mut observations);
        assert_eq!(total(&observations), expected);
        assert!(matches!(observations[0].outcome, Outcome::Ok(_)));
    }

    #[test]
    fn cap_uses_compact_limit_error_when_prior_leaves_little_room() {
        let prior = vec![observation("c0", 159_940)];
        let mut pending = vec![observation("c1", 10_000)];
        let before = total(&prior);
        assert!(before <= MAX_BATCH_OBSERVATION_TOKENS);
        cap_batch_observations(&prior, &mut pending);
        assert!(
            before + total(&pending) <= MAX_BATCH_OBSERVATION_TOKENS,
            "prior {before} + pending {} exceeds the cap",
            total(&pending)
        );
        assert!(matches!(&pending[0].outcome, Outcome::Err(message) if message == "limit"));
    }
}
