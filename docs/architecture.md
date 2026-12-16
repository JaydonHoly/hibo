# 架构

本文件规定模块归属、依赖方向和状态所有权。改动代码前先在这里找到目标域。

## 1. 范围

本仓库实现 agent 运行时与本地 Web 前端。Rust 提供 agent 服务，Node BFF 提供页面与代理，浏览器负责渲染。

已实现：领域内核、JSONL 存储（turn 与会话日志）、工具执行（文件、搜索、前台与后台 shell）、组合根、配置、诊断日志、模型客户端、上下文预算与压缩、长期记忆、Skill 目录、附件接入。

预留：扩展 supervisor、HTTP/SSE 服务、Web 前端、多 worker 调度与跨 worker job supervisor。

## 2. 分层

| crate / 目录 | 职责 | 允许依赖 | 现状 |
| --- | --- | --- | --- |
| `agent-core` | 类型、端口、批量执行器、Turn 循环、上下文预算与压缩规划 | 无包内依赖 | 已实现 |
| `agent-log` | 诊断日志：stderr + 按天轮转的 JSON 文件 | 无 | 已实现 |
| `agent-store` | Turn 事件日志、会话日志、压缩与摘要事件、租约、回放 | `agent-core` | 已实现 |
| `agent-tools` | 工具集、进程采集、artifact、后台 job manager | `agent-core` | 已实现 |
| `agent-media` | 附件接入、原件 artifact、按模型能力生成规范化表示 | `agent-core` | 已实现 |
| `agent-memory` | 长期记忆、关键词检索、TTL 与冲突取代、记忆工具 | `agent-core` | 已实现 |
| `agent-skills` | Skill 目录扫描、正文快照、加载与卸载工具 | `agent-core` | 已实现 |
| `agent-runtime` | 组合根：解析配置、组装端口，驱动 Turn | `agent-core`、`agent-store`、`agent-tools`、`agent-model`、`agent-media`、`agent-memory`、`agent-skills`、`agent-log` | 已实现 |
| `agent-model` | 端点客户端配置、协议映射、SSE、重试、错误脱敏与分类、结束原因归一化、结构化诊断事件 | `agent-core` | 已实现 |
| `agent-ext` | 工具扩展 supervisor、清单、stdio 协议 | `agent-core`、`agent-tools` | 预留 |
| `agent-api` | HTTP/SSE 服务、启动器、进程监管 | `agent-runtime`、`agent-model`、`agent-ext`、`agent-log` | 预留 |
| `agent-scheduler` | 队列、准入、worker 循环 | `agent-core`、`agent-store` | 预留 |
| `agent-jobs` | 多 worker job supervisor 与 runner。单进程 job 已由 `agent-tools` 实现 | `agent-core`、`agent-store`、`agent-tools` | 预留 |
| `web/server` | BFF：静态资源、代理、SSE 转发、UI 扩展 | 只依赖 HTTP 合同，不依赖 Rust crate | 预留 |
| `web/app` | 浏览器应用（Vite + React + TS） | 只依赖 BFF 的同源接口 | 预留 |

依赖规则：

- 依赖方向只指向 `agent-core`。`core` 不依赖任何包内 crate。
- `agent-core` 不做 I/O。它不认识文件、进程、HTTP。
- `agent-log` 是叶子。它只写诊断记录，不读状态，不参与恢复。
- 端口在 `agent-core` 定义，实现在外层。新增实现放对应的外层 crate。
- 调用方不绕过 `agent-runtime` 直接写存储。写入路径只有一条。
- `Store` 写方法接收调用方租约；`JsonlStore` 的 `seed` / `seed_parts` 创建入口除外。实现在写入前校验 session、owner、token 与有效期，租约不符时不写状态。
- 前端只调 `agent-api`，且必须经过 BFF。浏览器不直连 Rust，不持有 token。
- BFF 不持有领域状态，不读 `data/`，不调模型。它只做协议转换与 UI 组合。
- 配置只由 Rust 解析。Node 接收解析后的环境变量，不直接读 `config.toml`。合同见 [config.md](specs/config.md)。

