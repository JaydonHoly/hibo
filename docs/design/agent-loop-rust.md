# Agent Loop Rust 实现

## 0. 前提

本文把并发设计落到 Rust 实现。批执行器、turn 循环与进程日志在 Rust 1.95、tokio 1.54 上编译并测试通过（41 个测试），代码在 [agent/core](../../agent/core/src/lib.rs)。job runner 部分给出骨架，未编译。

工具执行与后台 job 的当前实现见 [tools.md](tools.md)。本文的类型与代码片段是设计草案，签名以代码为准。

仓库同时使用两套工具链：Rust 后端与 Node Web 前端。目录与职责见 [architecture](../architecture.md) 与 [web 设计](web.md)。本文只覆盖 Rust 侧。

## 1. Workspace

```text
Cargo.toml                 # [workspace]
agent/
  core/                    # 类型、端口、批执行器、turn 循环；不依赖 IO
  store/                   # JSONL 事件日志：turn、租约
  tools/                   # 工具注册表、进程原语
  log/                     # 诊断日志：stderr + 按天轮转 JSON 文件
  runtime/                 # 组合根：组装端口、驱动 turn
  model/                   # 模型客户端：协议适配、SSE、重试
  jobs/                    # 预留：supervisor 与 runner 两个二进制
  scheduler/               # 预留：队列、准入、worker 循环
  api/                     # 预留：axum 服务 + 启动器
  ext/                     # 预留：扩展 supervisor
web/                       # 预留：Node BFF 与浏览器应用
```

依赖方向：`agent-core` 不依赖其他 crate。`store`、`tools`、`model` 依赖 `core`。`runtime`、`scheduler`、`jobs`、`api`、`ext` 依赖前述。`web/` 只通过 HTTP 合同访问 `agent-api`，不依赖任何 Rust crate。

主要依赖：

| crate | 用途 |
| --- | --- |
| tokio | 运行时、sync、time、process |
| tokio-util | `CancellationToken` |
| async-trait | `dyn Tool` 的动态派发 |
| serde / serde_json | 事件、消息与参数 |
| axum | HTTP 入口 |
| reqwest | 模型 HTTP；SSE 由 agent-model 解析 |
| tracing / metrics | span 与指标 |
| thiserror | 错误类型 |
| nix / windows-sys | 进程组与杀树 |

## 2. 核心类型

```rust
use serde_json::Value;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TurnId(pub uuid::Uuid);
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(pub uuid::Uuid);
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct StepNo(pub u32);
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CallId(pub String);

#[derive(Clone, PartialEq, Eq)]
pub struct IdemKey {
    pub turn: TurnId,
    pub step: StepNo,
    pub call: CallId,
}

#[derive(Clone)]
pub enum ExecClass {
    Parallel,
    Exclusive(String), // 资源键
    Heavy,
}

#[derive(Clone)]
pub enum Outcome {
    Ok(Value),
    Error(String),
    Timeout,
    Cancelled,
}

pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

pub struct JobHandle {
    pub job_id: uuid::Uuid,
    pub state: JobState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Timeout,
    Cancelled,
    Lost,
}
```

工具接口：

```rust
#[async_trait::async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;

    fn description(&self) -> &str;

    fn parameters(&self) -> Value;

    fn class(&self, args: &Value) -> ExecClass;

    async fn call(&self, args: &Value) -> Result<Value, String>;
}
```

`ToolSpec` 是模型可见的声明。后台、超时与 job TTL 等执行元数据在 jobs 阶段加入，暂不在端口里。

`async_trait` 有装箱开销。工具是 IO 密集型，可以忽略。Rust 的 async fn in trait 目前不能用于 `dyn Tool`。

## 3. 任务拓扑

| 单元 | 实体 | 上限 | 取消方式 |
| --- | --- | --- | --- |
| API | axum task | 连接数 | 进程信号 |
| 调度 | 每 worker 一个循环 | C 个 turn 槽 | 进程信号 |
| Turn | tokio task | 每 worker C | `CancellationToken` |
| Step | Turn 内顺序 await | 每 turn 1 | 继承 turn token |
| 前台 Tool | `JoinSet` task | 32 / 4 / in-flight | turn token 的子 token |
| 后台 Job | 独立 supervisor 进程 | 每 runner J | job 取消或 TTL |

