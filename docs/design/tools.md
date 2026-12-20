# 工具执行

本文规定工具执行层：执行器、工具集、前后台进程、输出落盘与失败语义。它覆盖单进程形态。多 worker 的 supervisor 与 runner 仍属预留。

相关合同见 [architecture](../architecture.md)、[API](../specs/API.md)。模型端口见 [model](model.md)。

## 1. 边界

用户已定：工具执行不设权限审查。路径、命令、写入范围全部开放。需要判断的事情交给模型。

| 层 | 负责 | 不负责 |
| --- | --- | --- |
| Turn 循环 | 决定跑哪些调用、冻结、写观察、顺序；向状态写入工具传递租约 | 工具语义、并发、IO、租约校验 |
| Executor | 配额、键互斥、时限、取消、结果归并、panic 归一 | 重试、路径策略、审批 |
| 工具集 | 参数校验、访问级别、进程采集、原子写、输出整形、幂等 | 调度、持久化、跨批决策 |
| JobManager | 后台进程、状态、输出分页、对账 | 前台调用、turn 取消树 |
| 模型 | 判断重跑、覆盖、命令风险、输出可信度 | 执行 | 

四条约束：

- 执行器不自动重试。它只返回 `retryable`。
- 运行时只保证执行不失控：时限、取消、进程树、panic 隔离、原子写、有界输出。
- 目录只是默认目录：相对路径基准与 `shell` 的 cwd。它不是权限边界。
- 工具数量最小。每个工具只做一件事。

## 2. 模块关系

```mermaid
graph TD
  T["Turn 循环"] --> E["Executor"]
  E --> TB["Toolbox / Registry"]
  TB --> SH["shell"]
  TB --> RF["read_file"]
  TB --> WF["write_file"]
  TB --> EF["edit_file"]
  TB --> GR["grep"]
  TB --> JO["job_output / job_cancel"]
  T -->|ToolCtx.lease| SK["load_skill / unload_skill"]
  SK --> ST["Store 会话事件"]
  SH --> CAP["进程采集 capture"]
  SH --> OUT["ToolCtx 输出通道（stdout/stderr 增量）"]
  SH --> JM["JobManager"]
  JO --> JM
  CAP --> ART["Artifacts（data/artifacts）"]
  CAP --> OUT
  JM --> JD["Job 目录（data/jobs）"]
  JM --> CAP
  CAP --> WIN["Job Object（Windows）"]
  OUT -.->|runtime 实时广播，不持久化| SSE["Host SSE / 实时事件"]
```

异常分支：

- `Toolbox.run` 遇到未知工具或模型不可见的工具返回 `not_found`，不进入进程层。
- `Registry::invoke` 遇到 `Off` 工具返回 `unavailable`。
- `capture` 超时或取消时杀进程树，保留已产生的输出。
- 前台 `capture` 只把实际写入输出日志的字节发送为实时增量；工具返回或批结束后不再发送，`tool.result` 是唯一终态。
- `JobManager` 并发满返回 `busy`，不创建 job 目录。
- Windows Job Object 创建失败时降级为显式杀树，不影响前台调用。
- `load_skill` / `unload_skill` 写会话日志时由 `Store` 校验 `ToolCtx.lease`；租约丢失或被接管时写入失败，随后观察写入也被拒绝，不落观察、不推进 step，未完成 turn 返回 `busy`。租约仅过期且未被接管时写入同样被拒，错误按 `Store` 上报。

## 3. 数据流