## 3. 目录

```text
Cargo.toml                 # [workspace]
config.example.toml        # 配置模板，首次启动写入 <home>/config.toml
agent/
  core/src/
    types.rs               # ContentPart、Message、TurnState、ContextLimits、SessionView
    context.rs             # token 估算、前缀装配与降级、压缩切点、摘要与默认提示词
    session.rs             # 入口会话维护与摘要生成（摘要调用也用于 turn 内压缩）
    model_call.rs          # 统一模型调用包装：usage 计量与 context.usage 日志
    ports.rs               # ModelRequest、Model、Store、Memory、SkillCatalog、Tool、Toolbox
    executor.rs            # 三档配额 + 资源键互斥 + 有序扇入
    turn.rs                # Deps、TurnCtx、run_turn
  log/src/
    lib.rs                 # 诊断日志：stderr + 按天轮转 JSON 文件
  store/src/
    jsonl.rs               # turn / session 事件行、压缩、摘要、Skill 激活、租约
  media/src/
    lib.rs                 # 附件存储、base64 图像/音频、文本抽取、不支持标记
  memory/src/
    lib.rs                 # JSONL 记忆事件、检索、TTL、冲突取代、remember/forget
  skills/src/
    lib.rs                 # SKILL.md 扫描与解析、目录文本、load/unload 工具
  tools/src/
    lib.rs                 # Registry 实现 Toolbox；标准工具箱组装
    args.rs                # 参数读取与严格校验
    artifacts.rs           # 工具输出落盘与 7 天清理
    files.rs               # read_file / write_file / edit_file
    grep.rs                # grep
    process.rs             # 进程启动、输出采集、杀树
    shell.rs               # shell 与 job 控制工具
    jobs.rs                # 后台 job manager 与状态
    winjob.rs              # Windows Job Object
  tools/tests/
    tools.rs               # 文件、搜索、前台 shell、artifact
    jobs.rs                # 后台 job 状态、取消、对账
  runtime/src/
    config.rs              # 配置定位、加载、归一化、校验、隐私；ModelEntryConfig 拥有 TOML 与上下文/媒体字段
    lib.rs                 # Runtime：组装并驱动；公开模型调用边界类型
    main.rs                # agent-config：校验与打印配置
  runtime/tests/
    config.rs              # 配置加载与校验测试
    cli.rs                 # agent-config 端到端测试
    turn.rs                # turn 级集成测试
  model/src/
    lib.rs                 # Client：Model 端口实现、请求准备、重试、取消、日志
    settings.rs            # ClientSettings、端点校验、thinking plan 解析
    error.rs               # 供应商错误文本脱敏、截断与分类
    protocol.rs            # 请求准备、协议派发、共享工具调用/usage/标记映射
    protocol/openai.rs     # OpenAI Chat Completions
    protocol/anthropic.rs  # Anthropic Messages
    sse.rs                 # SSE 帧解析
    retry.rs               # 退避预算
  model/tests/
    model.rs               # 两协议、重试、超时、取消
  ext/                     # 预留：扩展 supervisor
  api/                     # 预留：axum 服务 + hi-agent 启动器
web/
  server/                  # 预留：Fastify BFF
  app/                     # 预留：Vite + React
  extensions/              # UI 扩展
docs/
  architecture.md
  specs/
    API.md                 # HTTP/SSE 合同
    config.md              # 配置 schema、错误码、隐私合同
    logging.md             # 日志合同
  design/
    web.md                 # 双服务拓扑、进程模型、端口、配置
    extensions.md          # 工具扩展与 UI 扩展
    tools.md               # 工具执行、后台 job、失败与兜底
    risk-register.md       # 风险、方案与验收
  diagrams/
```

目录不重复 crate 前缀。包名保留 `agent-` 前缀：`core` 是 Rust 内建 crate 名称，不能用作包名；带限定后调用方不会与标准库混淆。

### 运行时目录

默认根是 `~/.hip`。解析顺序：`--home` > `HIP_HOME` > `~/.hip`。