两条硬限制：

- turn task 只做编排。阻塞工作交给 `spawn_blocking` 或独立进程。turn task 不许阻塞。
- 后台 job 不用 `tokio::spawn`。tokio task 随 worker 进程结束，没有持久状态，也没法从别的进程查询。

## 4. Turn 循环

```rust
// 示意：省略上下文装配、ModelRequest 构造、错误映射与 Executor 调度细节，完整实现见 turn.rs。
pub async fn run_turn(ctx: &TurnCtx, deps: &Deps) -> Result<(), TurnError> {
    let lease = deps
        .store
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
        loop {
            if ctx.cancel.is_cancelled() {
                return Err(TurnError::Cancelled);
            }
            let state = deps.store.load(&ctx.turn).await.map_err(TurnError::Store)?;
            if state.end.is_some() {
                return Ok(());
            }

            // 1. 每次按当前状态装配上下文。
            let messages =
                prepare_messages(ctx, deps, &state, &deps.tools.specs(), &lease).await?;

            // 2. 调模型；ModelError 经 model_failure 归一为 TurnError。
            let response = invoke_model(deps, request, estimate)
                .await
                .map_err(model_failure)?;

            // 3. 冻结本批，写入携带租约。恢复时不再调模型。
            deps.store
                .freeze(&lease, &ctx.turn, state.step, &response)
                .await
                .map_err(TurnError::Store)?;

            if response.tool_calls.is_empty() {
                deps.store
                    .end(&lease, &ctx.turn, end_reason(&response), &response.text)
                    .await
                    .map_err(TurnError::Store)?;
                return Ok(());
            }

            // 4. 执行前登记本批，经 Executor 批量执行；顺序与模型一致。
            let calls: Vec<String> = response.tool_calls.iter().map(|c| c.id.clone()).collect();
            deps.store
                .attempt(&lease, &ctx.turn, state.step, &calls)
                .await
                .map_err(TurnError::Store)?;
            // let outcomes = deps.executor.execute(runnable, class_of, cancel, budget, run).await;

            // 5. 写 observation 并推进 step；写入都校验租约。
            deps.store
                .append(&lease, &ctx.turn, state.step, &observations)
                .await
                .map_err(TurnError::Store)?;
            if !deps
                .store
                .advance(&lease, &ctx.turn, state.step, response.tool_calls.len())
                .await
                .map_err(TurnError::Store)?
            {
                return Err(TurnError::Incomplete);
            }
        }
    }
    .await;

    let mut lease_failure = heartbeat.stop().await;
    if lease_failure.is_none() && result.is_err() {
        if let Ok(LeaseState::Lost) = deps.store.lease_state(&lease).await {
            lease_failure = Some(LeaseFailure::Lost(
                "lease is gone or taken over".to_owned(),
            ));
        }
    }
    let released = deps.store.release(&lease).await;
    if let Some(failure) = lease_failure {
        if !matches!(result, Ok(())) {
            return match failure {
                LeaseFailure::Lost(reason) => Err(TurnError::Busy(format!(
                    "session lease was lost: {reason}"
                ))),
                LeaseFailure::Store(message) => Err(TurnError::Store(message)),
            };
        }
    }
    match (result, released) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(message)) => Err(TurnError::Store(message)),
        (Err(error), _) => Err(error),
    }
}
```

顺序约束：