```mermaid
flowchart LR
  M["模型 tool_calls"] --> FZ["Turn 冻结"]
  FZ --> AT["Store.attempt（校验租约）"]
  AT --> EX["Executor"]
  EX --> TB["Toolbox.run"]
  TB --> FI["文件 / 搜索工具"]
  TB --> SH["shell 前台"]
  TB --> BG["shell background"]
  SH --> CP["capture 管道"]
  CP --> AR["artifact 文件"]
  CP --> TD["实时增量：stdout/stderr → 会话广播（不持久）"]
  CP --> OC["Outcome"]
  FI --> OC
  BG --> JM["JobManager"]
  JM --> JD["job 目录 + log"]
  JD --> JO["job_output"]
  JO --> OC
  OC --> OB["Store.append 观察（校验租约）"]
  OB --> NX["下一步模型"]
  AT -. 崩溃后 .-> UC["可能已开始：uncertain 观察，不自动重跑"]
  FZ -. 租约丢失/被接管 .-> REJ["Store 写拒绝；Turn 返回 Busy"]
```

## 4. 执行器

| 能力 | 行为 |
| --- | --- |
| 分类 | `Parallel`、`Heavy`、`Exclusive(key)`。类配额与全局 `in_flight` 同时生效。Skill 加载与卸载使用 `Exclusive("skill-session:<session>")`。 |
| 键互斥 | 同一键在任务内串行。键由工具给出；写文件用绝对路径，不解析 `..` 与符号链接。失效键条目定期清理。 |
| 时限 | 单调用 `call_timeout` 是工具自限时；执行器硬上限为 `call_timeout` 加固定清理宽限，让工具先杀树、排空并返回超时结果。批墙钟 `budget` 由 Turn 计算一个截止时刻，Executor 与 `ToolCtx.deadline` 共用；批墙钟是硬上限，到点未完成的调用记取消，不等待工具超时结果。工具拿 `deadline` 与 `call_timeout` 的较小值。 |
| 取消 | turn token → 子 token → 工具。等待类/全局配额与资源键锁也响应取消；取消后不再派发新调用，任务内取消分支优先于运行。进程类工具在超时或取消后杀树。 |
| 顺序 | 结果按下标回填，观察按模型给出的顺序写。 |
| panic | 对应位置记 `crash`，同批其他调用不受影响；批墙钟到点也不会把已记录的 `crash` 改写为取消。分类回调 panic 时不执行该调用，同样记 `crash`。 |
| 重试 | 不重试。可重试的错误码在观察里带 `(retryable)`，由模型决定是否原样重发。 |

单次调用超时由 Executor 持有唯一来源；Turn 从 `Executor::call_timeout()` 读取并填入 `ToolCtx.call_timeout`。`TurnCtx` 不携带第二份超时。

已知取舍：同键等待者占用全局 permit。默认 `in_flight = 512` 时概率低，不额外加每 turn 上限。出现饥饿再加。

## 5. 工具集

| 工具 | 类 | 行为 |
| --- | --- | --- |
| `shell` | Heavy | 平台 shell 命令串；前台返回 artifact 引用，后台返回 job 句柄 |
| `read_file` | Parallel | 行号、offset/limit、二进制检测；单页 48 KiB，返回 `next_line` |
| `write_file` | Exclusive(path) | 临时文件 + 原子替换；保留原权限位；父目录默认必须存在 |
| `edit_file` | Exclusive(path) | 精确匹配；多处匹配必须 `replace_all`；保留原权限位 |
| `grep` | Parallel | 正则、文件名通配、跳过 `.git` 与二进制；最多 100 条 |
| `job_output` | Parallel | 状态 + 分页输出，单次最多 48 KiB |
| `job_cancel` | Parallel | 杀掉 job 进程树 |
| `load_skill` | Exclusive(skill-session:session) | 按名字加载 Skill 正文快照并写会话激活事件 |
| `unload_skill` | Exclusive(skill-session:session) | 停用一个已激活的 Skill |
| `remember` | Parallel | 显式写入长期记忆；出处记录 turn/step/call |
| `forget` | Parallel | 按 id 删除长期记忆 |

后四个工具由 `agent-runtime::build_tools_with` 在配置了相应端口时注册，不在内置工具箱里无条件存在。

共享约定：