```text
~/.hip/
  config.toml      # 0600，含明文 api key
  data/
    turns/
    sessions/
    memory/
    attachments/
    leases/
  logs/
    agent.log        # Rust，当日日志，JSON 行
    agent.log.<日期> # 轮转，保留 7 天
    web.log          # Node，JSON 行，按天轮转
  run/
    api.json         # 0600，{pid, port, token}，启动器写
    agent.lock       # 单实例排他锁
  extensions/
    <id>/extension.toml
  prompts/         # 预留：覆盖内置 prompt
```

新建 home 在 Unix 上设为 `0700`。`config.toml` 首次启动由模板生成。`storage.root` 相对 home 解析，缺省 `<home>/data`。仓库只保留 `config.example.toml`，不保留真实配置。配置合同见 [config.md](specs/config.md)。

## 4. 模块关系

```mermaid
graph TD
  B["浏览器 web/app"] --> N["Node BFF web/server"]
  N -->|HTTP + SSE，Bearer| A["agent-api"]
  L["启动器 hi-agent"] -->|子进程| N
  L -->|同进程| A
  A --> R["agent-runtime"]
  A --> X["agent-ext"]
  A --> LG["agent-log"]
  R -->|"TurnCtx.system_prompt"| C["agent-core"]
  R --> S["agent-store"]
  R --> T["agent-tools"]
  R -->|"ClientSettings"| M["agent-model"]
  R --> MED["agent-media"]
  R --> MEM["agent-memory"]
  R --> SK["agent-skills"]
  M --> C
  X --> T
  X --> E["工具扩展进程"]
  N --> U["UI 扩展"]
  Q["agent-scheduler（预留）"] --> S
  J["agent-jobs（预留：多 worker supervisor）"] --> T
  S --> C
  T --> C
  MED --> C
  MEM --> C
  SK --> C
  T --> D["data/artifacts + data/jobs"]
  S --> SD["data/turns + data/sessions"]
  MEM --> MD["data/memory"]
  MED --> AD["data/attachments"]
  T --> W["Windows Job Object"]
  C --> P["端口：ModelRequest / Model / Store / Memory / SkillCatalog / Tool / Toolbox"]
```

异常分支：

- `agent-api` 在会话忙时返回 409，不进入 runtime。
- `agent-scheduler` 在队列满时拒绝，不写存储。
- 扩展进程崩溃只让该扩展的工具返回可重试错误。
- Node 崩溃由启动器重启，Rust 与 turn 不受影响。

## 5. 数据流向

### 5.1 请求与事件

```mermaid
flowchart LR
  U["用户输入"] --> B["浏览器"]
  B -->|POST /api/...| N["Node BFF"]
  N -->|POST /v1/...| A["agent-api"]
  A --> R["Runtime.run_turn"]
  R -->|事件| A
  A -->|SSE| N
  N -->|SSE 透传| B
  B -.断线重连 Last-Event-ID.-> N
  B -.刷新拉快照.-> N
```

### 5.2 Turn 内部

