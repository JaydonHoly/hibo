# 本地 Agent Host 协议

## 1. 适用范围

本规范约束本地 Agent Host（`hibo`，`agent-api` crate）对 TS/JS、Python、Java 等语言客户端暴露的 HTTP/JSON + SSE 合同。

Host 只负责协议转换、调度和进程生命周期。会话元数据（标题、创建/更新时间、列表、权限）归宿主应用，不在本协议内。SDK 接收宿主给出的 `SessionId`，负责该会话内的多轮 Turn 执行、输入收件箱、插话、终态与事件。

当前为开发版，不承诺向后兼容；只有本文件定义的入口是公开合同。

## 2. 进程与发现

- Host 绑定 `127.0.0.1:<port>`，端口由内核分配。拒绝非 loopback 绑定。
- 每个 home 只允许一个 Host 实例，使用 `<home>/run/agent.lock` 排他锁。
- 启动时原子写入 `<home>/run/api.json`（Unix `0600`）：
  ```json
  {"pid":123,"port":54321,"home":"...","workspace":"...","started_at":"..."}
  ```
- 请求不带认证信息；安全边界只有 loopback 绑定。
- 配置由 Rust 的 `agent-config` 解析。语言客户端不读取 `config.toml`，不接触模型 api key。
- 客户端可以读取 `api.json` 连接已有 Host，也可以启动随 SDK 分发的 Host 二进制。

## 3. 资源与状态

- **Session**：宿主分配的 `SessionId`。Host 按需创建执行状态；不提供会话创建、标题、列表。
- **Message**：用户输入。进入会话收件箱，持久化并分配 `message_id` 和会话内 `seq`。
- **Turn**：一次用户消息驱动的执行单元。同一会话同时最多一个运行中的 Turn。
- **Event**：持久公共事件（带 `seq`）或实时增量（`model.delta`、`tool.output.delta`，`seq: null`、不重放）。
- Turn 状态：`running`、`completed`、`canceled`、`failed`。可恢复错误产生 `turn.blocked` 事件，Turn 保持 `running` 且可恢复。

投递语义 `delivery`：

| 取值 | 空闲 | Turn 运行中 | Turn 正好结束 |
| --- | --- | --- | --- |
| `steer`（默认） | 作为下一 Turn 首条输入 | 在下一个模型调用前的安全点并入当前 Turn | 作为下一 Turn 首条输入 |
| `interrupt` | 作为下一 Turn 首条输入 | 取消当前 Turn（`canceled`），消息成为下一 Turn 首条输入 | 作为下一 Turn 首条输入 |
| `next_turn` | 作为下一 Turn 首条输入 | 等当前 Turn 自然结束后作为下一 Turn 首条输入 | 同左 |

## 4. 端点

### `GET /health`

```json
{"status":"ok"}
```

### `POST /complete`

一次性模型补全。使用当前配置的模型与凭据，不创建会话、Turn、事件或任何持久数据，也不加载 Agent 系统提示词、工具、附件或会话历史。

请求：

```json
{"system":"给出简短标题","prompt":"...","thinking":"off"}
```

- `prompt` 必填且非空白；缺失、非字符串或空白返回 `400 invalid_argument`。
- `system` 可选，字符串；缺省为空表示不发送系统提示词。
- `thinking` 可选，字符串；取值同模型配置的 thinking 级别。缺省用模型默认值，`off` 关闭 thinking。非法或不适用于当前模型的取值返回 `400 invalid_argument`。
- 未知字段忽略。

返回 `200`：

```json
{
  "text":"...",
  "finish":"normal",
  "usage":{"input_tokens":10,"output_tokens":3}
}
```

- `finish` 为 `normal` 或 `truncated`。
- 供应商未返回用量时 `usage` 为 `null`。
- 请求不幂等，不带重试去重键；每次请求执行一次补全（模型客户端内部按配置重试）。
- 模型调用失败直接返回错误，不写会话事件。HTTP 状态见第 6 节。

### `POST /attachments`

上传附件原始字节。请求头：

- `Content-Type`：媒体类型，缺省 `application/octet-stream`
- `X-File-Name`：显示名

返回 `201`：

```json
{"id":"att_...","name":"notes.txt","media_type":"text/plain","size":12}
```

附件按内容寻址，重复上传幂等。消息通过 `attachments` 引用 `id`。

### `POST /sessions/{session_id}/messages`

请求：

```json
{
  "text": "...",
  "attachments": ["att_..."],
  "delivery": "steer",
  "client_id": "3f0e..."
}
```

返回 `202`：

```json
{"message_id":"m_...","seq":12}
```

规则：