- 参数严格校验，未知参数直接失败。
- 路径接受绝对路径或相对默认目录的路径。不做检查。
- 文本按 UTF-8 lossy 处理。二进制返回 `invalid_args`。
- 错误码稳定：`invalid_args`、`not_found`、`io`、`timeout`、`cancelled`、`busy`、`crash`、`unavailable`、`uncertain`、`limit`。
- 工具名必须匹配 `^[A-Za-z0-9_-]{1,64}$`，且不能重名。`Registry::add` 拒绝非法名与重名。
- 工具通过 `ToolCtx.emit_output` / `ToolCtx.output_handle` 发送实时输出增量；句柄固定本次调用的 `session`、`turn`、`step` 与 `call_id`。前台 shell 的 stdout/stderr 共用这一通道，增量不持久化，最终结果仍以工具返回值为准。
- 调用身份由 `turn`、`step`、`call_id` 的规范编码与稳定摘要组成。文件名规范化遇到字符替换或长度截断时追加原标识摘要；已安全且不超长的名字保持不变，保证重复规范化不变，并避免字符替换或截断造成的身份碰撞。

自定义工具用 `standard_with_tools` 与内置工具一起注册。所有经过 `Registry` 的工具输出都在 128 KiB 内联上限之上落 artifact；观察里只保留引用与 4 KiB 预览。上限按 JSON 序列化后的字节算，换行与反斜杠会翻倍，所以给 48 KiB 的单页留了余量。`read_file` 的单页低于该上限，避免“读文件得到一个指向刚读内容的引用”。

### 工具访问

工具用 `Tool::access()` 声明对模型开放的程度，默认 `Model`。配置 `[tools]` 可按工具名覆盖为 `model`、`hidden` 或 `off`；覆盖在组装工具箱时生效，未知名字使启动失败。

| 访问级别 | 模型工具表 | 模型调用 | 非模型调用 |
| --- | --- | --- | --- |
| `Model` | 列出 | 执行 | 可调用 |
| `Hidden` | 不列出 | `not_found` | 可调用 |
| `Off` | 不列出 | `not_found` | `unavailable` |

- 模型通道是 `Toolbox` 端口：`specs()` 只列 `Model`，`run()` 只执行 `Model`。两者读同一份访问级别。
- 非模型通道是 `Registry::invoke()`：`Model` 与 `Hidden` 可调用。它不经过执行器的配额、时限与 panic 隔离；调用方提供 `ToolCtx`，并保证同一逻辑调用的 `idem_key` 唯一。
- `ToolCtx.lease` 是本次 turn 的会话租约。写会话状态的工具（`load_skill` / `unload_skill`）把租约交给 `Store`；`Store` 写前校验，失租时拒绝写入。
- 访问级别在组装时确定，运行期不再变化。改配置后重启生效。

## 6. 后台 job

### 6.1 所有权

job 属于 app 进程，不属于 turn。

- turn 结束，job 继续。
- turn 取消，job 不动。
- app 退出，job 结束。
- app 崩溃，Windows Job Object 关闭句柄，内核杀整棵树。

不跨进程存活。多 worker 需要跨 worker 存活时，再把 manager 上移到 launcher；job 目录格式不变。

### 6.2 进程与状态

```text
data/jobs/<id>/
  spec.json      # 命令、cwd、turn、session、call_id、ttl
  events.jsonl   # running → 终态
  log            # stdout + stderr，32 MiB 上限
  exit           # 退出码
  notified       # 模型已读到终态
```

状态：`running` → `succeeded | failed | timeout | cancelled | lost`。终态只写一次。启动对账把上次进程留下的非终态 job 标 `lost`。

### 6.3 生命周期

- 提交：同一幂等键（`turn`/`step`/`call_id` 的规范编码）只产生一个 job。已存在且运行中返回同一句柄。
- 并发：全局 16，每会话 8。满了返回 `busy`，不排队。
- 取消：`job_cancel` 取消 token，任务杀树并写 `cancelled`。
- TTL：默认 1 小时，可传 `ttl_s`，上限 8 小时。
- 退出：`shutdown` 取消全部 job，最多等 2 秒。

### 6.4 输出