```mermaid
flowchart LR
  R["Runtime.run_turn"] --> ACQ["Store.acquire 租约"]
  ACQ -->|租约被占| BUSY["TurnError::Busy"]
  ACQ -.->|输入/存储错误| SERR["TurnError::Store"]
  ACQ --> HB["Store.renew 心跳"]
  HB -->|失租/被接管| BUSY
  HB -.->|仅过期或存储失败| SERR
  ACQ --> CHECK["Store.load 判定是否已终止"]
  CHECK -->|已终止| REL["Store.release 释放租约"]
  CHECK -->|未终止| GATE{"本 turn 已认领维护？"}
  GATE -->|已认领：恢复跳过| LOAD["Store.load 回放"]
  GATE -->|未认领| MARK["Store.mark_session_maintained（校验租约）"]
  MARK -->|存储失败| REL
  MARK --> MAINT["turn 入口会话维护"]
  MAINT -->|"满足保留条件：失败写墓碑摘要"| SSUM["摘要模型调用 + Store.save_session_summary（校验租约）"]
  SSUM --> LOAD
  MAINT -->|"取消 / 存储失败"| REL
  MAINT -->|完成| LOAD
  LOAD --> PREFIX["会话摘要 + 近期 turn + Skill + 记忆前缀"]
  PREFIX --> BUDGET["token 与请求体预算；前缀降级"]
  BUDGET -->|"超软阈值 / 请求体超限"| COMPACT["摘要旧 step + Compaction(trigger=Budget)"]
  COMPACT --> BUDGET
  BUDGET -->|预算内| MODEL["invoke_model(ModelRequest)"]
  BUDGET -->|无法再降| LOCAL["Store.end（context_exhausted，本地，校验租约）"]
  MODEL -->|供应商错误| MERR["TurnError::Model"]
  MODEL -->|主调用 context_too_large| OVER["压缩旧 step + Compaction(trigger=OverflowRetry)；每 step 一次并持久化"]
  OVER --> BUDGET
  MODEL -->|该 step 已重试仍超限| CEND["Store.end（context_exhausted，校验租约）"]
  MODEL --> STEP{"要执行工具 且 step >= max_steps"}
  STEP -.->|是| WRAP["wrap_up 收尾（截断回退系统提示）"]
  WRAP --> ENDS["Store.end 终止（step_limit）"]
  STEP -->|否| FREEZE["Store.freeze 冻结响应（校验租约）"]
  FREEZE --> ATT["Store.attempt 登记本批调用（校验租约）"]
  ATT --> EXEC["Executor 批量执行"]
  EXEC --> TOOL["Toolbox.run（写状态工具带 ToolCtx.lease）"]
  EXEC -->|崩溃后重放| UNC["可能已开始：uncertain 观察，不自动重跑"]
  TOOL --> APPEND["Store.append 写观察（校验租约）"]
  APPEND -. 租约丢失/被接管 .-> BUSY
  APPEND -. 仅过期未接管/存储失败 .-> SERR
  APPEND --> ADV["Store.advance 推进步（校验租约）"]
  ADV -->|批未齐| INC["TurnError::Incomplete（可恢复）"]
  ADV --> LOAD
  MODEL -->|"无 tool_calls（finish 归一）"| FIN["Store.end 终止（complete / truncated，校验租约）"]
  R -.取消.-> REL
  BUSY -.-> REL
  MERR -.-> REL
  INC -.-> REL
  LOCAL -.-> REL
  ENDS -.-> REL
  FIN -.-> REL
```

## 6. 状态所有权

| 状态 | 所有者 | 访问方式 |
| --- | --- | --- |
| 对话记录、冻结步、完成标记、压缩视图、入口维护标记 | `agent-store` | `Store` 端口；只追加；除 `JsonlStore` 的 `seed` / `seed_parts` 创建 `User` 事件外，写前校验租约，回放得到状态 |
| 会话日志、会话摘要、Skill 激活快照 | `agent-store` | `Store::session_view` / `save_session_summary` / `activate_skill` / `deactivate_skill`；除 `JsonlStore` 的 `seed` / `seed_parts` 创建 `TurnStarted` 外，写方法校验租约 |
| 会话租约与写路径 fencing | `agent-store` | `Store::acquire` / `lease_state` / `renew` / `release`；每次获取生成唯一 token；除 `JsonlStore` 的 `seed` / `seed_parts` 外的写方法校验 session、owner、token 与有效期 |
| 长期记忆记录 | `agent-memory` | `Memory` 端口；`data/memory`；显式写入、TTL、取代标记 |
| 附件原件与规范化表示 | `agent-media` | `data/attachments`；按内容哈希存储 |
| Skill 目录 | `agent-skills` | 配置根目录下的 `SKILL.md`；激活状态在会话日志 |
| 进程内并发配额与资源键 | `agent-core::Executor` | `Runtime` 持有一个实例；三类合计受 `in_flight` 约束 |
| 工具注册表与访问级别 | `agent-tools` | `Toolbox` 端口；访问级别由配置覆盖，组装时生效，之后不能增删 |
| 工具 artifact、后台 job 记录 | `agent-tools` | `data/artifacts`、`data/jobs`；启动对账标 `lost` |
| 端口实例 | `agent-runtime` | 构造 `Runtime` 后只读 |
| 进程诊断日志 | `agent-log` | 只追加，按天轮转；不参与恢复 |
| 运行端口、token、实例锁 | 启动器 | `run/api.json`、`run/agent.lock` |
| BFF 缓存 | 无 | 派生数据，可随时丢弃 |
| 浏览器 UI 状态 | 浏览器 | 从快照与事件重建 |

