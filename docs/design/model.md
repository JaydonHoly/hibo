# 模型客户端

## 1. 范围

`agent-model` 实现 [`Model`](../../agent/core/src/ports.rs) 端口。一次调用按 [ModelRequest](../../agent/core/src/ports.rs) 把最终系统提示词、transcript、工具声明与 thinking 覆盖值发给供应商，把流式响应累积成一个 `ModelResponse`。

本模块负责：端点配置（`ClientSettings`）与客户端校验、协议映射、鉴权头、SSE 解析、请求体一次序列化与硬上限检查、单次等待超时、调用总时限、重试、取消、供应商错误归一化与脱敏、结束原因归一化为 `FinishKind`、工具参数解析事实、响应结构校验、思维内容回传、Anthropic thinking 块回放、token 用量提取、结构化诊断事件。模型能力与端点差异由 `ClientSettings` 的 `reasoning`、`thinking`、`max_tokens`、`compat` 描述，不在协议层按品牌写分支。thinking 级别可由调用方按次覆盖模型默认值。

本模块不负责：`[model.*]` TOML 解析与默认值、上下文窗口与输入模态配置、`max_tokens < context_window` 交叉约束、Agent 默认系统提示词、上下文预算与压缩、附件能力上限、Turn 失败策略、持久化、日志落盘与轮转、HTTP API、模型目录、计费。上述配置与策略由 `agent-runtime` 和 `agent-core` 负责。

依赖方向：包内只依赖 `agent-core`。`agent-runtime` 在组合根解析 `[model.*]` 为 `ModelEntryConfig`，再抽取 `ClientSettings` 构造 `Client`。诊断事件通过 `tracing` 发出，订阅者由 `agent-log` 初始化。

## 2. 模块关系

```mermaid
graph TD
  CFG["config.toml"] --> ENTRY["runtime::ModelEntryConfig\nTOML schema / defaults / context_window / input"]
  ENTRY -->|ClientSettings| MC["agent-model::Client"]
  CORE["agent-core::Turn / Session"] -->|"ModelRequest(turn_id, step, purpose, system, thinking...)"| MC
  AGCORE["agent-core::DEFAULT_SYSTEM_PROMPT / SUMMARY_SYSTEM_PROMPT"] -->|"system 文本经 TurnCtx 或摘要入口"| CORE
  MC --> CORE
  MC -->|HTTPS + SSE| OA["OpenAI 兼容端点"]
  MC -->|HTTPS + SSE| AN["Anthropic Messages"]
  MC -.->|tracing 事件| LOG["agent-log：订阅者"]
  RT["agent-runtime（Agent::open）"] -->|Client::new(ClientSettings)| MC
  RT -->|"complete_once：purpose=utility"| MC
  RT -->|TurnCtx.system_prompt| CORE
```

异常分支：

- `provider` 不在支持列表：`ClientSettings::validate` 拒绝，配置层映射为 `CONFIG_FIELD`；直接构造客户端返回 `Protocol`，不发请求。
- `[model.*]` 的上下文/媒体/交叉字段非法：runtime 配置校验拒绝，不进入模型客户端。
- 请求体超过 `max_request_body_bytes`：序列化一次后返回 `ContextTooLarge`，不发请求、不重试。
- 供应商非 2xx：读响应体，按状态码与结构化错误分类。
- 2xx 但 `Content-Type` 不是 `text/event-stream`：返回 `Protocol`，提示检查 `base_url`。
- 流在终止事件前结束：`Incomplete`，可重试。Anthropic 只接受 `message_stop`。
- 工具参数不是合法 JSON：调用随 `invalid` 原因返回，Turn 写成错误观察回灌给模型，不执行工具。
- 取消：`Cancelled`，不重试。

租约续期不属于本 crate。模型调用可能超过会话租约 TTL；Turn 用 `Store::renew` 续租，见 [agent-loop-concurrency.md](agent-loop-concurrency.md)。

