# 架构

本文件规定模块归属、依赖方向和状态所有权。改动代码前先在这里找到目标域。

## 1. 范围

本仓库实现 Rust agent 引擎、语言中立的本地 Agent Host，以及 TS/JS、Python、Java 薄客户端。

已实现：

- 领域内核、JSONL 存储（Turn、会话执行上下文、输入收件箱、租约、公共事件）
- 多轮会话、输入收件箱、`Steer` / `Interrupt` / `NextTurn` 插话
- Turn 三态终态、可恢复阻塞、取消与打断
- 工具执行（文件、搜索、前台与后台 shell）、附件、长期记忆、Skill
- 模型客户端、上下文预算与压缩、流式增量、重试、错误分类
- 高层 `Agent` SDK、纯数据 `AgentConfig`、独立 `agent-config` 配置/CLI crate
- 本地 HTTP/SSE Agent Host（`hibo`）、单实例锁与发现文件
- TS/JS、Python、Java 薄客户端与跨语言一致性测试

## 2. 分层

| crate / 目录 | 职责 | 允许依赖 | 现状 |
| --- | --- | --- | --- |
| `agent-core` | 类型、端口、批量执行器、Turn 循环、上下文预算与压缩规划、事件与终态类型 | 无包内依赖 | 已实现 |
| `agent-log` | 诊断日志：stderr + 按天轮转的 JSON 文件 | 无 | 已实现 |
| `agent-store` | Turn 事件日志、会话执行上下文日志、输入收件箱、公共事件日志、幂等、租约、回放 | `agent-core` | 已实现 |
| `agent-tools` | 工具注册表与执行、进程采集、artifact、后台 job manager | `agent-core` | 已实现 |
| `agent-media` | 附件接入、原件 artifact、按模型能力生成规范化表示 | `agent-core` | 已实现 |
| `agent-memory` | 长期记忆、关键词检索、TTL、冲突取代、记忆工具 | `agent-core` | 已实现 |
| `agent-skills` | Skill 目录扫描、正文快照、加载与卸载工具 | `agent-core` | 已实现 |
| `agent-model` | 端点客户端配置、协议映射、SSE、重试、错误脱敏与分类、流式增量 | `agent-core` | 已实现 |
| `agent-runtime` | Rust SDK 门面：`Agent`、`AgentConfig`、收件箱消费、插话钩子、终态、事件观察 | `agent-core`、`agent-store`、`agent-tools`、`agent-model`、`agent-media`、`agent-memory`、`agent-skills` | 已实现 |
| `agent-config` | TOML schema、home 解析、模板与权限、`Config::agent_config()`、`agent-config` 二进制 | `agent-core`、`agent-model`、`agent-runtime`、`agent-tools`、`agent-log` | 已实现 |
| `agent-api` | 语言中立本地 Host：HTTP/SSE、单实例锁、发现文件、会话执行调度、附件上传、协议适配 | `agent-config`、`agent-runtime`、`agent-store`、`agent-log` | 已实现 |
| `sdk/typescript` | Node/浏览器外的 TS/JS 薄客户端 | 只依赖 HTTP/SSE 协议 | 已实现 |
| `sdk/python` | Python 薄客户端 | 只依赖 HTTP/SSE 协议 | 已实现 |
| `sdk/java` | Java 薄客户端 | 只依赖 HTTP/SSE 协议 | 已实现 |
| `agent-ext` | 工具扩展 supervisor、清单、stdio 协议 | `agent-core`、`agent-tools` | 预留 |
| `agent-scheduler` | 跨会话队列、准入、worker 循环 | `agent-core`、`agent-store` | 预留 |
| `agent-jobs` | 多 worker job supervisor 与 runner | `agent-core`、`agent-store`、`agent-tools` | 预留 |
| `web/server` | Node BFF；可直接消费 TS SDK | 只依赖 HTTP 协议与 TS SDK | 预留 |
| `web/app` | 浏览器应用（Vite + React + TS） | 只依赖 BFF 的同源接口 | 预留 |

依赖规则：

