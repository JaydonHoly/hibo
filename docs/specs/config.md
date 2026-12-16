# 配置

## 1. 适用范围

本规范约束 `config.toml` 的定位、加载、校验、错误、告警与隐私。它不覆盖模型协议、HTTP API 或工具扩展清单。它也不规定各 crate 在何时消费这些配置值。

实现归属：`config.toml`、home、模板与 `agent-config` CLI 由 `agent-config` crate 持有，并通过 `Config::agent_config(workspace)` 产出纯数据 `agent_runtime::AgentConfig`。`agent-runtime` 不读取文件、环境变量或 home；SDK 调用方可以直接程序化构造 `AgentConfig`。

## 2. 文件与定位

- 唯一用户文件是 `<home>/config.toml`。
- home 解析顺序：`--home` > `HIBO_HOME` > `~/.hibo`。
- `~/path` 展开到用户目录。`~user` 拒绝。
- home 由 Rust 创建。新目录在 Unix 上设为 `0700`。
- 文件只由 Rust 解析。Node 接收解析后的环境变量，不读 TOML。

首次启动写入模板。条件：

- 文件不存在。文件存在时不覆盖。
- 写入用临时文件 + rename。`0600`（Unix）。
- 两个进程同时首启时，后到的 rename 失败，复用已存在的文件。

恢复：删除 `config.toml` 后重新启动会生成新模板。`api_key` 需要重填。

## 3. 版本

- `version` 是整数。当前值为 `1`。
- 读取 `1..=SUPPORTED_VERSION`。`0` 或超出支持范围的值拒绝。
- 前期开发阶段，schema 变更不提升版本号。`agent.system_prompt` 直接加入当前 schema。
- 对外发布后启用版本演进：新增可选段或字段增加版本号，新段带默认值，使旧文件仍能解析。
- 降级不支持。旧版本读到新文件时拒绝，并提示删除文件重新生成。

## 4. Schema

