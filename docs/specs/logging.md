# 日志

## 1. 适用范围

本规范约束进程诊断日志。它不覆盖 Turn 事件日志（`data/turns/`），也不覆盖 UI 事件流。

## 2. 通道

| 通道 | 去向 | 格式 | 用途 |
| --- | --- | --- | --- |
| 控制台 | stderr | 人读；仅 TTY 带颜色 | 开发与终端排障 |
| Rust 文件 | `<home>/logs/agent.log` | 每行一个 JSON 对象 | 事后排查 |
| Rust 轮转 | `<home>/logs/agent.log.<YYYY-MM-DD>` | 同上 | 保留 7 天 |
| Node 文件 | `<home>/logs/web.log` | 每行一个 JSON 对象 | BFF 与前端排障 |
| Node 轮转 | `<home>/logs/web.log.<YYYY-MM-DD>` | 同上 | 保留 7 天 |

两个进程写不同文件。同一文件不允许多写者，否则轮转会互相破坏。

控制台写 stderr，不占 stdout。stdout 只放命令结果。

## 3. 配置

- Rust 级别由 `HIBO_LOG` 给出，语法同 `EnvFilter`，缺省 `info`。
- Node 级别由 `HIBO_LOG` 给出，取值 `trace|debug|info|warn|error|off`，缺省 `info`。
- `HIBO_LOG=off` 关闭全部输出。
- 级别不从 `config.toml` 读取。配置文件损坏时日志仍须可用。
- 不提供 `--log-level`。临时调整时改环境变量。

## 4. 事件

每个事件有稳定的 `event` 名。错误事件另有 `code`、`field`、`fix`。

| event | 进程 | 级别 | 关键字段 |
| --- | --- | --- | --- |
| `config.home` | Rust | info | home, source |
| `config.loaded` | Rust | info | path, home, model, created |
| `config.created` | Rust | info | path |
| `config.normalized` | Rust | info | field, change |
| `config.warning` | Rust | warn | code, message, fix |
| `config.error` | Rust | error | code, field, fix, path, message |
| `launcher.start` | Rust | info | pid, web_port, api_port |
| `launcher.restart` | Rust | warn | attempt, reason |
| `http.request` | Node | info | method, path, status, duration_ms |
| `proxy.error` | Node | error | code, upstream_status |
| `sse.open` | Node | info | turn_id, last_event_id |
| `sse.close` | Node | info | turn_id, reason |
| `ext.load` | Node | info | id, version |
| `ext.reload` | Node | warn | id, ok, error |
| `model.request` | Rust | debug | turn_id, step, purpose, protocol, model, attempt |
| `model.retry` | Rust | warn | turn_id, step, purpose, protocol, model, attempt, code, status, delay_ms |
| `model.error` | Rust | error | turn_id, step, purpose, protocol, model, attempts, code, status, retryable, elapsed_ms |
| `model.done` | Rust | debug | turn_id, step, purpose, protocol, model, attempts, elapsed_ms, text_len, tool_calls, finish |
| `context.usage` | Rust | debug | turn_id, step, purpose, estimated, input_tokens, output_tokens, ratio |
| `context.warning` | Rust | warn | turn_id, step, projected, available, ratio, reason（可选） |
| `context.compact` | Rust | warn | turn_id, step, kept_from_step, projected, available, payload, body_limit |
| `context.degrade` | Rust | warn | turn_id, step, 各组件截断/省略计数与名称、notices_omitted |
| `context.memory_failed` | Rust | warn | turn_id, step, error |
| `context.exhausted` | Rust | warn | turn_id, step, reason, projected, available；请求体分支另带 payload, body_limit |

`code` 稳定，可供脚本匹配。`message` 只供人读。配置/校验错误另有 `field` 与 `fix`；`model.error` 用 `code`、`status`、`retryable` 定位，不带 `field`/`fix`。取消不是失败；`model.error` 在 `code=cancelled` 时降为 `debug`。`purpose` 取值 `step`、`rewrite`、`wrap_up`、`summary`、`utility`，只用于诊断；`model.retry` 只在确实会开始下一次尝试时发出；`model.error` 在任何失败结束时发出一次，入口校验失败或调用尚未尝试时 `attempts` 为 0。