- 依赖方向只指向 `agent-core`。`core` 不依赖任何包内 crate。
- `agent-core` 不做持久化、进程、HTTP I/O。
- `agent-log` 是叶子。只写诊断记录，不读状态，不参与恢复。
- 端口在 `agent-core` 定义，实现在外层。新增实现放对应外层 crate。
- 会话元数据（标题、创建/更新时间、列表、权限）归宿主系统，不进入 SDK。SDK 只使用 `SessionId` 作为执行状态和收件箱命名空间。
- Turn 创建、执行、恢复、取消、终态、事件与 `client_id` 幂等归 `agent-runtime` 与 `agent-store`。
- 调用方不绕过 `agent-runtime` 直接写 Turn/会话状态。写入路径只有一条。
- `agent-config` 是配置与 CLI 适配层，不被 `agent-runtime` 反向依赖。
- 语言客户端不持有权威状态，不实现 Turn 状态机、工具或调度；它们只做传输、类型、重连、错误映射与附件上传。

## 3. 目录

```text
Cargo.toml
config.example.toml
agent/
  core/src/
    types.rs            # 类型、Message、TurnEnd/TurnStatus、Delivery
    context.rs          # token 估算、前缀装配与降级、压缩切点、摘要
    session.rs          # 会话维护与摘要调用
    model_call.rs       # 统一模型调用：usage 计量、流式与非流式
    ports.rs            # Model/ModelDeltaSink/Store/Memory/SkillCatalog/Tool/Toolbox
    executor.rs         # 三档配额 + 资源键互斥 + 有序扇入
    turn.rs             # Deps、TurnHook、TurnCtx、run_turn
  store/src/
    jsonl.rs            # Turn/会话日志、收件箱、公共事件、租约、幂等、恢复扫描
  model/src/
    lib.rs              # Client：请求准备、流式累积与增量、重试、取消、日志
    settings.rs         # ClientSettings、端点校验、thinking
    protocol.rs         # 请求准备、协议派发、共享映射、增量提取
    protocol/openai.rs
    protocol/anthropic.rs
    sse.rs / retry.rs / error.rs
  runtime/src/
    lib.rs              # Runtime 低层组合
    sdk.rs              # Agent / AgentConfig / 会话执行器 / 事件 / 收件箱消费
  config/src/
    lib.rs              # Config、agent_config()、校验、home
    main.rs             # agent-config CLI
  api/src/
    lib.rs              # Host：HTTP/SSE、调度、协议转换
    main.rs             # hibo 启动器
  tools/ media/ memory/ skills/ log/
  ext/ api 之外的扩展、scheduler、jobs：预留
sdk/
  typescript/           # TS/JS 薄客户端与测试
  python/               # Python 薄客户端与测试
  java/                 # Java 薄客户端与测试
test/
  e2e/
    mock_openai.py      # 确定性 OpenAI 兼容流式 mock 模型
    smoke_host.py       # Host 协议冒烟
    cross_language.py   # Python → Node → Java 共用同一会话
docs/
  architecture.md
  specs/
    API.md              # 本地 Agent Host 协议
    config.md
    logging.md
  design/
    web.md / extensions.md / tools.md / model.md / context.md / agent-loop-*.md / risk-register.md
  diagrams/
```

包名保留 `agent-` 前缀。语言 SDK 放在 `sdk/` 下，通过版本化 HTTP/SSE 协议访问 Host，不直接依赖 Rust crate。

### 运行时目录

默认根是 `~/.hibo`。解析顺序：`--home` > `HIBO_HOME` > `~/.hibo`。

```text
~/.hibo/
  config.toml          # 0600，含明文 api key
  data/
    turns/             # 每个 turn 一个 JSONL 事件日志
    sessions/          # 会话执行上下文日志（turn 索引、摘要、Skill 激活）
    inbox/             # 会话输入收件箱与消费记录
    events/            # 会话级公共持久事件（带 seq）
    leases/            # 会话租约与锁
    memory/            # 长期记忆
    attachments/       # 原件 artifact 与上传引用
    artifacts/         # 工具输出 artifact
    jobs/              # 后台 job 记录
  logs/
    agent.log          # Rust，当日日志，JSON 行
  run/
    agent.lock         # Agent Host 单实例排他锁
    api.json           # 0600，{pid, port, home, workspace, started_at}
  extensions/          # 预留
```

## 4. 模块关系

