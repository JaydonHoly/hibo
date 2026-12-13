use crate::{Executor, Model, ModelError, ModelErrorKind, Observation, Store, ToolCall, Toolbox};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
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
/// 前置：turn 已在 store 中存在。后置：成功表示已有最终回答，或已推进到下一可恢复点。
pub async fn run_turn(ctx: &TurnCtx, deps: &Deps) -> Result<(), TurnError> {
    let lease = deps
        .store
        .acquire(&ctx.session, &ctx.owner)
        .await
        .map_err(TurnError::Busy)?;

    let result = run_loop(ctx, deps).await;
    let released = deps.store.release(&lease).await;

    match (result, released) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(message)) => Err(TurnError::Store(message)),
        (Err(error), _) => Err(error),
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
                    .complete(&state.messages, &specs, &ctx.cancel)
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

        let pending: Vec<ToolCall> = response
            .tool_calls
            .iter()
            .filter(|call| !state.done.iter().any(|done| done.call_id == call.id))
            .cloned()
            .collect();

        if !pending.is_empty() {
            let class_tools = deps.tools.clone();
            let run_tools = deps.tools.clone();
            let class_of = move |call: &ToolCall| class_tools.class_of(call);
            let run = move |call: ToolCall| {
                let tools = run_tools.clone();
                async move { tools.run(call).await }
            };

            let outcomes = deps
                .executor
                .execute(
                    pending.clone(),
                    class_of,
                    ctx.cancel.child_token(),
                    ctx.budget,
                    run,
                )
                .await;

            let observations: Vec<Observation> = pending
                .into_iter()
                .zip(outcomes)
                .map(|(call, outcome)| Observation {
                    call_id: call.id,
                    outcome,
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