## 3. 数据流向

```mermaid
flowchart TD
  REQ["ModelRequest"] --> RESOLVE["解析 thinking plan 与 system 文本"]
  RESOLVE --> PREP["协议映射 + 序列化请求体一次 + 字节上限检查"]
  PREP -->|超限| CTX["ContextTooLarge，不发送"]
  PREP -->|通过| LOOP["重试循环"]
  LOOP --> POST["POST，Accept: text/event-stream"]
  POST -->|非 2xx| CLS["按状态码与错误体分类"]
  POST -->|2xx 非 SSE| CLS
  POST -->|2xx| SSE["SSE 帧解析"]
  SSE --> ACC["累积文本、工具调用参数、stop_reason、usage"]
  ACC -->|message_stop / [DONE] / finish_reason| DONE{"过滤与空回答检查"}
  DONE -->|"过滤（无论是否带文本）"| CLS
  DONE -->|"非过滤且有文本或工具调用"| OUT["ModelResponse"]
  DONE -->|"非过滤空回答"| CLS
  CLS -->|可重试且预算内| WAIT["退避等待"]
  WAIT --> POST
  CLS -->|不可重试或预算尽| SAN["脱敏后截断 → ModelError"]
  SSE -->|流终止前 EOF/错误| CLS
  CANCEL["CancellationToken"] -.-> POST
  CANCEL -.-> SSE
  CANCEL -.-> WAIT
  DEADLINE["call_total_timeout_s"] -.-> POST
  DEADLINE -.-> SSE
  DEADLINE -.-> WAIT
  SAN --> LOG["model.error"]
  OUT --> DONE_LOG["model.done"]
  OUT --> COREUSE["Turn/Session 统一包装记录 usage 与 ContextMeter"]
```

诊断事件不改变数据流。每次尝试发 `model.request`，重试发 `model.retry`，终止发 `model.error` 或 `model.done`。字段见 [logging.md](../specs/logging.md)。

## 4. 协议适配

`provider` 字段选择 wire protocol，不是供应商品牌。DeepSeek、Ollama、vLLM、LM Studio 都用 `openai-compatible`，只需改 `base_url`。

| provider | 端点 | 认证头 | 终止条件 |
| --- | --- | --- | --- |
| `openai-compatible` | `<base_url>/chat/completions` | `Authorization: Bearer` | `data: [DONE]`，或已收到 `finish_reason` 后流结束 |
| `anthropic` | `<base_url>/v1/messages` | `x-api-key`、`anthropic-version: 2023-06-01` | `message_stop` |

映射规则：