```mermaid
graph TD
  TS["TS/JS SDK"] --> H["agent-api（hibo，HTTP/SSE，loopback）"]
  PY["Python SDK"] --> H
  JV["Java SDK"] --> H
  H --> R["agent-runtime（Agent 门面）"]
  CFG["agent-config（Config/CLI）"] --> R
  H --> CFG
  R --> C["agent-core"]
  R --> S["agent-store"]
  R --> M["agent-model"]
  R --> T["agent-tools"]
  R --> MED["agent-media"]
  R --> MEM["agent-memory"]
  R --> SK["agent-skills"]
  C --> P["端口：Model / Store / Memory / SkillCatalog / Tool / Toolbox"]
  S --> C
  M --> C
  T --> C
  MED --> C
  MEM --> C
  SK --> C
  S --> SD["data/turns + sessions + inbox + events + leases"]
  T --> TD["data/artifacts + data/jobs"]
  MEM --> MD["data/memory"]
  MED --> AD["data/attachments"]
```

异常分支：

- 同一会话同时只允许一个 Turn 执行者。租约被占用或丢失时返回 `busy`；失败方被 fencing 拒绝写入。
- 模型临时错误（限流、超时、网络、5xx、不完整流）转为 `turn.blocked` 非终态，保留可恢复 Turn；`Auth` / `Protocol` 写 `Failed` 终态；取消/打断写 `Canceled` 终态。
- Host 崩溃后由单实例锁回收；未完成 Turn 或被中断的输入由下次启动恢复扫描重新调度。
- 客户端断开只关闭 SSE 连接，不取消 Turn；重连按 `seq` 和快照补齐。
- 用户 `Interrupt` 先持久化在收件箱，再触发取消；崩溃后恢复时不会继续执行旧 Turn。

## 5. 数据流向

### 5.1 多轮会话与插话

```mermaid
flowchart LR
  U["宿主 / 语言客户端"] -->|POST messages：text + delivery| H["hibo"]
  H -->|submit_message| I["会话输入收件箱（持久）"]
  I -->|run_session 消费| R["Agent / run_session"]
  R -->|创建或恢复 Turn| T["Turn 循环"]
  T -->|步骤安全点：Steer 注入 / Interrupt 取消| I
  T -->|模型调用| M["agent-model（SSE 增量）"]
  M -->|持久提交 + 实时 delta| E["会话公共事件（seq）+ 实时广播"]
  T -->|工具批| TL["Toolbox / 工具进程"]
  TL -->|工具输出实时 delta| E
  TL -->|观察| T
  T -->|终态| S["agent-store"]
  E -->|SSE / JSON 回放| H
  H -->|seq / 快照| U
```

异常分支：

- `submit_message` 在收件箱落盘后返回 `202`；重复 `client_id` 幂等返回同一条消息。
- `run_session` 遇到可恢复错误返回 `Blocked` 并写 `turn.blocked`；新消息、`resume` 或重启恢复再次调度。
- `Interrupt` 取消在途模型/工具调用；已冻结工具批补齐观察后写 `Canceled`，再以中断消息开始下一 Turn。
- 模型重试时 `attempt` 递增；旧 attempt 的 `model.delta` 作废，只有成功响应进入持久 Turn 状态。
- 工具输出增量按 `turn_id`/`step`/`call_id` 实时广播，不持久化；批执行结束后关闭该批输出，保证 `tool.result` 之后不再出现增量。重连不补发未收到的增量。

### 5.2 Turn 内部

```mermaid
flowchart LR
  R["run_session"] --> ACQ["Store.acquire 会话租约"]
  ACQ -->|被占用| BUSY["AgentError busy"]
  ACQ --> HB["心跳续租"]
  ACQ --> LOAD["Store.load 回放"]
  LOAD -->|已终态| REL["释放租约"]
  LOAD -->|可恢复| HOOK["TurnHook.before_model：消费 Steer / 检测 Interrupt"]
  HOOK -->|Cancel| CANCEL["Canceled 终态"]
  HOOK --> PREFIX["会话上下文 + 当前 Turn 装配"]
  PREFIX --> BUDGET["预算 / 压缩 / 降级"]
  BUDGET --> MODEL["complete_stream"]
  MODEL -->|成功| FREEZE["Store.freeze"]
  MODEL -->|临时错误| BLOCK["Blocked + turn.blocked"]
  MODEL -->|Auth/Protocol| FAIL["Failed 终态"]
  FREEZE -->|工具调用| EXEC["Executor 批量执行"]
  EXEC --> APPEND["Store.append 观察"]
  APPEND --> ADV["Store.advance"]
  ADV --> LOAD
  FREEZE -->|无工具调用| END["Completed 终态"]
  CANCEL --> REL
  BLOCK --> REL
  FAIL --> REL
  END --> REL
```