## 5. 关联字段

跨进程排障依赖三个字段：

| 字段 | 来源 | 说明 |
| --- | --- | --- |
| `request_id` | BFF 生成，或透传客户端值 | 每个浏览器请求一个；Rust 原样回显 |
| `turn_id` | Rust | turn 的稳定标识 |
| `seq` | Rust | 事件序号，仅用于 SSE 连接诊断 |

规则：

- BFF 为每个 `/api/*` 请求生成 `request_id`，通过 `X-Request-Id` 传给 Rust。
- Rust 日志与错误响应都带 `request_id`。
- `model.*` 事件带 `turn_id`，不带 `request_id`。Turn 内的模型调用使用所属 turn 的标识；`/v1/complete` 的直接调用使用 `complete-<pid>-<seq>` 诊断标识，不写 Turn 或事件日志。
- SSE 连接只在打开、关闭、错误时记录，不为每条事件写日志。
- 同一 `request_id` 在两个文件中可检索到对应记录。

## 6. 约束

- 不记录 api key、token、供应商响应体。
- 配置解析错误只写位置与原因，不写配置原文。api_key 的值脱敏。见 [config.md](config.md)。
- 不默认记录用户消息、prompt、工具参数原文。需要时用 `HIBO_LOG=debug` 临时打开，且只在本机。
- `model.*` 事件只记录元数据：协议、模型 id、调用用途与步数、尝试次数、错误码、状态码、耗时、文本长度、工具调用数、结束原因。不记录 prompt、messages、工具参数、供应商响应体。
- `model.error` 不记录 `message`，因为 message 可能含供应商原文。用 `code`、`status`、`retryable` 定位。
- 日志目录 `0700`，文件 `0600`（Unix）。
- 目录或文件不可写时降级为仅 stderr，并在 stderr 说明原因。进程不退出。
- 日志不参与状态恢复。Turn 状态只由 `data/turns/` 回放得到。
- Node 不把日志写到 `agent.log`；Rust 不写 `web.log`。

## 7. 模块关系

```mermaid
graph LR
  cli["agent-config"] --> log["agent-log"]
  runtime["agent-runtime"] --> log
  model["agent-model"] -.->|tracing 事件| log
  api["agent-api（预留）"] -.-> log
  web["Node BFF（预留）"] -.-> weblog["pino → web.log"]
  web -.->|X-Request-Id| api
  log --> tracing["tracing / tracing-subscriber"]
  log --> fs["home/logs/agent.log"]
  weblog --> wfs["home/logs/web.log"]
```

异常分支：日志初始化失败不阻断启动。调用方只在 stderr 收到一条警告。

## 8. 数据流向

```mermaid
flowchart TD
  H["resolve_home"] --> INIT["agent_log::init(home)"]
  INIT --> MK["打开或创建 logs/agent.log"]
  MK -->|失败| STDERR["仅 stderr + 警告"]
  MK -->|成功| SUB["注册 subscriber：stderr + 文件"]
  SUB --> EV["tracing 事件"]
  EV --> C["stderr（人读）"]
  EV --> F["agent.log（JSON 行）"]
  F -->|日期变化| ROT["重命名为 agent.log.DATE"]
  ROT --> PRUNE["删除 7 天前的轮转文件"]
  ROT --> F
  R["浏览器请求"] --> N["Node BFF"]
  N -->|request_id| A["Rust 日志"]
  N --> W["web.log（JSON 行）"]
  W -->|日期变化| WROT["轮转，保留 7 天"]
```

## 9. 失败语义

| 情况 | 结果 |
| --- | --- |
| 目录不可创建 | `init` 返回 `file=None`，警告进 stderr |
| 文件不可打开 | 同上 |
| 写文件失败 | 该条记录丢弃，进程继续 |
| 当天重启 | 追加到当天文件 |
| 跨天首次写入 | 先轮转，再写新文件 |
| 轮转失败 | 继续写当前文件 |
| Node 日志目录不可写 | 仅 stderr；BFF 继续服务 |
| request_id 缺失 | Rust 自行生成，并回显 |

