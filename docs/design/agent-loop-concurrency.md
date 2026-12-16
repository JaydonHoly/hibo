# Agent Loop 并发设计

## 适用范围

本文定义 Agent Loop 的并发行为：

- 多个会话并行推进。
- 单轮内多个工具调用并行执行。
- 过载时拒绝，不无限缓冲。
- worker 崩溃后从检查点恢复。

循环本体见 [agent-loop.svg](../diagrams/agent-loop.svg)。本文不定义部署拓扑、计费与模型训练。图中的数值是示例配置。

## 并发单元

| 单元 | 并发度 | 串行约束 | 状态所有者 |
| --- | --- | --- | --- |
| 请求 | 多 | 无 | 接入层 |
| 会话 | 多 | 每会话至多 1 个活跃 turn | 会话存储（租约） |
| Turn | N × C | 租约内单 writer | Worker |
| Step | 每 turn 1 次 | 等待上一 step 的 observation | Worker |
| Tool call | 每 step K 个 | 同一资源键串行 | 工具运行时 |
| 后台 job | 每 runner J 个 | 由 job 入口取消，不随 turn 结束 | Job Runner（独立进程） |
| 模型请求 | 多 | 供应商配额 | 模型网关 |

N 是 worker 实例数。C 是每实例的 turn 槽位数。

## 请求级并发

图 1：模块关系与并发单元。

![高并发 Agent Loop 架构](../diagrams/agent-loop-concurrency.png)

1. 接入层校验身份与 turn_id。turn_id 是幂等键。
2. 准入按租户配额、优先级与预算放行或拒绝。放行的 turn 进入有界队列。
3. 调度器只在 worker 有空槽时取任务。队列按租户加权公平。
4. worker 取到 turn 后持有会话租约。租约有效期内，它是该会话 transcript 的唯一写者。
5. 同一会话的第二个 turn 留在队列。它不抢占，也不并行。
6. 每一步结束写检查点。worker 崩溃后租约超时，其他 worker 接管。
7. worker 内的 turn 是异步任务。等待模型流或工具结果时不占线程。C 是在飞 turn 数，不是线程数。

过载处理：

- 队列满：返回 429 或 503，带 Retry-After。
- 槽位满：turn 留队。不抢占。
- 供应商 429：按退避重试。不放大并发。

## 单轮工具并发

图 2：一个 step 内的数据流。

![单轮工具 fan-out / fan-in](../diagrams/agent-loop-tool-fanout.png)

执行类由工具清单声明。模型只产出 tool_use，不选择执行类。

| 类 | 例子 | 每类上限 | 全局上限 | 串行键 |
| --- | --- | --- | --- | --- |
| 并行 I/O | 搜索、HTTP、读文件 | 32 | 三类共享 `in_flight` | 无 |
| 独占 | 写文件、git、同一 workspace | 每键 1 | 三类共享 `in_flight` | 资源 id |
| 重任务 | build、test、browser | 4 | 三类共享 `in_flight` | 无 |

当前实现把三类配额放在进程内共享池：`parallel` 与 `heavy` 是每类上限，`in_flight` 是三类合计的全局上限。按 turn 的配额在调度器落地时复核。

扇入规则：

- 结果按 call_id 收集。
- observation 顺序等于模型给出的顺序。完成顺序不影响结果。
- 单个失败写错误观察，循环继续。
- 单工具超时写超时观察，循环继续。
- 单批墙钟到期时，未完成的调用记 cancelled，循环继续。
- 超过上限的调用排队，按到达顺序执行。不丢弃。

## 后台工具

长任务不占 turn 槽位：

- 工具声明支持后台。模型传 `background: true`。
- 提交立即返回 `job_id`。job 属于平台，不属于 turn 或 worker。
- 每个 job 一个 supervisor 进程。独立进程组，日志落文件。
- 终态写事件。会话在跑就下一步读走；会话空闲就排一个 wake turn。
- turn 取消不杀后台 job。job 由自身取消入口、会话级停止或 TTL 结束。

实现见 [Rust 实现](agent-loop-rust.md#6-后台工具)。

## 崩溃、重试与取消

- 身份：tool_call 的幂等键 = turn_id + step_index + call_id。执行前冻结。重试复用同一身份。
- Step 落盘：模型响应完整落盘后冻结本批 tool_use。恢复时复用落盘批次，不再调模型。
- 检查点：`append` 按 call_id 逐条写 observation 并 `sync_data`，不是整批事务。`advance` 在观察数等于本批调用数时推进 step。恢复时按 call_id 跳过已有观察的调用；已 `attempt` 但无观察的调用写 `uncertain` 观察。
- 租约：TTL 加心跳，按 TTL/3 续租。续租失败立即取消 turn；丢失或被接管按 busy 上报，仅过期未接管或存储错误按 `Store` 错误上报。租约过期后，其他 worker 可接管；过期租约不能续租。Store 的每次状态写入都在写锁与租约锁内校验 session、owner、token 与有效期；失租后的写入被拒绝，不推进状态。
- 取消：turn 级取消令牌广播到所有前台工具。等全部前台子任务结束后释放租约。turn 取消后循环终止。后台 job 不受影响。
- 重试：模型调用有上限与退避。工具不自动重试副作用类调用。由模型决定是否再调。

## 不变量

1. 一个会话同时只有一个活跃 turn。
2. 一个会话的 transcript 同时只有一个写者。Store 写路径在写锁与租约锁内校验租约，失租写入被拒绝。
3. 工具身份在执行前冻结。重试不换身份。
4. observation 顺序与模型给出的顺序一致。
5. 每个并发原语都有上限。不存在无界队列。
6. 取消传播到该 turn 的全部前台子任务。子任务结束后释放租约。后台 job 由 job 取消入口或 TTL 结束。
7. 批内调用的执行顺序不保证。有先后依赖的调用拆到下一个 step。

## 容量

- Turn 吞吐 ≈ N × C ÷ T_turn。
- 单批工具耗时 ≈ ⌈K ÷ 类上限⌉ × p95。不是 K × p95。
- 背压点：队列深度、worker 槽位、供应商配额、工具池。

示例：40 个 worker，每实例 64 槽 → 2560 个并发 turn。平均 30 s/turn → 约 85 turn/s。

## 落地顺序

1. 无状态 worker、有界队列、会话租约。
2. 工具清单声明执行类、三类执行池、扇入顺序。
3. 结果检查点与恢复。
4. 遥测与配额。