## 6. 状态所有权

| 状态 | 所有者 | 访问方式 |
| --- | --- | --- |
| 会话创建、标题、创建/更新时间、列表、用户权限 | 宿主系统 | SDK 不接触 |
| 会话输入收件箱与消息幂等 | `agent-store` | `submit_input` 追加；按 `(session, client_id)` 幂等；不要求执行租约 |
| 输入消费记录 | `agent-store` | `consume_input`，持租约；Turn 日志存储已消费消息 id |
| Turn 事件日志、冻结步、观察、压缩、终态 | `agent-store` | `Store` 端口；写前校验会话租约；回放得到状态 |
| 会话执行上下文日志：Turn 索引、摘要、Skill 激活 | `agent-store` | `session_view` / `save_session_summary` / Skill 方法；持有租约 |
| 公共会话事件与序号 | `agent-store` | `events/<session>.jsonl`；`append_public_event` 分配单调 `seq` |
| 会话租约与写路径 fencing | `agent-store` | `acquire` / `lease_state` / `renew` / `release` |
| 长期记忆 | `agent-memory` | `Memory` 端口；`data/memory` |
| 附件原件与上传引用 | `agent-media` + `agent-runtime` | `data/attachments`；按内容哈希存储 |
| Skill 目录 | `agent-skills` | 配置根目录下的 `SKILL.md`；激活状态在会话日志 |
| 进程内并发配额与资源键 | `agent-core::Executor` | 每个 `Agent` 持有一个实例 |
| 工具注册表、artifact、后台 job | `agent-tools` | `Toolbox`；`data/artifacts`、`data/jobs` |
| 模型流式增量 / 工具输出增量 | `agent-model` / `agent-tools` → `agent-runtime` 实时广播 | 不持久化；只作进度提示 |
| Host 进程、单实例锁 | `agent-api` | `run/agent.lock`、`run/api.json` |
| 浏览器 UI 状态 | 浏览器 | 从快照与事件重建 |

`Executor`、实时广播与运行中取消令牌不持久化。进程退出后由租约、事件日志和输入收件箱恢复。

## 7. 扩展点

- **Rust SDK**：`agent-runtime::Agent` 提供 `open`、`open_with_model`、`submit_message`、`run_session`、`complete_once`、`cancel_active_turn`、事件与快照查询、附件与清理。`AgentConfig` 是纯数据，可编程构造；TOML/home/CLI 归 `agent-config`。Host 的 `POST /complete` 复用同一一次性模型调用。
- **模型客户端**：`agent-model` 实现 `Model` 与 `complete_stream`；自定义模型只实现 `complete` 也能工作，只是没有增量。
- **工具**：`Agent` 默认装配内置工具与启用的记忆/Skill 工具；`Toolbox` 支持模型可见 `run` 与非模型 `invoke`。工具实现按领域放在对应 crate，注册与生命周期归组合根。
- **存储**：`JsonlStore` 实现 Turn 日志、会话上下文、输入收件箱、公共事件与租约。高级自定义存储需遵守 `Store` 端口合同。
- **协议与语言客户端**：`agent-api` 只做协议转换、调度与恢复触发；业务状态与规则留在 runtime/store。新增语言客户端只需实现 [API.md](specs/API.md) 的 HTTP/SSE 协议。
- **扩展/调度**：`agent-ext`、`agent-scheduler`、`agent-jobs` 预留。

## 8. 验证

```sh
cargo test --workspace
cargo build -p agent-api
node --test sdk/typescript/test/*.test.mjs
python -m unittest discover -s sdk/python/tests -v
# Java: 编译 sdk/java/src 后运行 com.hiagent.sdk.ClientTest
python test/e2e/cross_language.py
```

测试覆盖：核心 Turn 循环、存储租约与回放、工具与 job、模型协议与重试、配置与 CLI、Rust SDK 多轮/插话/终态/阻塞恢复、Host 冒烟、三语言客户端协议行为与跨语言共用同一会话。