- 系统提示词由调用方通过 `ModelRequest.system` 给出；空串表示不发 system。OpenAI 兼容协议作为首条 `system` 消息，Anthropic 作为顶层 `system` 字段。客户端不保存默认提示词。
- 工具结果：OpenAI 用 `role: tool` 消息；Anthropic 用 `tool_result` 块。同一批的多个结果合并进一条 user 消息，协议不接受拆开。
- 工具参数是流式拼接的 JSON 文本。终止时由两个协议共用的收尾器校验 name/id、拒绝重复 id 并解析参数。空文本按 `{}`。
- 参数解析失败不终止调用。该调用保留在 `tool_calls` 里，`args` 置为 `{}`，`invalid` 写入解析事实；Turn 在写观察时附加纠错提示。Turn 不执行这个调用，下一步模型能看到问题并改正。
- 工具调用缺 `id` 或 `name` 时返回 `Protocol`，不生成不可恢复的 `call_id`。没有 id 无法关联观察，没有 name 无法回放工具声明。
- 同一条响应里出现重复 `id` 时返回 `Protocol`。观察按 `call_id` 关联，重复 id 会让两个调用塌成一个，turn 无法推进。响应结构校验只在协议收尾器执行一次；Turn 按 `Model` 端口合同信任结果。
- Anthropic 要求 `max_tokens`。配置 `max_tokens` 可覆盖，缺省 `8192`。
- OpenAI 兼容端点按 `max_tokens` 发送输出上限；字段名由 `compat.max_tokens_field` 选择 `max_tokens` 或 `max_completion_tokens`。
- OpenAI 兼容端点的 `delta.reasoning_content`（也接受 `delta.reasoning`）累积到 `ModelResponse.reasoning`。`compat.requires_reasoning_content = true` 时，回放 assistant 消息会写 `reasoning_content`；缺失补空串。
- DeepSeek V4 在带 `tools` 的请求中要求回传所有历史 `reasoning_content`；缺失会返回 400。当前 transcript 保存每个 assistant 消息的思维内容，因此工具循环能继续。不带 `tools` 时供应商会忽略该字段。
- Anthropic extended thinking 的 `thinking` / `redacted_thinking` 块和 signature 按原始顺序写入 `ModelResponse.thinking`。回放时放在 assistant content 最前面，后面才是 text 和 tool_use。
- thinking 请求参数由客户端配置 resolver 在每次调用开始时解析成确定的 `ThinkingPlan`：OpenAI 兼容按 `compat.thinking_format` 生成 `reasoning_effort` / `thinking.type` / `enable_thinking`；Anthropic 按 `compat.anthropic_thinking` 生成 `budget_tokens` 或 `output_config.effort`。协议序列化只消费 plan，不再重复校验配置。
- 当前调用关闭 thinking 时，历史 Anthropic thinking 块从请求中省略。thinking 块缺 signature 返回 `Protocol`。
- OpenAI 的 `finish_reason` 与 Anthropic 的 `stop_reason` 只在协议层解析并归一为 `ModelResponse.finish`：`length` / `max_tokens` 映射为 `Truncated`，其余正常结束映射为 `Normal`；`content_filter` / `refusal` 判为过滤。core 不读取原始结束原因字符串。
- 供应商返回 usage 时，OpenAI 认 `prompt_tokens` / `completion_tokens`，也认 `input_tokens` / `output_tokens`；Anthropic 从 `message_start` 与 `message_delta` 合并。两个协议都按字段累积，缺失字段不伪造 0；输入与输出计数都已知时才写入 `ModelResponse.usage`。需要强制 usage 时由 `compat.supports_usage_in_streaming` 打开 `stream_options.include_usage`；默认关闭，避免不支持的端点拒绝请求。
- 端点不给 `finish_reason` 时，`compat.supports_finish_reason = false` 让流结束即视为完成；默认 `true`，流缺少终止事件仍报 `Incomplete`。Anthropic 不支持关闭 `message_stop` 要求。
- 纯工具调用的 assistant 消息默认发 `content: null`。需要空串的端点设 `compat.requires_non_null_assistant_content = true`。
- 响应被供应商过滤（`content_filter` / `refusal`，无论是否带文本）一律返回 `Protocol`，不重试，不交付过滤文本。协议收尾器是响应结构校验的唯一入口：空 `id` / 空 `name`、重复 `id`、非法参数 JSON 在此判定。
- 终止后没有任何文本和工具调用：非过滤情况返回 `Incomplete` 并重试。空回答不会写成最终回答。
- 2xx 响应的 `Content-Type` 存在且不是 `text/event-stream` 时，返回 `Protocol`，不尝试解析。错误提示检查 `base_url`。
- 流内 `error` 事件：OpenAI 按 `error.type` / `error.code` 映射；Anthropic 按 `error.type` 映射。映射结果决定是否重试。

## 5. 重试、超时与取消