- 完整输出写 `log`。超过 32 MiB 后继续排空但不写，末尾保留已写内容。
- `job_output` 按 offset/limit 分页，单次最多 48 KiB。终态返回退出码。
- artifact 与 job 目录保留 7 天。启动时清理一次，之后由 `StandardTools` 的周期任务每日清理。

### 6.5 回投

`job_output` 读到终态时写 `notified`。唤醒 turn 由后续 API 层实现：终态且未读时创建。当前没有 API，回投未接线。

## 7. 失败与兜底

| 情况 | 行为 |
| --- | --- |
| 参数非法 / 未知工具 | 错误观察，不执行 |
| 模型返回重复 `call_id` | 判协议错误，不执行；避免两个观察塌成一个 |
| 单调用超时 | 工具在 `call_timeout` 内杀树，返回部分输出与 `timeout`；超过清理宽限仍未返回时执行器中止并记 `Timeout` |
| 批墙钟耗尽 | 硬上限到点，未完成位置记取消；已完成并记录的观察保留；进程由 guard 清理 |
| turn 取消 | 等待配额/键锁的调用立即取消，不再派发排队调用；前台杀树；后台不继承 |
| 工具批数到上限 | 不冻结被拒的批次；让模型不带工具收尾，收尾调用失败、拿不到文字或结束语被截断时写系统提示，再终止 |
| 租约丢失 / 被接管 | Store 写路径按租约校验拒绝写入；不追加观察、不推进 step；未完成 turn 返回 `busy` |
| 回答被输出上限截断 | 协议把 `length` / `max_tokens` 归一为 `Truncated`；把截断原因回灌给模型，重写一版落在上限内的回答；候选仍截断时交付候选并记 `truncated`；候选为空、带工具调用或调用失败时交付原回答并记 `truncated` |
| 响应被供应商过滤 | 无论是否带文本，协议层返回 `Protocol`，不重试、不交付过滤文本 |
| 工具 panic | 记 `crash`，同批其他调用继续；即使批墙钟随后到点也保留 `crash` |
| 进程启动失败 | `io` 错误；命令不存在时由 shell 返回 |
| 进程挂起 | 超时或取消时由 Job Object / 进程组杀树；capture 在任何 await 之前建立 KillGuard |
| 输出过大 | 超过 128 KiB 的结果落 artifact；观察里只有引用与 4 KiB 预览 |
| 单批累计观察过大 | 累计含恢复时已落盘的观察；按原文与替换错误中较小的成本为剩余观察预留预算，放不下的观察改为 `limit` 错误；空间不足时用紧凑 `limit` 错误，提示缩小批次或分页读取；恢复时已占满预算的，剩余观察按最小成本写入 |
| `read_file` 大页 | 单页 48 KiB 上限，返回 `next_line`，不会二次落盘 |
| 崩溃后重跑 | 执行前写 `attempt`。恢复时这些调用只报“可能已开始”（`uncertain`），不自动重跑，由模型决定 |
| 部分写 | 临时文件 + 原子替换；失败不留半截 |
| 并发写同一文件 | `Exclusive(path)` 串行 |
| app 崩溃 | Windows Job Object 杀子进程树；POSIX 依赖正常退出，强杀可能残留 |
| 上次进程遗留 | 启动对账标 `lost` |
| 全局或会话并发满 | `busy`，由模型决定等待或改前台 |
| 模型调用不可见工具 | 按未知工具返回 `not_found` 观察 |
| 非模型调用 `Off` 工具 | 返回 `unavailable` |

## 8. 已知边界