| 字段 | 类型 | 默认 | 约束 |
| --- | --- | --- | --- |
| `version` | 整数 | `1` | `1..=当前支持版本` |
| `storage.root` | 路径 | `<home>/data` | 相对 home，也接受绝对路径；去首尾空白；不得包含 `..`；不得指向已存在的文件 |
| `agent.model` | 字符串 | 无 | 必须命名一个 `[model.*]` 条目 |
| `agent.system_prompt` | 字符串 | 无 | 可选；去首尾空白；空值视为未设置 |
| `model.<name>.provider` | 字符串 | `openai-compatible` | `openai-compatible` 或 `anthropic`；由 `agent-model` 定义 |
| `model.<name>.base_url` | 字符串 | 无 | `http`/`https`；有 host；端口 `1..=65535`；不带凭据、查询、片段 |
| `model.<name>.model` | 字符串 | 无 | 非空 |
| `model.<name>.api_key` | 字符串 | 无 | 可选；去首尾空白；空值视为未设置 |
| `model.<name>.timeout_s` | 整数 | `120` | `1..=3600`；单次等待上限 |
| `model.<name>.call_total_timeout_s` | 整数 | `300` | `1..=3600`；必须不小于 `timeout_s` |
| `model.<name>.max_request_body_bytes` | 整数 | `8388608` | `1..=67108864`；发给供应商的请求体上限 |
| `model.<name>.reasoning` | 布尔 | `false` | 模型支持 thinking；关闭时不解析思维内容 |
| `model.<name>.thinking` | 字符串 | 无 | 可选：`off`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max`；除 `off` 外需 `reasoning = true`；OpenAI 兼容还需 `compat.thinking_format` |
| `model.<name>.max_tokens` | 整数 | 无 | 可选，`1..=1000000`；OpenAI 用 `max_tokens` 或 `max_completion_tokens`，Anthropic 覆盖默认 8192 |
| `model.<name>.context_window` | 整数 | `128000` | `1..=100000000`；上下文窗口，token；运行时预算与压缩使用 |
| `model.<name>.input` | 字符串数组 | `["text"]` | 输入模态；取值 `text`、`image`、`audio`；决定附件是否规范化成对应块 |
| `model.<name>.compat.requires_reasoning_content` | 布尔 | `false` | 回放 assistant 时带 `reasoning_content`，缺失补空串 |
| `model.<name>.compat.requires_non_null_assistant_content` | 布尔 | `false` | 纯工具调用的 assistant 消息用 `""` 而不是 `null` |
| `model.<name>.compat.supports_usage_in_streaming` | 布尔 | `false` | 发送 `stream_options.include_usage` |
| `model.<name>.compat.supports_finish_reason` | 布尔 | `true` | 端点流里是否给 `finish_reason`；`false` 时流结束即视为完成 |
| `model.<name>.compat.thinking_format` | 字符串 | 无 | `openai`/`deepseek`/`qwen`/`zai` |
| `model.<name>.compat.reasoning_effort_map` | 表 | 空 | thinking 级别到供应商 effort 的映射 |
| `model.<name>.compat.max_tokens_field` | 字符串 | `max_tokens` | `max_tokens` 或 `max_completion_tokens` |
| `model.<name>.compat.anthropic_thinking` | 字符串 | `budget` | `budget` 或 `adaptive`；仅 Anthropic |
| `model.<name>.compat.thinking_budget_map` | 表 | 空 | thinking 级别到 `budget_tokens` 的映射；仅 Anthropic budget 模式 |
| `limits.parallel` | 整数 | `32` | `1..=4096`；每类并行上限 |
| `limits.heavy` | 整数 | `4` | `1..=1024`；重任务上限 |
| `limits.in_flight` | 整数 | `512` | `1..=65536`；三类合计的全局上限 |
| `limits.call_timeout_s` | 整数 | `120` | `1..=3600`；工具自限时上限；执行器硬上限另加固定清理宽限（见 [tools.md](../design/tools.md)） |
| `limits.batch_budget_s` | 整数 | `600` | `1..=86400`；单批工具执行的墙钟上限 |
| `limits.max_steps` | 整数 | `128` | `1..=10000`；一个 turn 最多执行的工具批数 |
| `context.keep_recent_tokens` | 整数 | `20000` | `1..=1000000`；压缩时至少保留的近期 token |
| `context.session_keep_turns` | 整数 | `4` | `1..=64`；会话中保持原文的近期 turn 数 |
| `context.memory_top_k` | 整数 | `5` | `1..=100`；每轮最多注入的记忆条数 |
| `context.soft_percent` | 整数 | `80` | `1..=100`；达到可用输入该百分比时触发压缩 |
| `context.summary_max_tokens` | 整数 | `8000` | `1..=10000000`；单次摘要生成与注入的最大 token |
| `context.memory_max_tokens` | 整数 | `4000` | `1..=10000000`；注入记忆命中的总 token 上限 |
| `context.skill_catalog_max_tokens` | 整数 | `4000` | `1..=10000000`；Skill 目录文本的 token 上限 |
| `context.active_skills_max_tokens` | 整数 | `12000` | `1..=10000000`；激活 Skill 正文的总 token 上限 |
| `context.session_history_max_tokens` | 整数 | `24000` | `1..=10000000`；会话近期 turn 原文的 token 上限 |
| `skills.roots` | 字符串数组 | 空 | 空时使用 `<home>/skills`；相对路径按 home 解析 |
| `skills.trust_project` | 布尔 | `false` | 为 true 时额外加载 `<workspace>/.hibo/skills` |
| `skills.disabled` | 字符串数组 | 空 | 禁用的 Skill 名；名字不得为空或含首尾空白；未知名字在加载 Skill 目录时失败；禁用后目录不列出，加载被拒绝 |
| `skills.max_active` | 整数 | `8` | `1..=64`；一个会话最多同时激活的 Skill 数量 |
| `tools.<name>` | 字符串 | 工具声明值 | `model`/`hidden`/`off`；按工具名覆盖访问级别；名字必须是已注册工具 |

约束：

- `in_flight >= parallel` 且 `in_flight >= heavy`。否则类配额不可达。
- 一个 turn 可以包含多批。`batch_budget_s` 只限制单批，不限制整个 turn。
- `max_steps` 限制一个 turn 的工具批数。最终回答不占批数。达到上限后由模型收尾并终止：用户总能拿到一句结束语，续跑直接返回。
- `tools.<name>` 在组装工具箱时生效。缺省用工具自己的 `access()` 声明（内置工具都是 `model`）；`hidden` 对模型隐藏但其他调用方可调用；`off` 对模型和其他调用方都不可用。未知名字使启动失败。
- `call_total_timeout_s >= timeout_s`。相等时给 `CONFIG_RETRY_UNREACHABLE` 告警，因为首次等待可能耗尽重试预算。
- `max_request_body_bytes` 是最后一道字节上限，不是模型 token 窗口。token 预算由 `context_window`、`max_tokens` 与 `[context]` 决定。
- `context.keep_recent_tokens` 在计算上下文预算时被限制到不超过 `context_window - reserve`。
- `context.summary_max_tokens`、`context.memory_max_tokens`、`context.skill_catalog_max_tokens`、`context.active_skills_max_tokens` 与 `context.session_history_max_tokens` 在运行时被限制到不超过 `context_window - reserve`。这些值是上限，不保证每轮都使用；前缀总预算不足时按固定顺序降级。
- `context.memory_max_tokens` 只限制注入总量；条目数仍由 `memory_top_k` 限制。
- `skills.disabled` 的名字可以是尚未扫描到的 Skill；加载目录时若仍不存在则失败，不静默忽略。
- `model.<name>.max_tokens` 必须小于 `model.<name>.context_window`。否则配置错误。
- `skills.trust_project` 默认关闭；项目目录里的 Skill 需要显式开启才加载。
- 一个 turn 可以包含多次模型调用。`call_total_timeout_s` 只限制单次调用，不限制整个 turn。
- `thinking` 除 `off` 外需要 `reasoning = true`。OpenAI 兼容还需 `compat.thinking_format`。
- `compat.requires_reasoning_content` 需要 `reasoning = true`。
- Anthropic budget 模式需要当前级别的 `thinking_budget_map`。预算至少 1024，且小于 `max_tokens`。
- Anthropic adaptive 模式需要 effort 能映射到 `low`/`medium`/`high`/`xhigh`/`max`。
- OpenAI-only 的 compat 字段在 Anthropic 下拒绝，Anthropic-only 字段在 OpenAI 兼容端点下拒绝。
- `reasoning_effort_map` 的键必须是合法 thinking 级别。值必须是供应商接受的 effort。
- `ModelRequest.thinking` 可按调用覆盖模型默认值；`None` 用默认值，`off` 禁用。
- `[model.*]` 的 TOML 结构、默认值、归一化、告警、`context_window`、`input` 与 `max_tokens < context_window` 交叉约束归 runtime 配置层。provider、`base_url` 形态与凭据、模型 id、timeout、请求体上限、`max_tokens` 范围、thinking 与 compat 组合由 `agent-model::ClientSettings::validate` 单一实现校验；配置层映射为现有 `CONFIG_*` 字段错误，`Client::new` 对直接库调用者复用同一校验。
- `agent.system_prompt` 缺省时由 runtime 使用 `agent-core::DEFAULT_SYSTEM_PROMPT`；模型客户端只接收调用方在请求中给出的最终系统提示词。
- `[model.*]` 按以下顺序校验并返回首个错误：provider/base_url/model → `context_window` → `input` → timeout/总时限/请求体上限/`max_tokens` 范围 → `max_tokens < context_window` → thinking 与 `requires_reasoning_content` → 协议专属 compat 与映射表。
- 当前 schema 没有 `[server]`。服务端监听地址由启动器固定为 loopback 临时端口，不来自配置。
- `[web]` 段随 P0 加入，加入时按第 3 节演进。
- 未知字段拒绝。配置错误不会静默忽略。

## 5. 归一化

- 标量字符串字段去首尾空白。数组元素按各自字段约束校验，不自动裁剪。
- `base_url` 去尾部 `/`。
- 空 `api_key` 视为未设置。
- 空 `agent.system_prompt` 视为未设置。
- `storage.root` 去首尾空白。

每项变更写 `config.normalized` 事件，并在 `agent-config show` 中列出。

## 6. 校验与告警

### 6.1 错误码

| 码 | 含义 |
| --- | --- |
| `CONFIG_HOME` | home 无法定位、创建或不是目录 |
| `CONFIG_PATH` | 配置路径是目录 |
| `CONFIG_SIZE` | 文件超过 1 MiB |
| `CONFIG_IO` | 读、写或元数据失败 |
| `CONFIG_ENCODING` | 文件不是 UTF-8 |
| `CONFIG_EMPTY` | 文件只有空白 |
| `CONFIG_PARSE` | TOML 语法或 schema 错误 |
| `CONFIG_VERSION` | 版本不受支持 |
| `CONFIG_FIELD` | 字段语义错误 |
| `CONFIG_LIMIT` | 数值越界或跨字段约束不满足 |

错误对象包含 `code`、`path`、`field`、`message`、`fix`。`message` 不包含配置原文。

### 6.2 告警码

告警不阻断启动。

| 码 | 触发条件 |
| --- | --- |
| `CONFIG_EMPTY_API_KEY` | 远端模型没有 api_key |
| `CONFIG_PLAINTEXT_KEY` | 远端模型用 `http://` 且设置了 api_key |
| `CONFIG_TIMEOUT_UNREACHABLE` | `call_timeout_s > batch_budget_s` |
| `CONFIG_RETRY_UNREACHABLE` | `model.<name>.call_total_timeout_s == timeout_s`，首次等待可能耗尽重试预算 |
| `CONFIG_SYNCED` | home 看起来在同步目录中 |
| `CONFIG_SERVICE_PROFILE` | home 解析到服务账户 profile |
| `CONFIG_DATA_MOVED` | 设置了 `storage.root`，旧 `<home>/data` 仍存在 |
| `CONFIG_DATA_OUTSIDE_HOME` | 数据根在 home 之外 |
| `CONFIG_PERMISSIONS` | Unix 上配置文件可被其他用户读取 |
| `CONFIG_HOME_PERMISSIONS` | Unix 上 home 可被其他用户读取，且数据在 home 内 |
| `CONFIG_HOME_SHARED` | Windows 上 home 在用户 profile 之外 |