- 一次调用开始前完成 thinking plan 解析、协议请求构造与 JSON 序列化；字节上限检查只做一次。重试复用同一份序列化请求体，每次尝试创建新的 SSE parser 与协议累积器。
- 最多 3 次尝试：初始调用加 2 次重试。
- 只有 `RateLimited`、`Network`、`Incomplete`、`Server` 重试。其余错误一次失败即返回。
- 退避是 `500ms × 2^(尝试次数-1)`，加 ±20% 抖动，上限 8 秒。抖动由 `turn_id` 与尝试次数决定，同一 turn 的重试序列可复现。
- 供应商给 `Retry-After` 时优先用它，不额外抖动。支持整数秒与 IMF-fixdate（例如 `Sun, 06 Nov 1994 08:49:37 GMT`）；同样受 8 秒上限约束。
- 若总预算不足以下一次尝试开始（剩余时间不大于退避等待），直接返回总超时，不等待预算耗尽，也不发 `model.retry`。
- `timeout_s` 限制**单次等待**：等待响应头、等待相邻流事件、读取错误体。收到数据后重新计时。
- `call_total_timeout_s` 限制**一次 `Model::complete` 的总墙钟时间**，从进入方法到返回，包含配置解析、准备、所有等待、重试和退避。重试共享这个预算，最坏等待不会变成 3 倍。
- `call_total_timeout_s` 必须不小于 `timeout_s`。相等时配置层给 `CONFIG_RETRY_UNREACHABLE` 告警，因为首次等待可能耗尽重试预算。
- 总预算耗尽返回 `Timeout`，不再重试。已收到的半截文本丢弃，不写入 turn。
- 取消在每个 await 点检查：请求、流读取、错误体读取、退避等待。取消时丢弃连接。
- 模型端把取消归一为 `ModelErrorKind::Cancelled`。Turn 循环把它转成 `TurnError::Cancelled`，不按供应商失败处理。
- 重试重复同一请求。turn 尚未冻结响应，因此重试不会重复写存储。

### 长调用与会话租约

一次模型调用可以超过 60 秒。Turn 在调用期间每 `TTL / 3` 续租；续租失败立即取消模型调用。未完成的 turn 按租约状态上报：丢失或被接管为 `TurnError::Busy`，仅过期未接管或存储错误为 `TurnError::Store`；已完成的结果保留。这样租约不会在长调用中被第二个 worker 接管。续租属于 `agent-core::turn` 与 `agent-store`，不属于本 crate。

## 6. 错误分类

`ModelError` 带 `kind` 与 `message`。`kind` 决定重试。所有供应商来源的错误文本在返回前统一脱敏、截断到 300 字符：先按 api_key（长度 8 及以上）替换为 `[redacted]`，再截断，避免跨截断边界残留密钥前缀。HTTP 错误与流内错误使用同一规则。`message` 只含状态码与供应商 `error.message`；原始响应体不进入 `message`。

`ModelErrorKind::code()` 给出稳定事件码，写入日志，不随文案变化。

| kind | code | 触发 | 可重试 |
| --- | --- | --- | --- |
| `Auth` | `auth` | 401、403、Anthropic 认证错误 | 否 |
| `RateLimited` | `rate_limited` | 429、Anthropic 限流、OpenAI 流内限流 | 是 |
| `Timeout` | `timeout` | 单次等待超时、408、总预算耗尽 | 否 |
| `Network` | `network` | 连接、DNS、传输失败 | 是 |
| `Incomplete` | `incomplete` | 流未到终止事件、空回答 | 是 |
| `Server` | `server` | 5xx、供应商过载 | 是 |
| `Protocol` | `protocol` | 请求无效、响应不符合协议、非 SSE、响应被过滤 | 否 |
| `ContextTooLarge` | `context_too_large` | 请求体超过 `max_request_body_bytes`，或 413，或 400/422 的错误表示上下文超限 | 否 |
| `Cancelled` | `cancelled` | 调用方取消 | 否 |

