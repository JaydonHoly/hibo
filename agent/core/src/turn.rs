use crate::{
    Executor, Model, ModelError, ModelErrorKind, Observation, Outcome, Store, ToolCall, ToolCtx,
    ToolError, Toolbox,
};
use std::collections::HashMap;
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
    /// 一个 turn 最多执行的工具批数。已冻结的批次不因上限丢弃。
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
    /// 已达到工具批数上限。已冻结的批次保留，提高上限后可续跑。
    StepLimit(u32),
    Store(String),
    Model(ModelError),
}

impl fmt::Display for TurnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TurnError::Cancelled => write!(f, "turn cancelled"),
            TurnError::Busy(session) => write!(f, "session busy: {session}"),
            TurnError::Incomplete => write!(f, "batch incomplete; turn is resumable"),
            TurnError::StepLimit(limit) => write!(
                f,
                "step limit reached after {limit} tool batches; raise max_steps to resume"
            ),
            TurnError::Store(message) => write!(f, "store: {message}"),
            TurnError::Model(message) => write!(f, "model: {message}"),
        }
    }
}

impl std::error::Error for TurnError {}

/// 跑完一个 turn。进入前拿会话租约，退出时释放。
/// 前置：turn 已在 store 中存在。后置：成功表示已有最终回答，或已推进到下一可恢复点。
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
        if state.final_text.is_some() {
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
                deps.store
                    .freeze(&ctx.turn, state.step, &response)
                    .await
                    .map_err(TurnError::Store)?;
                response
            }
        };

        if response.tool_calls.is_empty() {
            deps.store
                .finish(&ctx.turn, &response.text)
                .await
                .map_err(TurnError::Store)?;
            return Ok(());
        }

        // 上限只拦下一批工具。最终回答不占批数，也不会被上限挡住。
        if state.step >= ctx.max_steps {
            return Err(TurnError::StepLimit(ctx.max_steps));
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