`Executor` 的状态不持久化。进程退出后由租约和事件日志恢复。

## 7. 扩展点

新增一层时先改本文件，再写代码。

- **上下文管理**：`agent-core::context` 负责 token 估算、前缀装配与降级、压缩切点与摘要提示；`agent-core` 内部的私有 `session` 模块负责 turn 入口会话维护与共用摘要调用（入口生成会话摘要，turn 内压缩生成压缩摘要，请求 step 取当前 step）；`turn.rs` 编排循环、压缩与本地预检；事件归 `agent-store`。超窗重试守卫由 `Compaction` 的 trigger 持久化，跨恢复不重复。设计见 [context.md](design/context.md)。
- **模型客户端**：`agent-model` 实现 `Model`。负责端点配置 `ClientSettings`、供应商协议、流式累积、总时限、输入上限、重试、取消、错误脱敏与分类、结束原因归一化为 `FinishKind`、响应结构校验以及结构化诊断事件。`[model.*]` TOML 字段、默认值、`context_window`、`input` 与交叉约束由 `agent-runtime` 持有；Agent 默认系统提示词归 `agent-core`，通过 `ModelRequest.system` 显式传入。模型能力与端点兼容项由 `ClientSettings` 配置描述，不在协议层按品牌写分支。`core` 不感知协议。协议、配置与错误分类见 [model.md](design/model.md)。
- **API**：`agent-api` 只做协议转换、准入、取消与进程监管。业务规则留在 `core` 与 `runtime`。合同见 [API.md](specs/API.md)。
- **Web**：`web/server` 只做静态资源、代理、SSE 转发和 UI 扩展注册。它不持有会话状态。设计见 [web.md](design/web.md)。
- **扩展**：`agent-ext` 管理工具扩展进程与清单。UI 扩展由 BFF 加载。设计见 [extensions.md](design/extensions.md)。
- **调度**：`agent-scheduler` 读取队列，把 turn 交给空闲 worker 调用 `Runtime::run_turn`。租约由 `run_turn` 按会话获取与释放；调度器不重复持租约。它不实现第二套循环。
- **后台任务**：`agent-tools` 的 JobManager 在进程内管理后台子进程与状态，输出落 `data/jobs`。job 不跨 app 存活；多 worker 的 supervisor 与 runner 仍由 `agent-jobs` 预留。设计见 [tools.md](design/tools.md)。
- **风险与故障处置**：进程、端口、状态、安全、配置的逐条方案与验收见 [risk-register.md](design/risk-register.md)。

## 8. 验证

```sh
cargo test --workspace
cargo test -p agent-model
cargo test -p agent-tools
cargo run -p agent-runtime --example run_loop
cargo run -p agent-runtime --bin agent-config -- validate
# 预留，代码落地后启用
# pnpm -C web/server test
# pnpm -C web/app build
# pnpm -C test/e2e test
```

测试分布：`agent-core` 执行器、`agent-store` 回放、租约 fencing、压缩 trigger 与 attempt、`agent-tools` 工具集、前台进程、后台 job、Windows Job Object、`agent-runtime` 配置与 Turn 集成（含失租不落盘、跨恢复超窗守卫、截断/过滤边界）、`agent-config` 端到端。Web 层用 BFF 单测与 Playwright e2e 覆盖双服务链路。测试不依赖仓库内的固定路径，临时目录在系统临时根下每次新建。