- `client_id` 可选。省略时 Host 生成新值，不做幂等去重；提供时同一 `(session_id, client_id)` 且输入指纹相同返回同一个 `message_id`，输入不同返回 `409 idempotency_conflict`。
- `attachments` 可选，字符串数组。
- 消息先持久化到收件箱，再返回。运行中提交不会返回 `busy`。
- 输入为空（无文本且无附件）返回 `400`。
- Host 在消息接受后进行调度；`session_id` 不要求事先创建。

### `POST /sessions/{session_id}/cancel`

取消当前活跃 Turn，不附加新消息。幂等。返回 `202`：

```json
{"status":"running"}
```

`status` 取值：`running`（已触发取消，等待终态事件）、`canceled`、`completed`、`failed`、`idle`。

### `POST /sessions/{session_id}/resume`

唤醒调度器，恢复 `blocked` 的可恢复 Turn 或处理待消费输入。幂等。返回 `202`：

```json
{"accepted":true}
```

### `GET /sessions/{session_id}`

会话执行快照，用于刷新和断线重连。不包含标题等会话元数据。

```json
{
  "turns":[
    {
      "turn_id":"t_...",
      "status":"completed",
      "text":"...",
      "usage":{"input_tokens":10,"output_tokens":3}
    }
  ],
  "blocked": null
}
```

`turns[].status` 取 `running`、`completed`、`canceled`、`failed`。`turns[].usage` 缺失时为 `null`。`blocked` 非空时为 `{"turn_id","code","message","retryable"}`。

### `GET /sessions/{session_id}/events`

两种表示，由 `Accept` 决定：

- `Accept: application/json`：返回 `{"events":[<envelope>...]}`。查询参数 `after` / `cursor` 或请求头 `Last-Event-ID` 指定序号之后的持久事件，缺省 0。
- `Accept: text/event-stream`：订阅实时事件。先回放 `after` 之后的持久事件，再追加新事件与模型增量，每 15 秒发送 `: ping` 注释。使用 HTTP chunked 传输。
- 查询参数 `turn_id` 可选，只返回该 Turn 的事件。

### `DELETE /sessions/{session_id}`

清理该会话的全部 SDK 执行数据（Turn 日志、收件箱、公共事件、摘要、Skill 激活、租约等），返回 `204`。宿主删除会话时调用。附件 artifact 按 TTL 清理。

## 5. 事件格式

事件信封：

```json
{
  "seq": 12,
  "type": "turn.ended",
  "ts": "2026-12-16T05:00:01.000Z",
  "turn_id": "t_...",
  "data": {"status":"completed","reason":"complete","text":"...","usage":{"input_tokens":10,"output_tokens":3}}
}
```

持久事件类型（`type` 点号分隔，`data` 字段为 snake_case）：

| type | 说明 |
| --- | --- |
| `message.accepted` | 消息进入收件箱 |
| `input.consumed` | 消息被消费：作为 Turn 初始输入（`kind=initial`）或并入运行中 Turn（`kind=steer`，带 `step`） |
| `turn.started` | 新 Turn 开始，带 `trigger_message_id` |
| `model.committed` | 模型响应已冻结：`step`、`finish`、`usage`、`text`、`tool_calls` |
| `tool.call` | 模型发起工具调用 |
| `tool.result` | 工具观察写入：`ok`、可选 `code`、`preview` |
| `turn.compacted` | 上下文压缩 |
| `turn.blocked` | 可恢复错误（非终态）：`code`、`message`、`retryable` |
| `turn.ended` | Turn 终态：`status`、`text`、`usage`（缺失时为 `null`），可选 `reason`、`code`、`message` |

实时增量 `model.delta`：

```json
{
  "seq": null,
  "type": "model.delta",
  "ts": "...",
  "turn_id": "t_...",
  "data": {"turn_id":"t_...","step":0,"attempt":1,"text":"你"}
}
```

实时增量 `tool.output.delta` 用于实时渲染工具输出：

```json
{
  "seq": null,
  "type": "tool.output.delta",
  "ts": "...",
  "turn_id": "t_...",
  "data": {
    "turn_id": "t_...",
    "step": 0,
    "call_id": "call_1",
    "stream": "stdout",
    "text": "building...\n"
  }
}
```

字段：`turn_id` 为 Turn 标识；`step` 为工具批所在步；`call_id` 对应 `tool.call` 与 `tool.result`；`stream` 取值 `stdout` 或 `stderr`；`text` 是增量文本片段。

生命周期与规则：