1. 先冻结模型响应，再执行工具。否则恢复时会重新调模型，`call_id` 变化，幂等键失效。
2. 工具结果只写 `observation` 事件。`append` 按 `call_id` 去重并保持输入顺序，逐条写事件并 `sync_data`；整批不是原子事务，崩溃可留下已写前缀。恢复时已落盘的观察跳过；已 `attempt` 但未落盘结果的调用写 `uncertain` 观察；`advance` 仅在观察数等于本批调用数时写。
3. 每个 await 点都受 turn token 约束。
4. 调模型后、冻结前检查 `TurnCtx.max_steps`。到上限且响应要执行工具时，让模型在不带工具的情况下收尾，再写 `step_limit` 终止。收尾调用失败、拿不到文字或结束语被截断时写系统提示，用户总能拿到完整结束语。最终回答不占批数。
5. 终止只写一次。写入后重入直接返回，不再调模型，也不重复同一个失败；入口 `load` 看到终止标记即返回，不受取消令牌影响。文字回答被截断时，把截断原因回灌给模型重写一次；候选非空且不带工具调用时交付候选，候选仍截断时按 `truncated` 终止；候选为空、带工具调用或调用失败时交付原回答并按 `truncated` 终止。主调用超窗时同一 step 的压缩重试标记随 `Compaction` 事件持久化，恢复后不重复压缩。所有模型调用经统一包装记录 usage 与 `ContextMeter` 校准。
6. 除 turn 创建入口 `JsonlStore::seed` / `seed_parts` 外，所有状态写入都携带租约并在 Store 写锁与租约锁内校验 session、owner、token 与有效期；租约丢失或过期时写失败，Turn 不推进状态。工具通过 `ToolCtx.lease` 写入会话状态。响应结构校验只在 `agent-model` 协议入口执行。

`agent/core/src/turn.rs` 实现了这个循环。端口是 `Store`、`Model`、`Tool`。Turn 级集成测试覆盖：多步、观察顺序、错误即结果、取消、模型调用中取消、租约互斥、工具批失租拒绝写入、冻结重放、调用期间续租、租约丢失取消、跨恢复超窗重试守卫、收尾截断回退。模型端口通过 `ModelRequest` 携带 `turn_id`、`step`、`purpose`、最终系统提示词与 thinking 覆盖值；`turn_id` 用于诊断事件关联和可复现退避抖动，不进入供应商请求体。`TurnCtx.system_prompt` 是 runtime 解析后的最终系统提示词；`TurnCtx.thinking` 覆盖模型默认 thinking 级别，`None` 用配置默认值。响应结束原因由 `agent-model` 归一为 `ModelResponse.finish`；Turn 不再解析供应商原始字符串，也不重复校验响应结构。

## 5. 前台扇出

完整代码在 [agent/core](../../agent/core/src/lib.rs)。下面是早期设计草案的核心片段，省略了 `new`、`Limits` 与测试；当前实现（清理宽限、取消等待与键锁回收）见 [tools.md](tools.md) §4 与 `agent/core/src/executor.rs`。

