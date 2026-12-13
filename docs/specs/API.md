# HTTP 与 SSE API

## 1. 适用范围

本规范约束 Rust agent 服务对 Node BFF 暴露的 HTTP 合同。浏览器不直接调用本 API。

版本：`v1`。路径前缀 `/v1`。只有本文件定义的入口是公开合同。

## 2. 传输与认证

- 协议：HTTP/1.1，JSON UTF-8，SSE 用于事件流。
- 绑定：`127.0.0.1:<port>`，端口由启动时分配，写入运行时文件。
- 认证：每个请求带 `Authorization: Bearer <token>`。token 每次启动随机生成，写入 `~/.hip/run/api.json`（`0600`）。
- 拒绝非 loopback 来源和错误 token。返回 `401`，不区分“无 token”和“token 错”。
- 请求可带 `X-Request-Id`。响应原样回显；没有时服务端生成。日志用同一个 id 关联 Rust 与 Node。
- 时间戳：RFC 3339，UTC。ID：不透明字符串。

## 3. 资源

| 资源 | 说明 |
| --- | --- |
| Session | 会话。一个会话同一时刻最多一个 running turn |
| Turn | 一次用户输入到最终回答 |
| Event | Turn 内的有序事件，`seq` 从 1 递增 |
| Tool | 已注册工具的名称与执行类 |

Turn 状态：`running`、`completed`、`failed`、`canceled`。

## 4. 端点

### `GET /health`

无需认证。返回进程存活与版本。

```json
{"status":"ok","version":"0.1.0","uptime_s":42}
```

### `GET /v1/info`

```json
{"version":"0.1.0","model":"deepseek","tools":12,"home":"/home/u/.hip"}
```

不返回 api key、base_url 或任何配置原文。

### `GET /v1/tools`

```json
{"tools":[{"name":"read_file","class":"parallel","description":"..."}]}
```

`class` 取值：`parallel`、`exclusive`、`heavy`。

### `POST /v1/sessions`

请求：`{"title":"可选"}`。返回 `201`：

```json
{"id":"s_...","title":"...","created_at":"2026-12-13T00:00:00Z"}
```

### `GET /v1/sessions`

```json
{"sessions":[{"id":"s_...","title":"...","updated_at":"..."}]}
```

按 `updated_at` 倒序。

### `GET /v1/sessions/{id}/turns`

```json
{"turns":[{"id":"t_...","status":"completed","steps":3,"started_at":"...","ended_at":"..."}]}
```

### `POST /v1/sessions/{id}/messages`

提交一条用户消息，异步执行。请求：

```json
{"text":"...","client_id":"b7f2...","thinking":"high"}
```

- `client_id` 是幂等键，由客户端为每次用户意图生成。同一 `(session_id, client_id)` 重复提交返回同一个 `turn_id`，不新建 turn。
- `thinking` 可选，覆盖模型默认 thinking 级别。取值 `off`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`。省略时用 `config.toml` 的模型默认值；`off` 关闭。
- `thinking` 不合法返回 `400`，错误码 `invalid_argument`。
- 成功返回 `202`：`{"turn_id":"t_...","accepted_at":"..."}`。
- 会话已有 running turn：`409`，错误码 `busy`，响应带 `turn_id`，客户端应改为订阅该 turn。
- `text` 上限 256 KiB；请求体上限 1 MiB。

### `GET /v1/turns/{id}`

快照，用于重连或刷新页面后重建状态。

```json
{"id":"t_...","session_id":"s_...","status":"running","steps":2,
 "messages":[{"role":"assistant","text":"..."}],"next_seq":17}
```

`messages` 是已冻结的对话内容，不包含未完成的流式片段。

### `GET /v1/turns/{id}/events`

两种表示，由 `Accept` 决定：

- `Accept: application/json`：返回 `{"next_seq":17,"events":[<envelope>...]}`，用于回放。`after` 查询参数指定从哪个 `seq` 之后开始，缺省 0。
- `Accept: text/event-stream`：订阅实时事件流，见第 5 节。

### `POST /v1/turns/{id}/cancel`

请求取消。返回 `202`：

```json
{"turn_id":"t_...","status":"running"}
```

幂等：turn 已结束时返回 `200` 和当前状态，不报错。

## 5. SSE 合同

请求：

```text
GET /v1/turns/{id}/events
Accept: text/event-stream
Last-Event-ID: 16
```

响应头：

```text
Content-Type: text/event-stream
Cache-Control: no-cache
X-Accel-Buffering: no
```

事件格式：

```text
id: 17
event: model.delta
data: {"v":1,"seq":17,"ts":"2026-12-13T00:00:01Z","type":"model.delta","data":{"text":"你"}}

