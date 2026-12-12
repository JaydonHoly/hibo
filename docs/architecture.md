# 架构

本文件规定模块归属、依赖方向和状态所有权。改动代码前先在这里找到目标域。

## 1. 范围

本仓库实现 agent 运行时。当前已实现领域内核、JSONL 存储、工具注册与组合根。模型客户端、调度、API 与页面是后续层，目录已预留。

## 2. 分层

| crate | 职责 | 允许依赖 | 现状 |
| --- | --- | --- | --- |
| `agent-core` | 类型、端口、批量执行器、Turn 循环 | 无包内依赖 | 已实现 |
| `agent-log` | 诊断日志：stderr + 按天轮转的 JSON 文件 | 无 | 已实现 |
| `agent-store` | Turn 事件日志、租约、回放 | `agent-core` | 已实现 |
| `agent-tools` | 工具注册表、进程原语 | `agent-core` | 已实现 |
| `agent-runtime` | 组合根：组装端口，驱动 Turn | `agent-core`、`agent-store`、`agent-tools`、`agent-log` | 已实现 |
| `agent-model` | provider 客户端、SSE、重试 | `agent-core` | 预留 |
| `agent-scheduler` | 队列、准入、worker 循环 | `agent-core`、`agent-store` | 预留 |
| `agent-jobs` | 后台 job supervisor 与 runner | `agent-core`、`agent-store`、`agent-tools` | 预留 |
| `agent-api` | HTTP/SSE 入口 | `agent-runtime`、`agent-scheduler` | 预留 |
| `web/` | 页面 | 只走 `agent-api` | 预留 |

依赖规则：

- 依赖方向只指向 `agent-core`。`core` 不依赖任何包内 crate。
- `agent-core` 不做 I/O。它不认识文件、进程、HTTP。
- `agent-log` 是叶子。它只写诊断记录，不读状态，不参与恢复。
- 端口在 `agent-core` 定义，实现在外层。新增实现放对应的外层 crate。
- 调用方不绕过 `agent-runtime` 直接写存储。写入路径只有一条。
- 前端不读存储，不调模型。它只调 `agent-api`。

## 3. 目录

```text
Cargo.toml                 # [workspace]
config.example.toml        # 配置模板，首次启动写入 <home>/config.toml
agent/
  core/src/
    types.rs               # ExecClass、Outcome、ToolCall、Message、TurnState
    ports.rs               # Model、Store、Tool、Toolbox
    executor.rs            # 三档配额 + 资源键互斥 + 有序扇入
    turn.rs                # Deps、TurnCtx、run_turn
  log/src/
    lib.rs                 # 诊断日志：stderr + 按天轮转 JSON 文件
  store/src/
    jsonl.rs               # 事件行、回放、租约文件
  tools/src/
    lib.rs                 # Registry 实现 Toolbox
    process.rs             # spawn_logged：子进程与日志文件
  runtime/src/
    config.rs              # 配置定位、加载、校验
    lib.rs                 # Runtime：组装并驱动
    main.rs                # agent-config：校验与打印配置
  runtime/tests/
    config.rs              # 配置加载与校验测试
    turn.rs                # turn 级集成测试
docs/
  architecture.md
  design/
  diagrams/
```

目录不重复 crate 前缀。包名保留 `agent-core`、`agent-log`、`agent-store`、`agent-tools`、`agent-runtime`：

- `core` 是 Rust 内建 crate 名称，不能用作包名。
- 包名带上限定，`use agent_core::...` 在调用方不会和标准库混淆。

### 运行时目录

默认根是 `~/.hip`。解析顺序：`--home` > `HIP_HOME` > `~/.hip`。

```text
~/.hip/
  config.toml      # 0600，含明文 api key
  data/
    turns/
    leases/
  logs/
    agent.log        # 当日日志，JSON 行
    agent.log.<日期> # 轮转，保留 7 天
  prompts/         # 可选，覆盖内置 prompt
```