## 7. 隐私

- `config.toml` 是明文 api key 的唯一存放处。
- Unix：文件 `0600`，日志目录 `0700`，新建 home `0700`。已有 home 权限过宽时告警。
- Windows：没有显式 DACL，依赖目录继承。home 在用户 profile 之外时给出告警。
- 数据根在 home 之外时，目录权限不在本程序管理范围内，给出告警。
- api key 不进入：日志、错误文本、`agent-config show`、API 响应。Rust 不把 api key 放进环境变量。
- 解析错误不包含原始行。错误只给出位置与原因。`api_key` 的值在错误文本中替换为 `[redacted]`。
- `base_url` 不得包含用户名或密码。凭据只放在 `api_key`。
- 远端 `http://` 加 api_key 给出明文传输告警。
- `show` 对 api_key 只输出 `set` 或 `missing`。
- 日志按天轮转，保留 7 天。日志不参与状态恢复。
- 删除配置重新生成后，api key 需要重新填写。

## 8. 失败语义

| 情况 | 结果 |
| --- | --- |
| 文件不存在 | 写模板后继续 |
| 模板写入失败 | `CONFIG_IO`，不留下半截文件 |
| 并发首启 | 一个进程写成功，另一个复用已存在文件 |
| 文件不可读 | `CONFIG_IO` + fix |
| 文件不是 UTF-8 | `CONFIG_ENCODING` + fix |
| 文件为空 | `CONFIG_EMPTY` + fix |
| 语法或 schema 错误 | `CONFIG_PARSE`，能定位时带行列位置（缺失字段除外），不带原文 |
| 版本不支持 | `CONFIG_VERSION`，提示删除文件重新生成 |
| 权限过宽 | Unix 告警（配置文件与 home）；Windows 只在 profile 外告警 |
| 数据根在 home 外 | 告警。目录权限不由本程序管理 |
| 日志目录不可用 | 降级为仅 stderr。进程不退出 |
| `HIBO_LOG` 非法 | 回退 `info` 并告警 |
| 配置错误 | 在 `agent-config` 中总是写 stderr。日志可用时同时写 `config.error` |