- 顺序：模型冻结后先写该批各调用的 `tool.call`；执行期间发送同 `call_id` 的若干 `tool.output.delta`；结果写入后发送该 `call_id` 唯一的 `tool.result`。增量不晚于同调用的 `tool.result`，`tool.result` 之后不再发送该调用的增量。
- 并发：同一批多个工具可交错输出。客户端按 `turn_id`、`step`、`call_id` 归属，按 `stream` 分类，按到达顺序拼接 `text`。
- 最终结果：增量只表示进度。最终结果仍由 `tool.result` 的 `ok`、可选 `code`、`preview` 表达；shell 的完整输出仍在其结果引用的 artifact 中。
- 发送频率与截断：shell 每从 stdout/stderr 管道读到一段就发送一段增量，单段最多 16 KiB；不做定时合并或节流。只发送实际写入前台输出日志的字节（上限 8 MiB）；超出上限的输出继续排空但不写入也不发送。文本按 UTF-8 增量解码，非法字节替换为 U+FFFD。
- 取消、超时与失败：不发送单独的结束增量事件，`tool.result` 是唯一终态。取消时已发送的片段保留，之后不再发送；被取消的调用写 `tool.result`（`ok=false`、`code="cancelled"`）。执行器硬超时写 `code="timeout"`；shell 在调用时限内自行返回的超时结果按其 JSON 结果写入 `tool.result` 与 `preview`。参数非法或执行前失败没有增量，只有 `tool.call` 与 `tool.result`。
- 持久化与重放：`tool.output.delta` 不持久化、不重放，SSE 帧不带 `id`。断线重连只回放持久事件；重连期间未收到的增量不补发。

规则：

- 持久事件的 `seq` 为会话内单调递增的数字序号，写入时分配并落盘。SSE 的 `id` 等于 `seq`。
- `model.delta` 不持久化、不重放。`attempt` 变化代表重试，旧 attempt 的片段作废。只有成功并冻结的响应进入 Turn 状态与后续上下文。
- `tool.output.delta` 不持久化、不重放，只作实时进度。SSE 的 `event` 行与事件 `type` 一致；实时增量帧没有 `id`。
- 断线重连：客户端先取快照，再按 `seq` 回放持久事件，然后继续接收实时增量。
- 未知 `type` 和未知字段由客户端忽略。

`turn.ended` 的 `data` 形状：

```json
{"status":"completed","reason":"complete","text":"...","usage":{"input_tokens":10,"output_tokens":3}}
{"status":"canceled","text":"...","usage":null}
{"status":"failed","code":"auth","message":"...","text":"...","usage":null}
```

`reason` 取值：`complete`、`truncated`、`step_limit`、`context_exhausted`。

## 6. 错误

```json
{"error":{"code":"busy","message":"...","retryable":true,"request_id":"..."}}
```

| HTTP | code | 含义 |
| --- | --- | --- |
| 400 | `invalid_argument` | 参数不合法 |
| 404 | `not_found` | 资源或端点不存在 |
| 409 | `idempotency_conflict` | 同一 `client_id` 复用不同输入 |
| 409 | `busy` | 会话被其他执行者持有 |
| 413 | `payload_too_large` | 请求体超限 |
| 413 | `context_too_large` | 模型请求体或上下文超限 |
| 429 | `rate_limited` | 模型供应商限流 |
| 500 | `storage_error` / `internal` / `configuration_error` | 内部或存储错误 |
| 502 | `auth` / `network` / `incomplete` / `server` / `protocol` | 模型调用失败 |
| 504 | `timeout` | 模型调用超时 |

`retryable` 是服务端判断。异步 Turn 的模型/执行错误在 `202` 之后通过事件送达，不改变 HTTP 状态。

## 7. 幂等与顺序

- `POST messages` 的 `client_id` 可选；提供时用于幂等重试，重试必须复用同一值。
- `POST /complete` 不幂等；每次请求执行一次模型补全。
- 附件按内容寻址幂等。
- `cancel`、`resume`、`GET` 幂等。
- 输入按收件箱 `seq` 顺序处理。每一条消息恰好被消费一次：作为某 Turn 初始输入，或作为 `steer` 并入某 Turn。
- `Interrupt` 先持久化再触发取消；崩溃恢复时不会继续执行被中断的旧 Turn。

## 8. 安全边界

- 只绑定 loopback。不提供请求认证；本机进程与浏览器页面都能访问 Host。
- 配置与模型密钥只由 Rust 读取，不进入响应、事件或日志。
- 请求体先限长再解析（Host 上限 32 MiB；附件另受模型能力上限约束）。
- Host 在宿主进程权限下执行工具；`workspace` 不是权限边界。需要隔离或审批的使用方在宿主进程中限制工具或运行在独立环境。

## 9. 兼容性

- 当前为开发版，接口不承诺向后兼容；允许直接调整字段、语义和端点。
- 客户端仍应忽略未知字段和未知事件类型。