```rust
pub struct Executor {
    parallel: Arc<Semaphore>,
    heavy: Arc<Semaphore>,
    in_flight: Arc<Semaphore>,
    keys: Arc<KeyedLock>,
    call_timeout: Duration,
}

pub struct KeyedLock {
    map: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
}

impl KeyedLock {
    pub fn get(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self.map.lock().unwrap();
        if let Some(existing) = map.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        map.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }
}

impl Executor {
    async fn permit(&self, class: &ExecClass) -> OwnedSemaphorePermit {
        let sem = match class {
            ExecClass::Parallel => &self.parallel,
            ExecClass::Heavy => &self.heavy,
            ExecClass::Exclusive(_) => &self.in_flight,
        };
        sem.clone().acquire_owned().await.expect("semaphore open")
    }

    pub async fn execute<F, Fut>(
        &self,
        calls: Vec<ToolCall>,
        class_of: impl Fn(&ToolCall) -> ExecClass,
        cancel: CancellationToken,
        budget: Duration,
        run: F,
    ) -> Vec<Outcome>
    where
        F: Fn(ToolCall) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = Result<Value, String>> + Send + 'static,
    {
        let deadline = Instant::now() + budget;
        let mut out: Vec<Option<Outcome>> = vec![None; calls.len()];
        let mut set: JoinSet<(usize, Outcome)> = JoinSet::new();

        let work = async {
            for (idx, call) in calls.into_iter().enumerate() {
                let class = class_of(&call);

                // 先拿许可再 spawn。许可即背压。
                let permit = match timeout_at(deadline, self.permit(&class)).await {
                    Ok(permit) => permit,
                    Err(_) => break,
                };

                let key = match &class {
                    ExecClass::Exclusive(key) => Some(self.keys.get(key)),
                    _ => None,
                };
                let run = run.clone();
                let token = cancel.clone();
                let call_timeout = self.call_timeout;

                set.spawn(async move {
                    let _permit = permit;
                    // 同一资源键在此串行。锁在任务内拿，不阻塞派发。
                    let _guard: Option<OwnedMutexGuard<()>> = match key {
                        Some(lock) => Some(lock.lock_owned().await),
                        None => None,
                    };

                    let outcome = tokio::select! {
                        _ = token.cancelled() => Outcome::Cancelled,
                        result = tokio::time::timeout(call_timeout, run(call)) => match result {
                            Ok(Ok(value)) => Outcome::Ok(value),
                            Ok(Err(message)) => Outcome::Error(message),
                            Err(_) => Outcome::Timeout,
                        },
                    };

                    (idx, outcome)
                });
            }

            while let Some(joined) = set.join_next().await {
                if let Ok((idx, outcome)) = joined {
                    out[idx] = Some(outcome);
                }
            }
        };

        if timeout_at(deadline, work).await.is_err() {
            cancel.cancel();
            set.shutdown().await;
        }

        out.into_iter()
            .map(|outcome| outcome.unwrap_or(Outcome::Cancelled))
            .collect()
    }
}
```

要点：

- `permit` 是 `OwnedSemaphorePermit`，移进任务。任务结束才释放。
- 资源键锁用 `Weak` 存表，键没人用就回收。锁不许在 spawn 前拿，否则批派发被长任务卡住。
- 结果按下标写 `out[idx]`。完成顺序不影响 observation 顺序。
- 批墙钟到点：取消子 token，`set.shutdown()` 收尾。未完成的位置补 `Cancelled`。
- 任务 panic 时 `join_next` 返回 `Err`，对应位置记 `crash`；批墙钟到点后仍保留。
- 阻塞工具在 `run` 内部用 `spawn_blocking`，或直接走进程。

已验证的测试：

| 测试 | 断言 |
| --- | --- |
| `results_follow_request_order` | 60/5/30 ms 完成顺序打乱，结果仍按请求下标 |
| `same_key_runs_serially` | 同键两个调用，峰值并发 = 1 |
| `different_keys_run_concurrently` | 不同键，峰值并发 = 2 |
| `parallel_class_respects_limit` | 上限 2，8 个调用，峰值 = 2 |
| `cancel_stops_in_flight_calls` | 50 ms 取消，10 s 调用 1 s 内返回 `Cancelled` |
| `batch_deadline_cancels_rest` | 80 ms 批墙钟，5 s 调用全部 `Cancelled` |
| `process_keeps_running_and_writes_log` | 子进程写日志，退出码 7 正确回传 |

## 6. 后台工具

> 当前实现见 [tools.md](tools.md)。单进程形态不启动 supervisor，也不建队列：后台 job 由 app 进程内的 JobManager 管理，只跨 turn 存活。本节描述支持跨 worker 存活的目标形态，当前未实现。

### 6.1 语义

后台是工具声明的能力，不是运行时猜的：

- 工具声明带后台能力时（jobs 阶段扩展 `ToolSpec`），模型可以传 `background: true`。
- 运行时校验。不支持就返回参数错误。
- 前台调用等结果；后台调用立即返回句柄。

适合后台：build、test、长命令、dev server、批量抓取。

v1 只允许进程类工具后台运行。提交时工具把参数渲染成 argv。supervisor 只认 argv，不认模型参数。

### 6.2 所有权

job 属于平台，不属于 turn，也不属于 worker：