`config.toml` 首次启动由模板生成。`storage.root` 相对 home 解析，缺省 `<home>/data`。仓库只保留 `config.example.toml`，不保留真实配置。

## 4. 模块关系

```mermaid
graph TD
  web["web（预留）"] --> api["agent-api（预留）"]
  api --> runtime["agent-runtime"]
  api --> scheduler["agent-scheduler（预留）"]
  runtime --> core["agent-core"]
  runtime --> store["agent-store"]
  runtime --> tools["agent-tools"]
  runtime --> log["agent-log"]
  scheduler --> store
  scheduler --> core
  model["agent-model（预留）"] --> core
  jobs["agent-jobs（预留）"] --> store
  jobs --> tools
  store --> core
  tools --> core
  core --> ports["端口：Model / Store / Tool / Toolbox"]
```

异常分支：`agent-api` 在准入拒绝时返回 429 或 503，不进入 `runtime`。`agent-scheduler` 在队列满时拒绝，不写存储。

## 5. 数据流向

```mermaid
flowchart LR
  U["用户输入"] --> R["Runtime.run_turn"]
  R --> ACQ["Store.acquire 租约"]
  ACQ -->|租约被占| BUSY["TurnError::Busy"]
  ACQ --> LOAD["Store.load 回放"]
  LOAD --> MODEL["Model.complete"]
  MODEL -->|供应商错误| MERR["TurnError::Model"]
  MODEL --> FREEZE["Store.freeze 冻结响应"]
  FREEZE --> EXEC["Executor 批量执行"]
  EXEC --> TOOL["Toolbox.run"]
  TOOL --> APPEND["Store.append 写观察"]
  APPEND --> ADV["Store.advance 推进步"]
  ADV -->|批未齐| INC["TurnError::Incomplete（可恢复）"]
  ADV --> LOAD
  MODEL -->|无 tool_calls| FIN["Store.finish 最终回答"]
  R -.取消.-> REL["Store.release 释放租约"]
  BUSY -.-> REL
  MERR -.-> REL
  INC -.-> REL
  FIN -.-> REL
```

## 6. 状态所有权

| 状态 | 所有者 | 访问方式 |
| --- | --- | --- |
| 对话记录、冻结步、完成标记 | `agent-store` | `Store` 端口；只追加，回放得到状态 |
| 会话租约 | `agent-store` | `Store::acquire` / `release` |
| 进程内并发配额与资源键 | `agent-core::Executor` | 每次 `execute` 调用时构造 |
| 工具注册表 | `agent-tools` | `Toolbox` 端口；启动时组装，之后只读 |
| 端口实例 | `agent-runtime` | 构造 `Runtime` 后只读 |
| 进程诊断日志 | `agent-log` | 只追加，按天轮转；不参与恢复 |

`Executor` 的状态不持久化。进程退出后由租约和事件日志恢复。

## 7. 扩展点

新增一层时先改本文件，再写代码。

- **模型客户端**：`agent-model` 实现 `Model`。负责流式累积、重试、配额。`core` 不感知协议。
- **调度**：`agent-scheduler` 读取队列，按会话拿租约，调 `Runtime::run_turn`。它不实现第二套循环。
- **后台任务**：`agent-jobs` 用 `agent-tools::spawn_logged` 拉起 supervisor。结果写回 Turn 事件。
- **API**：`agent-api` 只做协议转换、准入和取消。业务规则留在 `core` 与 `runtime`。
- **页面**：`web/` 只消费 `agent-api` 的事件流。它不持有会话状态。

## 8. 验证

```sh
cargo test --workspace
cargo run -p agent-runtime --example run_loop
cargo run -p agent-runtime --bin agent-config -- validate
```

测试分布：`agent-core` 执行器、`agent-store` 回放与租约、`agent-tools` 注册与进程日志、`agent-runtime` Turn 集成。测试不依赖仓库内的固定路径，临时目录在系统临时根下每次新建。