400/422 的上下文超限分类可读原始错误体：结构化上下文 code/type（含顶层平铺字段）或带上下文限定的说明（context length/window/limit、maximum context、too many tokens、prompt/input too long 等）均命中；保留已测试的 422 `request too large` 兼容。不使用 `exceeds the maximum`、`token limit` 这类宽泛短语，避免把 `max_tokens` 等配置错误误判为上下文超限。413 无条件归一为 `ContextTooLarge`。

非 2xx 的错误体最多读取 64 KiB；超出部分不读，避免异常供应商用超大错误体消耗内存。工具参数不是合法 JSON 不属于 `ModelError`。它随 `ModelResponse.tool_calls[].invalid` 返回，属于可恢复的对话内容，不是调用失败。

## 7. 配置

模型调用配置由 `agent-runtime` 解析为标准 TOML 结构的 `ModelEntryConfig`，再转成 `agent-model::ClientSettings`。`[model.<name>.compat]` 的字段名、未知字段拒绝与默认值由 runtime 的 `CompatConfig` 定义；`ModelCompat` 只保存解析后的能力值。TOML 字段：

| 字段 | 作用 | 所有者 |
| --- | --- | --- |
| `agent.model` | 选中一个 `[model.*]` 条目 | runtime |
| `agent.system_prompt` | 可选。空值使用 `agent-core` 内置指令 | runtime/core |
| `model.<name>.provider` | wire protocol，取值见第 4 节 | client |
| `model.<name>.base_url` | API 根。协议追加自己的路径 | client |
| `model.<name>.model` | 供应商模型 id | client |
| `model.<name>.api_key` | 可选。本地端点可以留空 | client |
| `model.<name>.timeout_s` | 单次等待上限，见第 5 节 | client |
| `model.<name>.call_total_timeout_s` | 一次调用的总时限，包含重试。必须不小于 `timeout_s` | client |
| `model.<name>.max_request_body_bytes` | 请求体字节硬上限；runtime 同时用于上下文/附件预检 | client + context |
| `model.<name>.reasoning` | 模型支持 thinking；关闭时不解析 `reasoning_content` | client |
| `model.<name>.thinking` | 可选 thinking 级别，见第 7.1 节 | client |
| `model.<name>.max_tokens` | 输出 token 上限 | client；与 `context_window` 的交叉约束归 runtime |
| `model.<name>.context_window` | 上下文窗口，token；运行时预算与压缩使用 | runtime/context |
| `model.<name>.input` | 输入模态：`text`、`image`、`audio` | runtime/media |
| `model.<name>.compat` | 端点兼容差异，见第 7.1 节 | client |

`base_url` 不含协议路径。OpenAI 兼容端点需要版本前缀时写进 `base_url`，例如 `https://api.openai.com/v1`。

`ClientSettings::validate()` 是客户端配置约束的唯一实现：provider、URL 形态与凭据策略、模型 id、超时/请求体/输出上限、thinking/compat 组合与映射。runtime 配置校验调用同一函数并映射为现有 `CONFIG_*` 字段错误；`Client::new` 对直接库调用者也调用它。上下文窗口、输入模态、`max_tokens < context_window` 仍由 runtime 校验。静态配置在构造期之后不再重复校验；每次调用只校验动态 thinking 覆盖值。

组合根在 `Agent::open` 中用选中的条目构造客户端。`Agent::complete_once` 复用同一个客户端执行一次性模型调用（`ModelCallPurpose::Utility`），使用调用方给出的 system、单条用户消息与可选 thinking 覆盖，不进入 Turn、存储或事件。系统提示词由 `agent-core::DEFAULT_SYSTEM_PROMPT` 或用户配置解析后写入 `TurnCtx.system_prompt`，调用方在 `ModelRequest.system` 中传递；摘要调用使用 `SUMMARY_SYSTEM_PROMPT`。

### 7.1 模型能力与兼容项

模型差异放在配置里，不写死供应商分支。新增一个 OpenAI 兼容模型时，只改配置。