- turn 结束，job 继续。
- worker 崩溃，job 继续。supervisor 是独立进程。
- 只有 job 取消、TTL 到期或平台停止才结束。

这就是不能用 `tokio::spawn` 的原因：task 随 worker 进程死，没有持久记录，跨进程也拿不到句柄。后台执行必须是**持久化记录 + 独立进程**。

### 6.3 状态机

```text
queued ──claim──> running ──exit 0──> succeeded
                     │    └──exit≠0──> failed
                     ├──TTL──────────> timeout
                     ├──job_cancel───> cancelled
                     └──supervisor 丢失──> lost
```

终态只写一次。重复完成写不覆盖。

### 6.4 存储

job 用一个目录表示。目录名由幂等键算出：

```text
jobs/<job_id>/
  spec.json      # tool、program、argv、cwd、ttl、turn、session、call_id
  events.jsonl   # queued → running → succeeded/failed/timeout/cancelled/lost
  log            # stdout 与 stderr
  exit           # 退出码，supervisor 写
```

`job_id` = `sanitize_id(idem_key)`：安全且不超长的标识原样保留，其他标识追加稳定摘要。同一幂等键映射同一目录。重试不会产生第二个 job。

状态是 `events.jsonl` 的回放结果。终态只追加一次。

### 6.5 提交

```rust
pub async fn submit(
    store: &dyn JobStore,
    call: &FrozenCall,
    spec: &ToolSpec,
) -> Result<JobHandle, StoreError> {
    let job = store.open_job(call.idem_key(), call, spec).await?; // 已存在则返回原目录
    store.enqueue_job(job.id).await?; // 写 queue/<job>.pending
    Ok(JobHandle { job_id: job.id, state: job.state })
}
```

返回给模型的 observation：

```json
{ "job_id": "8f2c…", "status": "queued", "ttl_s": 3600 }
```

循环不等待。下一步模型可以继续做别的事，或调用 `job_status` / `job_output`。

### 6.6 Supervisor

每个 job 一个 supervisor 进程。runner 只负责拉起 supervisor。

```rust
// agent-jobs/src/bin/supervisor.rs
#[tokio::main]
async fn main() -> Result<()> {
    let job = store.load_job(args.job_id).await?;
    store.mark_running(job.id, std::process::id()).await?;

    let log = File::create(&job.log_path)?;
    let mut cmd = Command::new(&job.program);
    cmd.args(&job.argv)
        .current_dir(&job.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .kill_on_drop(false);

    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);

    let mut child = cmd.spawn()?;
    let pid = child.id().expect("child has pid");
    store.mark_pid(job.id, pid).await?;

    let stop = tokio::select! {
        status = child.wait() => Stop::Exit(status?),
        _ = wait_for_cancel(job.id) => { kill_tree(pid); Stop::Cancelled }
        _ = sleep_until(job.expires_at) => { kill_tree(pid); Stop::Timeout }
    };

    finish_job(&store, &job, stop).await?;
    store.emit_job_event(&job.spec, job.id, stop).await?;
    Ok(())
}
```

要点：

- 新进程组，杀树用 `kill(-pid)` 或 `taskkill /T /F`。
- stdout/stderr 进文件。输出上限在写端控制，不让日志无限增长。
- supervisor 死掉时，子进程失去监管。runner 的 reconcile 会把它标成 `lost`。
- supervisor 写终态和事件。runner 不碰进程。

### 6.7 Runner 与崩溃

```rust
loop {
    let permit = pool.clone().acquire_owned().await?;
    let Some(job) = store.claim(&runner_id).await? else {
        drop(permit);
        tokio::time::sleep(RETRY).await;
        continue;
    };
    // 这里只负责拉起 supervisor 进程。进程不随这个 task 结束。
    tokio::spawn(async move {
        let _permit = permit;
        spawn_supervisor(job.id).await
    });
}
```

启动时对账：

| 情况 | 处理 |
| --- | --- |
| 终态已写 | 跳过 |
| supervisor 活着 | 重新挂接心跳 |
| supervisor 不在，子进程还在 | 先杀子树，再标 `lost`，发事件 |
| supervisor 不在，子进程也没了 | 标 `lost`，发事件 |

