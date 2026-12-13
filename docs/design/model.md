# 模型客户端

## 1. 范围

`agent-model` 实现 [`Model`](../../agent/core/src/ports.rs) 端口。一次调用把 transcript 与工具声明发给供应商，把流式响应累积成一个 `ModelResponse`。

本模块负责：协议映射、鉴权头、SSE 解析、超时、重试、取消。
本模块不负责：持久化、诊断日志、HTTP API、模型目录、计费。
依赖方向：包内只依赖 `agent-core`。`agent-runtime` 在组合根构造 `Client`。

## 2. 模块关系

```mermaid
graph TD
  CFG["config.toml"] --> RT["agent-runtime"]
  RT -->|ModelSettings + system_prompt| MC["agent-model::Client"]
  MC --> CORE["agent-core：Model / ToolSpec / ModelError"]
  CORE --> TURN["Turn 循环"]
  MC -->|HTTPS + SSE| OA["OpenAI 兼容端点"]
  MC -->|HTTPS + SSE| AN["Anthropic Messages"]
```

异常分支：

- `provider` 不在支持列表：`Client::new` 返回 `Protocol` 错误，不发请求。
- 供应商非 2xx：读响应体，按状态码分类。
- 流在终止事件前结束：`Incomplete`，可重试。
- 取消：`Cancelled`，不重试。

## 3. 数据流向

```mermaid
flowchart TD
  IN["消息 + ToolSpec"] --> MAP["协议映射：system、历史、工具声明"]
  MAP --> POST["POST，Accept: text/event-stream"]
  POST -->|非 2xx| CLS["按状态码分类"]
  POST -->|2xx| SSE["SSE 帧解析"]
  SSE --> ACC["累积文本与工具调用参数"]
  ACC -->|终止事件| OUT["ModelResponse"]
  ACC -->|流中断| CLS
  CLS -->|可重试且未达上限| WAIT["退避等待"]
  WAIT --> POST
  CLS -->|不可重试或已达上限| ERR["ModelError"]
  CANCEL["CancellationToken"] -.-> POST
  CANCEL -.-> SSE
  CANCEL -.-> WAIT
  TIMEOUT["timeout_s"] -.-> POST
  TIMEOUT -.-> SSE
```

## 4. 协议适配

`provider` 字段选择 wire protocol，不是供应商品牌。DeepSeek、Ollama、vLLM、LM Studio 都用 `openai-compatible`，只需改 `base_url`。

| provider | 端点 | 认证头 | 终止条件 |
| --- | --- | --- | --- |
| `openai-compatible` | `<base_url>/chat/completions` | `Authorization: Bearer` | `data: [DONE]`，或已收到 `finish_reason` 后流结束 |
| `anthropic` | `<base_url>/v1/messages` | `x-api-key`、`anthropic-version: 2023-06-01` | `message_stop` |

映射规则：

- 系统提示词在 OpenAI 中作为首条 `system` 消息，在 Anthropic 中是顶层 `system` 字段。
- 工具结果：OpenAI 用 `role: tool` 消息；Anthropic 用 `tool_result` 块。同一批的多个结果合并进一条 user 消息，协议不接受拆开。
- 工具参数是流式拼接的 JSON 文本。终止时解析。空文本按 `{}`。解析失败返回 `Protocol`。
- 工具调用缺 `id` 或 `name` 时返回 `Protocol`，不生成不可恢复的 `call_id`。
- Anthropic 要求 `max_tokens`。配置没有该项，当前固定 `8192`。

## 5. 重试、超时与取消

- 最多 3 次尝试：初始调用加 2 次重试。
- 只有 `RateLimited`、`Network`、`Incomplete`、`Server` 重试。其余错误一次失败即返回。
- 退避是 `500ms × 2^(尝试次数-1)`，上限 8 秒。供应商给 `Retry-After` 时用它，同样受上限约束。
- `timeout_s` 限制等待响应头，以及相邻流事件之间的间隔。它不限制整段回答的时长。
- 取消在每个 await 点检查：请求、流读取、退避等待。取消时丢弃连接。
- 模型端把取消归一为 `ModelErrorKind::Cancelled`。Turn 循环把它转成 `TurnError::Cancelled`，不按供应商失败处理。
- 重试重复同一请求。turn 尚未冻结响应，因此重试不会重复写存储。

## 6. 错误分类

`ModelError` 带 `kind` 与 `message`。`kind` 决定重试。`message` 只含状态码与供应商 `error.message`；原始响应体不进入 `message`，api_key（长度 8 及以上）在返回前替换为 `[redacted]`。

| kind | 触发 | 可重试 |
| --- | --- | --- |
| `Auth` | 401、403、Anthropic 认证错误 | 否 |
| `RateLimited` | 429、Anthropic 限流 | 是 |
| `Timeout` | 超过 `timeout_s`、408 | 否 |
| `Network` | 连接、DNS、传输失败 | 是 |
| `Incomplete` | 流未到终止事件 | 是 |
| `Server` | 5xx、Anthropic 过载 | 是 |
| `Protocol` | 请求无效、响应不符合协议 | 否 |
| `Cancelled` | 调用方取消 | 否 |

## 7. 配置

| 字段 | 作用 |
| --- | --- |
| `agent.model` | 选中一个 `[model.*]` 条目 |
| `agent.system_prompt` | 可选。空值使用内置指令 |
| `model.<name>.provider` | wire protocol，取值见第 4 节 |
| `model.<name>.base_url` | API 根。协议追加自己的路径 |
| `model.<name>.model` | 供应商模型 id |
| `model.<name>.api_key` | 可选。本地端点可以留空 |
| `model.<name>.timeout_s` | 见第 5 节 |

`base_url` 不含协议路径。OpenAI 兼容端点需要版本前缀时写进 `base_url`，例如 `https://api.openai.com/v1`。

组合根用 `agent-runtime::build_model` 从选中的条目构造客户端。系统提示词为空时使用内置指令。

## 8. 未处理

| 项 | 原因 |
| --- | --- |
| usage 与费用 | `ModelResponse` 尚无字段，API 的 `model.done` 可后补 |
| thinking/reasoning 回传 | 当前 transcript 不保存思维块 |
| 图片输入 | 工具与消息类型只有文本 |
| 非流式端点 | 所有支持的协议都要求 `stream: true` |
| 模型目录与能力发现 | 由配置显式给出 |
| OAuth 与凭据存储 | 只用配置文件中的 api_key |
| 每个模型的 `max_tokens` | Anthropic 固定 8192，后续随模型目录加入 |
| 租约续期 | 模型调用可超过 store 的 60s 租约；接入 agent-api 前补心跳，见 [agent-loop-concurrency.md](agent-loop-concurrency.md) |

## 9. 验证

```sh
cargo test -p agent-model
```

集成测试用 loopback stub 服务，覆盖两个协议的请求映射与流累积、429 重试、认证错误不重试、流中断重试、超时、取消、未知 provider、错误正文脱敏。

手动验收真实供应商：

```sh
cargo run -p agent-runtime --example live_turn -- --home <dir> "你好"
```

需要该 home 的 `config.toml` 里有可用 api_key。turn 与事件写入该 home 的 `data/` 目录。