- 无权限审查。这是用户决定。模型能读配置里的 key，也能改任何文件。
- Windows 是硬保证；POSIX 的强杀残留未解决，见 [risk-register](risk-register.md) 未处理风险。
- 唤醒 turn 未实现，等 API 层。`notified` 已写，生产端与消费端见第 10 节。
- 上下文装配、压缩与驱逐见 [context.md](context.md)。工具层仍只负责选择内联、引用与 4 KiB 预览。
- 上限是常量，未进配置 schema。API 落地时再迁入配置。
- 输出整形只在 `Registry` 上生效。自定义 `Toolbox` 实现要自己做同样的事。
- 前台进程的 `&` 后台子进程会在调用结束时随 Job Object 关闭被杀。需要后台请用 `background: true`。
- 没有 PTY 与交互式 stdin。需要输入的命令会读到 EOF。
- 动态注册表未实现。组装后不能增删工具；访问级别在组装时按配置确定。
- job 状态事件写失败被忽略。磁盘满时该 job 会一直显示 `running`，直到下次启动对账标 `lost`。
- Job Object 在 spawn 之后立即加入。子进程若在加入前的几毫秒内又拉起脱离进程组的守护进程，后者可能逃逸。概率低，未额外处理。
- Windows Job Object 创建或绑定失败时，drop 路径用同步 `taskkill` 兜底，可能短暂阻塞运行时线程。
- 旧版本的 `idem_key` 不带摘要后缀。升级后同一逻辑调用生成新键，不会命中旧 job 或 artifact 目录；旧 `job_id` 本身是安全短标识，仍可按原 id 查询。

## 9. 测试

- `agent/core/src/executor.rs`：配额、键互斥与清理、顺序、超时与清理宽限、取消（含等待配额与资源键）、过期 deadline、panic（含批墙钟）。
- `agent/core/src/turn.rs`：单批观察累计上限（含已落盘观察、替换错误预留与紧凑回退）。
- `agent/core/src/types.rs`：调用身份规范编码不因字段边界碰撞。
- `agent/store/src/jsonl.rs`：attempt 回放、推进清理、写路径租约 fencing、压缩 trigger 与超窗标记回放、`last_usage`。
- `agent/runtime/tests/turn.rs`：不确定恢复文案、工具批失租不落盘、跨恢复超窗重试守卫、收尾截断回退、shell 走完整 turn 与超时部分输出、自定义工具复用输出通道、批内排队调用取消、观察上限、隐藏工具对模型不可见。
- `agent/runtime/tests/sdk.rs`：多轮会话、插话、终态、阻塞恢复、shell 实时输出的顺序与归属、错误与取消/超时下的增量与 `tool.result`。
- `agent/tools/tests/tools.rs`：文件读写编辑、分页、原子写、权限位、前台 shell、grep、工具清单、注册校验、输出落盘、字节分页、工具访问级别与组装期覆盖。
- `agent/tools/tests/jobs.rs`：后台状态、幂等提交、全局与会话并发上限、取消、分页、对账、退出。
- `agent/tools/src/grep.rs`：扫描取消、截止与取消返回错误。
- `agent/tools/src/ids.rs`：标识规范化不碰撞与幂等。
- `agent/tools/src/process.rs`：输出采集、超时杀树、guard 建立失败清理。
- `agent/tools/src/winjob.rs`：Job Object 关闭杀树。

## 10. 后续阶段

| 阶段 | 内容 | 依赖 |
| --- | --- | --- |
| P1 | 唤醒生产端：终态写 `wake.json`，`pending_wakes` / `ack` | 无 |
| P1 | 唤醒消费端：会话循环、租约闸门、确定性 turn id | API |
| P1 | 会话级停止：按 session 取消全部 job | API |
| P1 | 执行事件：tool.start/end、耗时、字节、错误码 | API |
| P1 | 配置化：内联上限、TTL、并发、保留期进 `[tools]` | config schema |
| P2 | 动态注册表：可换入换出，支持 `list_changed` | 扩展 supervisor |
| P2 | 工具扩展：协议补 deadline、错误对象、取消 | agent-ext |
| P3 | POSIX 强杀兜底 | OS |
| P3 | 磁盘总配额 | 运维 |
| P3 | 结构化错误码进观察 | API |
| — | MCP 适配 | 不做 |
| — | 权限、沙箱、自动重试 | 不做 |
