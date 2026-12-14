use crate::{
    EndReason, Executor, Message, Model, ModelError, ModelErrorKind, ModelResponse, Observation,
    Outcome, Store, ToolCall, ToolCtx, ToolError, Toolbox,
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
    let result = run_loop(ctx, deps).await;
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
    loop {
        if ctx.cancel.is_cancelled() {
            return Err(TurnError::Cancelled);
        }

        let state = deps.store.load(&ctx.turn).await.map_err(TurnError::Store)?;
        if state.end.is_some() {
            return Ok(());
        }

        let response = match state.frozen.clone() {
            Some(frozen) => frozen,
            None => {
                let specs = deps.tools.specs();
                let response = deps
                    .model
                    .complete(
                        &ctx.turn,
                        ctx.thinking.as_deref(),
                        &state.messages,
                        &specs,
                        &ctx.cancel,
                    )
                    .await
                    .map_err(model_failure)?;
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
                    let closing = wrap_up(ctx, deps, &state.messages).await?;
                    deps.store
                        .end(&ctx.turn, EndReason::StepLimit, &closing)
                        .await
                        .map_err(TurnError::Store)?;
                    return Ok(());
                }
                // 文字回答被截断时先让模型重写一版。冻结的是最终交付的那一版。
                let response = if response.tool_calls.is_empty() {
                    fit_within_limit(ctx, deps, &state.messages, response).await?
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
            let observations: Vec<Observation> = pending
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

/// 输出被截断时，把截断原因告诉模型，让它重写一版落在上限内的回答。
/// 只重试一次：仍被截断、回答为空或调用失败时，交付原文并保留 `truncated`。
async fn fit_within_limit(
    ctx: &TurnCtx,
    deps: &Deps,
    messages: &[Message],
    response: ModelResponse,
) -> Result<ModelResponse, TurnError> {
    if end_reason(&response) != EndReason::Truncated {
        return Ok(response);
    }
    let mut retry = messages.to_vec();
    retry.push(Message::Assistant {
        text: response.text.clone(),
        reasoning: response.reasoning.clone(),
        thinking: response.thinking.clone(),
        tool_calls: Vec::new(),
    });
    retry.push(Message::User(TRUNCATED_NOTICE.to_owned()));
    match deps
        .model
        .complete(&ctx.turn, ctx.thinking.as_deref(), &retry, &[], &ctx.cancel)
        .await
        .map_err(model_failure)
    {
        Ok(candidate) if !candidate.text.trim().is_empty() && candidate.tool_calls.is_empty() => {
            Ok(candidate)
        }
        Err(TurnError::Cancelled) => Err(TurnError::Cancelled),
        _ => Ok(response),
    }
}

/// 到上限后由模型收尾，用户拿到的是一句完整的结束语，不是中断。
/// 模型不给文字或供应商失败时，用系统提示说明发生了什么。
async fn wrap_up(ctx: &TurnCtx, deps: &Deps, messages: &[Message]) -> Result<String, TurnError> {
    let closing = deps
        .model
        .complete(
            &ctx.turn,
            ctx.thinking.as_deref(),
            messages,
            &[],
            &ctx.cancel,
        )
        .await
        .map_err(model_failure);
    match closing {
        Ok(response) if !response.text.trim().is_empty() => Ok(response.text),
        Err(TurnError::Cancelled) => Err(TurnError::Cancelled),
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
