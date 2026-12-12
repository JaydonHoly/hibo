# 日志

## 1. 适用范围

本规范约束进程诊断日志。它不覆盖 Turn 事件日志（`data/turns/`），也不覆盖 UI 事件流。

## 2. 通道

| 通道 | 去向 | 格式 | 用途 |
| --- | --- | --- | --- |
| 控制台 | stderr | 人读；仅 TTY 带颜色 | 开发与终端排障 |
| 文件 | `<home>/logs/agent.log` | 每行一个 JSON 对象 | 事后排查 |
| 轮转 | `<home>/logs/agent.log.<YYYY-MM-DD>` | 同上 | 保留 7 天 |

控制台写 stderr，不占 stdout。stdout 只放命令结果。

## 3. 配置

- 级别由环境变量 `HIP_LOG` 给出，语法同 `EnvFilter`，缺省 `info`。
- `HIP_LOG=off` 关闭全部输出。
- 级别不从 `config.toml` 读取。配置文件损坏时日志仍须可用。
- 不提供 `--log-level`。临时调整时改环境变量。

## 4. 事件

每个事件有稳定的 `event` 名。错误事件另有 `code`、`field`、`fix`。

| event | 级别 | 关键字段 |
| --- | --- | --- |
| `config.home` | info | home, source |
| `config.loaded` | info | path, home, model, created |
| `config.created` | info | path |
| `config.normalized` | info | field, change |
| `config.warning` | warn | code, message, fix |
| `config.error` | error | code, field, fix, path, message |

`code` 稳定，可供脚本匹配。`message` 只供人读。

## 5. 约束

- 不记录 api key。`ModelConfig` 的 `Debug` 输出 `***`。
- 日志目录 `0700`，文件 `0600`（Unix）。
- 目录或文件不可写时降级为仅 stderr，并在 stderr 说明原因。进程不退出。
- 日志不参与状态恢复。Turn 状态只由 `data/turns/` 回放得到。
- 供应商错误响应体不写日志。只记录状态码和重试次数。

## 6. 模块关系

```mermaid
graph LR
  cli["agent-config"] --> log["agent-log"]
  runtime["agent-runtime"] --> log
  api["agent-api（预留）"] -.-> log
  store["agent-store（预留）"] -.-> log
  tools["agent-tools（预留）"] -.-> log
  log --> tracing["tracing / tracing-subscriber"]
  log --> fs["home/logs/"]
```

异常分支：日志初始化失败不阻断启动。调用方只在 stderr 收到一条警告。

## 7. 数据流向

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
```

## 8. 失败语义

| 情况 | 结果 |
| --- | --- |
| 目录不可创建 | `init` 返回 `file=None`，警告进 stderr |
| 文件不可打开 | 同上 |
| 写文件失败 | 该条记录丢弃，进程继续 |
| 当天重启 | 追加到当天文件 |
| 跨天首次写入 | 先轮转，再写新文件 |
| 轮转失败 | 继续写当前文件 |