`lost` 是可恢复错误：模型看到 `lost`，决定重试。重试用同一 `idem_key`，不会产生第二个 job。

### 6.8 回投与唤醒

终态写进原 turn 的日志，作为一条 observation：

```json
{"type":"observation","step":0,"call_id":"c3","outcome":{"kind":"Ok","value":{"job":"…","state":"succeeded","exit_code":0,"summary":"…"}}}
```

两条路径：

1. **原 turn 未结束**。下一步回放时读到，进入上下文。
2. **原 turn 已结束**。新建 wake turn。第一个事件是 user，内容为 job 摘要。

wake turn 幂等：队列里用 `<session>.<job>.wake` 文件名。已存在就不重复排。

丢事件的两个窗口都有兜底：

- turn 结束仍有未领的事件：释放租约时检查，补排 wake turn。
- wake turn 重复入队：文件名去重。

### 6.9 取消与 TTL

| 动作 | 前台调用 | 后台 job |
| --- | --- | --- |
| turn 取消 | 子 token 取消，结果 `cancelled` | 不动 |
| `job_cancel(job_id)` | — | 杀进程树，`cancelled`，发事件 |
| 会话级停止 | 取消当前 turn | 该会话全部 job `cancelled` |
| TTL 到期 | 单工具 timeout | supervisor 杀树，`timeout`，发事件 |

后台 job 不进 turn 的取消树。这是有意的：用户取消一轮回答，不等于停掉正在跑的构建。

### 6.10 输出

- 日志写文件，按 job 分目录。
- 上限 32 MiB。超出后停写并追加截断标记。
- `job_output(job_id, offset, limit)` 返回一段和下一个偏移。单次响应有上限。
- 完成事件带最后 4 KiB 摘要与退出码。模型不必读全量日志。

### 6.11 上限

| 维度 | 示例值 | 作用 |
| --- | --- | --- |
| 每 runner 运行中 job | 16 | 保护机器 |
| 每会话活跃 job | 8 | 防单会话刷爆 |
| 单 job TTL | 1 h（server 类 8 h） | 兜底 |
| 日志 | 32 MiB | 磁盘 |
| 事件摘要 | 4 KiB | 上下文 |

## 7. 租约与检查点

存储是每 turn 一个 JSONL 文件。追加写，回放得到状态。

```text
turns/<turn>.jsonl
  {"type":"user","session":"s1","text":"…"}
  {"type":"frozen","step":0,"response":{…}}
  {"type":"attempt","step":0,"calls":["c1"]}
  {"type":"observation","step":0,"call_id":"c1","outcome":{"kind":"Ok","value":…}}
  {"type":"advance","step":0}
  {"type":"end","reason":"complete","text":"…"}
```

规则：

- 一行一个事件。写完 `sync_data`。
- 回放顺序 fold。同一 `call_id` 只记一次。
- `append` 要求 step 是当前 step；按 `call_id` 去重并保持输入顺序。每条观察单独持久化，不是整批事务。
- `advance` 要求 step 是当前 step；step 不匹配返回错误。观察数不等于本批调用数时返回 `Ok(false)` 不写。成功后推进 step，清空 frozen / attempts / done / overflow_retried_step。
- `load` 不需要租约。缺失、空文件或损坏行 fail-closed 返回错误，不跳过损坏行；`session_view` 需要加载的损坏 turn 会让它失败。
- `end` 先写会话日志 `turn_ended` 索引，再写 turn `end` 标记；重入幂等，保留首次原因与文字。结束语只给用户看，不追加为对话消息。
- `session_view` 只返回会话日志已结束且 turn 日志已有 `end` 的轮次；消息按 turn 的压缩视图返回。
- `frozen` 行先于任何工具副作用。
- 文件名只允许字母、数字、`-`、`_`、`.`。禁止 `..`。