```toml
[model.deepseek]
provider = "openai-compatible"
base_url = "https://api.deepseek.com"
model = "deepseek-v4-pro"
reasoning = true
thinking = "high"
max_tokens = 384000

[model.deepseek.compat]
requires_reasoning_content = true
thinking_format = "deepseek"
supports_usage_in_streaming = true

[model.deepseek.compat.reasoning_effort_map]
high = "high"
xhigh = "max"
```

Anthropic extended thinking 示例：

```toml
[model.claude]
provider = "anthropic"
base_url = "https://api.anthropic.com"
model = "claude-sonnet-4-5"
reasoning = true
thinking = "high"
max_tokens = 16000

[model.claude.compat]
anthropic_thinking = "budget"

[model.claude.compat.thinking_budget_map]
high = 8192
```

| 字段 | 行为 |
| --- | --- |
| `reasoning` | 是否解析思维内容。关闭时忽略该字段 |
| `thinking` | `off`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max`；缺省用供应商默认 |
| `compat.thinking_format` | OpenAI 兼容：`openai` 发 `reasoning_effort`；`deepseek` 发 `thinking.type` + `reasoning_effort`；`qwen` 发 `enable_thinking`；`zai` 发 `thinking.type` |
| `compat.reasoning_effort_map` | thinking 级别到供应商 effort 的映射；OpenAI 缺项时 enabled 级别用级别字符串，`off` 发 `none`；显式配置 `off` 键时以映射值为准；Anthropic adaptive 用它生成 `output_config.effort` |
| `compat.requires_reasoning_content` | 回放 assistant 时带 `reasoning_content`；缺失补空串。DeepSeek 带 tools 时必须打开 |
| `compat.requires_non_null_assistant_content` | 纯工具调用的 assistant 用 `""` 而不是 `null` |
| `compat.supports_usage_in_streaming` | 发 `stream_options.include_usage` |
| `compat.supports_finish_reason` | 端点是否给 `finish_reason`；`false` 时流结束即完成 |
| `compat.max_tokens_field` | `max_tokens` 或 `max_completion_tokens` |
| `compat.anthropic_thinking` | Anthropic：`budget` 发 `budget_tokens`；`adaptive` 发 `output_config.effort` |
| `compat.thinking_budget_map` | Anthropic budget 模式：thinking 级别到 `budget_tokens` 的映射 |

校验约束：

- `thinking` 除 `off` 外需要 `reasoning = true`。
- OpenAI 兼容协议还需要 `compat.thinking_format`。
- Anthropic budget 模式需要当前级别的 `thinking_budget_map`。预算至少 1024，且小于 `max_tokens`。
- Anthropic adaptive 模式需要 effort 能映射到 `low`/`medium`/`high`/`xhigh`/`max`。
- `requires_reasoning_content` 需要 `reasoning = true`。
- OpenAI-only 的 compat 字段在 Anthropic 下会被拒绝，反之亦然；Anthropic adaptive 模式拒绝非空 `thinking_budget_map`。
- `reasoning_effort_map` 的键必须是合法 thinking 级别。

运行时覆盖：

```text
ModelRequest.thinking
```

`None` 用模型默认值；`Some("off")` 关闭；`Some(level)` 覆盖默认值。Turn 从 `TurnCtx.thinking` 透传。

## 8. 上下文与输入上限

上下文预算与压缩由 `agent-core` 的上下文管理与 `agent-runtime` 编排，见 [context.md](context.md)。`agent-model` 不做压缩，也不修改 transcript。它负责把消息内容块映射到协议：文本、上下文块、图片（base64 图像块）、音频（OpenAI `input_audio`；Anthropic 显式标记不支持）、文件文本与不可视附件说明。附件上限和上下文窗口配置由 runtime/media 负责，不进入 `ClientSettings`。

`agent-model` 保留最后一道输入上限：

- 一次调用开始前序列化 body，得到实际字节数；超过 `max_request_body_bytes` 返回 `ContextTooLarge`，不发请求、不重试。
- 重试复用同一份序列化结果，不重复序列化。
- `ContextTooLarge` 不可重试。调用方可以先压缩上下文；重试/收尾/摘要调用按各自兜底策略处理。
- body 只包含协议需要的字段，不含 HTTP 头、供应商响应、磁盘文件。
- 字节上限是便宜的代理指标，不是 token 上限。模型真实窗口由上下文管理模块判断。
- 供应商返回 413，或返回 400/422 且结构化错误或说明表示上下文超限时，本模块归一为 `ContextTooLarge`；错误文本仍只回显 JSON `message`。

## 9. 诊断事件

本 crate 只发事件，不落盘。事件名、级别与字段由 [logging.md](../specs/logging.md) 定义。约束：

- 事件带 `turn_id`、`step`、`purpose`、`protocol`、`model`。`turn_id` 用于关联与可复现抖动，不进入供应商请求体；`purpose` 只用于诊断，不改变行为。
- 重试事件带 `attempt`、`code`、`status`、`delay_ms`；只有确实开始下一次尝试时才发。
- 错误事件带 `attempts`、`code`、`status`、`retryable`、`elapsed_ms`；任何失败结束都发且只发一次，入口取消/参数校验失败时 `attempts = 0`。
- 完成事件带 `attempts`、`elapsed_ms`、`text_len`、`tool_calls`、`finish`（语义终态）。
- 不记录 prompt、messages、工具参数、api_key、供应商响应体。
- `model.error` 不记录 `message`，因为 message 可能含供应商原文。用 `code`、`status`、`retryable` 定位。
- 默认 `info` 只输出 `model.retry` 与 `model.error`；`model.request` 与 `model.done` 需要 `HIBO_LOG=info,agent_model=debug`。取消时 `model.error` 降为 debug。

## 10. 未处理

| 项 | 原因 |
| --- | --- |
| 费用计算 | `ModelResponse.usage` 已记录 token；价格表属于模型目录与计费，未加入 |
| 视频与 PDF/Office 解析 | 图片走 base64 图像块，文本类文档抽取 UTF-8；视频标记不可视，不做关键帧抽取；PDF/Office 解析未接入 |
| 非流式端点 | 所有支持的协议都要求 `stream: true` |
| 模型目录与能力发现 | 由配置显式给出，不做自动发现 |
| OAuth 与凭据存储 | 只用配置文件中的 api_key |
| 上下文压缩 | 由 `agent-core` 上下文管理与 `agent-runtime` 编排；本模块只做输入上限兜底 |

## 11. 验证

```sh
cargo test -p agent-model
cargo test --workspace
```

集成测试用 loopback stub 服务，覆盖两个协议的请求映射与流累积、429 重试、认证错误不重试、流中断重试、单次超时、总时限、坏工具参数回灌、空回答、内容过滤（含非空过滤响应）、非 SSE 响应、请求体上限、结束原因归一为 `FinishKind`、`reasoning_content` 采集与回放、Anthropic thinking 块与 signature 回放、thinking 参数格式、运行时 thinking 覆盖、`max_tokens` 字段、usage、取消、未知 provider、错误正文脱敏、截断边界脱敏、上下文分类负例、Anthropic 缺 `message_stop` 重试、部分 usage 合并。配置拆分后模型测试不再构造上下文窗口和输入模态字段。

手动验收真实供应商：

```sh
cargo run -p agent-runtime --example live_turn -- --home <dir> --thinking high "你好"
```

`--thinking` 覆盖模型默认级别；省略时用配置默认值，`off` 关闭。需要该 home 的 `config.toml` 里有可用 api_key。日志写入该 home 的 `logs/agent.log`；用 `HIBO_LOG=info,agent_model=debug` 查看每次尝试。turn 与事件写入该 home 的 `data/` 目录。