配置只在启动时读取。运行中修改文件不生效。

## 9. CLI 合同

```text
agent-config [--home <dir>] [show|validate]
```

- `show`：stdout 输出生效值、归一化变更和告警。不输出 api_key。exit 0。
- `validate`：成功输出 `ok: <path>`，exit 0。告警不影响退出码。
- 配置错误：exit 1。stderr 输出一行 `error: <code>: <path>: <message> (fix: ...)`。
- `--help` / `-h`：exit 0。
- 诊断日志写 stderr。stdout 只放命令结果。

## 10. 模块关系

```mermaid
graph TD
  CLI["agent-config"] --> CFG["agent-runtime::config"]
  CLI --> LOG["agent-log"]
  CFG --> CORE["agent-core::Limits"]
  CFG --> MODEL["agent-model：ClientSettings::validate / Protocol"]
  CFG --> FILE["<home>/config.toml"]
  CFG --> LOG
  API["agent-api（预留）"] -.-> CFG
  SCHED["agent-scheduler（预留）"] -.-> CFG
```

异常分支：配置错误写 stderr，并在日志可用时写 `config.error`。日志初始化失败不阻断配置校验。

## 11. 数据流向

```mermaid
flowchart TD
  H["resolve_home"] --> P["prepare_home"]
  P -->|创建失败| E0["CONFIG_HOME"]
  P --> L["agent_log::init"]
  L --> LOAD["Config::load"]
  LOAD -->|缺失| T["写模板（临时文件 + rename）"]
  T --> R["fs::read"]
  LOAD -->|存在| R
  R -->|非 UTF-8| E1["CONFIG_ENCODING"]
  R -->|IO 错误| E2["CONFIG_IO"]
  R --> PARSE["toml::from_str"]
  PARSE -->|语法或 schema| E3["CONFIG_PARSE（位置 + 脱敏）"]
  PARSE --> NORM["normalize"]
  NORM --> VAL["validate"]
  VAL -->|端点/协议字段| CS["agent-model::ClientSettings::validate"]
  VAL -->|上下文窗口/输入模态/交叉约束| CV["runtime 配置约束"]
  CS -->|字段| E4["CONFIG_FIELD"]
  VAL -->|数值| E5["CONFIG_LIMIT"]
  VAL --> WARN["warnings"]
  WARN --> SHOW["show"]
  WARN --> LOG["日志事件"]
  WARN --> RUNTIME["组合根（预留）"]
```

## 12. 未处理

| 项 | 原因 |
| --- | --- |
| Windows DACL 强制 | 当前只告警，不改 ACL |
| 配置热加载 | 只在启动时读取 |
| 配置备份与回滚 | 恢复方式是删除文件重新生成 |
| 外部密钥源 | 当前只支持文件内明文 |
| provider 支持列表 | 由 `agent-model` 定义；配置只接受其中的 id |
| 模型窗口自动发现 | 由 `model.context_window` 显式给出；配置另提供请求体字节上限 |
| 工具子进程的环境变量 | R10 要求的最小化在 launcher / ext 落地时处理 |
| `[web]` 段 | P0 随启动器加入 |

## 13. 验证

```sh
cargo test --workspace
cargo run -p agent-runtime --bin agent-config -- --home <dir> validate
cargo run -p agent-runtime --bin agent-config -- --home <dir> show
```