```

规则：

- `id` 等于 `seq`。客户端断线重连时带 `Last-Event-ID`，服务端从下一个 `seq` 继续。
- 心跳是注释行 `: ping`，每 15 秒一次。心跳不占 `seq`，不影响续传。
- 同一 turn 的 `seq` 严格递增，不跳号，不重用。
- 未知 `type` 由客户端忽略，不报错。这是前向兼容要求。
- 单条事件编码后上限 256 KiB；超出时截断 `data` 字段并置 `"truncated":true`。

### 事件类型

| type | data |
| --- | --- |
| `turn.started` | `{"turn_id":"...","session_id":"..."}` |
| `model.delta` | `{"text":"..."}` |
| `model.done` | `{"usage":{"input_tokens":0,"output_tokens":0}}`，字段可选；来自供应商返回的 token 用量，未返回时省略 |
| `tool.call` | `{"call_id":"...","name":"...","args":{...}}`，`args` 超过 8 KiB 时截断并标记；`invalid` 可选，表示参数解析失败，该调用不会执行 |
| `tool.result` | `{"call_id":"...","ok":true,"preview":"..."}` |
| `turn.done` | `{"text":"...","steps":3}` |
| `turn.error` | `{"code":"model_error","model_code":"context_too_large","message":"...","retryable":false}`，`model_code` 可选 |

`turn.done` 与 `turn.error` 二者之一必定是最后一条事件。

## 6. 错误

```json
{"error":{"code":"busy","message":"...","retryable":false,"request_id":"..."}}
```

| HTTP | code | 含义 |
| --- | --- | --- |
| 400 | `invalid_argument` | 参数不合法 |
| 401 | `unauthorized` | token 缺失或错误 |
| 404 | `not_found` | 资源不存在 |
| 409 | `busy` | 会话已有 running turn |
| 413 | `payload_too_large` | 请求体或事件超过上限 |
| 500 | `internal` | 未分类错误 |
| 502 | `model_error` | 供应商调用失败 |
| 504 | `model_timeout` | 供应商超时 |

`retryable` 是服务端判断。客户端不得自行推断。

`turn.error.model_code` 取值为模型错误码：`auth`、`rate_limited`、`timeout`、`network`、`incomplete`、`server`、`protocol`、`context_too_large`、`cancelled`。异步 turn 在返回 `202` 后才发生模型错误，错误通过 `turn.error` 送达，不再改变 HTTP 状态。若实现同步预检，`context_too_large` 用 `413`，`timeout` 用 `504`，其余模型错误用 `502`。

## 7. 幂等与重试

- `POST messages` 必须带 `client_id`。重试使用同一个值。
- `POST cancel` 幂等。
- `GET` 无副作用。
- 服务端在写入 turn 之前先持久化 `client_id` 映射。进程崩溃后重试仍返回同一个 `turn_id`。
- 客户端不得为同一次用户意图生成新的 `client_id`。

## 8. 并发与配额

- 单会话单 running turn：由 Store 租约保证。
- 全局并发由 `agent-core::Executor` 的配额控制，不在本层限制。
- SSE 每 turn 一个订阅者即可；多订阅者由 BFF 合并，不由本服务扇出。

## 9. 兼容性

- `v1` 内只做加法：新增端点、可选字段、事件类型。
- 删除字段、改变字段含义、改变状态机 → `/v2`。
- 客户端必须忽略未知字段和未知事件类型。
- `seq` 语义、幂等键语义、错误码语义属于稳定合同。

## 10. 安全边界

- 只绑 loopback。启动时校验绑定地址，拒绝 `0.0.0.0`。
- token 只出现在 Rust 与 Node 之间，不下发浏览器。
- 不返回配置原文、api key、供应商响应体。
- 请求体先限长再解析。