租约是 `leases/<session>.lease`，同目录的 `<session>.lock` 用于跨实例串行化：

```json
{"owner":"w1","token":"<opaque>","expires_at":1765000000000}
```

- 获取、续租、释放、状态查询和写路径校验在同一会话的锁内执行。
- 租约文件先完整写入临时文件并同步，再 rename 覆盖；损坏或空的租约文件按不存在处理。
- 缺少 token 的旧格式文件按空 token 解析；未过期时仍阻止再次获取，过期后可替换。
- 未过期的租约拒绝再次获取；过期后原子重写为新租约。每次获取生成新的 token。
- 续租要求 owner 与 token 匹配且未过期；已过期租约不能续租。
- 释放时比对 owner 与 token；不匹配不删，旧 token 不影响新持有者。

崩溃恢复：租约过期后另一个 worker 接管。回放日志，跳过已有 observation 的 `call_id`。

## 8. 队列与准入

队列是目录。抢占是 `rename`。

```text
queue/<vf>-<turn>.pending  →  queue/<turn>.claimed.<worker>
```

- 入队：写 pending 文件。内容含 tenant、cost、turn。
- 抢占：按文件名排序（`vf` 前缀），`rename` 到 claimed。`rename` 原子，同一个文件只有一个 worker 能拿到。
- 完成或失败：删除 claimed 文件。
- 崩溃：claimed 文件带 worker 与时间。超时后重新入队。

`vf` 按租户累加，存 `tenants/<tenant>.json`：

```text
vf = max(vf, now) + cost / weight
```

租户文件小，更新加文件锁。租户多时按租户分片；v1 够用。

准入在 API 层算好 `cost`（按消息长度估算），配额不够直接 503。

## 9. 取消

```text
turn token
  ├─ model stream（select! 中 drop）
  ├─ step 子 token
  │    └─ 前台 tool token
  └─ 后台 job：不继承
```

规则：

- 每个 await 点检查 token。长计算放 `spawn_blocking` 或进程。
- 模型流取消时直接 drop 连接。
- 前台工具取消：`select!` 返回 `Cancelled`，不 panic。
- 取消后仍要等任务结束再释放租约。给一个 grace，超时强杀并标记。

## 10. 观测

必带字段：`turn_id`、`session_id`、`step`、`call_id`、`job_id`、`tenant`。

| 指标 | 类型 | 用途 |
| --- | --- | --- |
| `queue_depth` | gauge | 背压 |
| `turn_inflight` | gauge | 槽位 |
| `tool_inflight{class}` | gauge | 池占用 |
| `permit_wait_seconds` | histogram | 限流是否过紧 |
| `job_running` | gauge | 后台负载 |
| `lease_conflict_total` | counter | 重复调度 |
| `job_lost_total` | counter | supervisor 稳定性 |
| `wake_turn_total` | counter | 后台回投 |

## 11. 测试

单元：批执行器 7 个 + JSONL 存储 4 个 + 工具 3 个；集成：Turn 循环 7 个。共 21 个，`cargo test --workspace`。

集成：

- 租约过期：worker 崩溃后第二个 worker 接管，不重复写 observation。
- 冻结重放：kill worker 在工具执行中，恢复后不重跑已完成的 `call_id`。
- 后台：提交 → supervisor 退出 → 事件 → 空闲会话 wake turn。
- 重复提交：同一 `idem_key` 只产生一个 job。
- 取消：turn 取消杀前台，不杀后台；`job_cancel` 杀后台。

压测：1000 个会话、每批 100 个调用。断言波数 ≈ ceil(100/32)，p99 排队时间在阈值内。

## 12. 落地顺序

1. `agent-core` 类型与批执行器，跑通 7 个测试。
2. `agent-store` 表、租约、冻结与检查点。
3. `agent-worker` 队列、准入、turn 循环。
4. `agent-model` 流式调用与重试。
5. `agent-jobs` 提交、supervisor、runner、回投。
6. `agent-api` 与遥测。

每步的验收：上一步的测试全绿，且崩溃恢复用例通过。















