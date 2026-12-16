# Web 前端服务与进程模型

## 1. 范围与决策

前端采用浏览器应用，由 Node BFF 提供页面与代理。Rust 提供 agent 服务。不使用 GPUI，不嵌入 WebView。

当前实现已提供语言中立的本地 Agent Host（`agent-host`，`agent-api`）与 TS/JS、Python、Java 薄客户端。本文档中的 BFF 后续可以直接消费 TS SDK，不需要另写一套代理和 SSE 转发逻辑。协议合同以 [API.md](../specs/API.md) 为准。

| 决策 | 取值 |
| --- | --- |
| 后端 | Rust，`agent-api`（axum） |
| 前端 | Node BFF（Fastify）+ 浏览器（Vite + React + TS） |
| 通信 | HTTP + SSE，仅 loopback |
| 认证 | 启动时生成的 Bearer token，只在 Rust 与 Node 之间 |
| 配置 | 唯一用户文件 `~/.hip/config.toml`，Rust 解析 |
| 进程 | Rust 启动器为父进程，Node 为子进程 |

### 1.1 已否决的方案

| 方案 | 否决原因 |
| --- | --- |
| GPUI 原生 UI | 前端要求 HTML/CSS/JS；GPUI 无 Node 绑定，页面只能声明式渲染 |
| Tauri | 使用系统 WebView，与“不用 WebView”冲突 |
| Electron | 自带 Chromium，本质是浏览器应用；留作后续桌面打包选项 |
| 后端改 Node | 现有 Rust 服务已实现并测试；后端不是瓶颈，重写不增加能力 |
| 浏览器直连 Rust | token 会进入浏览器；跨域与 DNS rebinding 面更大 |
| 固定 Rust 端口 | 多实例冲突；先探测再绑定存在 TOCTOU 竞态 |

逐条故障、方案与验收见 [risk-register.md](risk-register.md)。

## 2. 拓扑

```mermaid
graph TD
  B["浏览器"] -->|HTTP + SSE| N["Node BFF"]
  N -->|静态资源| B
  N -->|HTTP + SSE, Bearer| A["agent-api（Rust）"]
  A --> R["agent-runtime"]
  R --> S["agent-store"]
  R --> M["agent-model"]
  R --> T["agent-tools"]
  T --> X["工具扩展 sidecar"]
  N --> U["UI 扩展模块"]
  L["启动器 hi-agent"] -->|子进程| N
  L -->|同进程| A
  L -->|写| F["~/.hip/run/api.json"]
  N -->|读| F
```

关键边界：

- 浏览器不直连 Rust，不持有 token。
- Node 不读 `data/`，不写 turn 状态。
- Rust 不提供静态资源，不认识 HTML。

## 3. 职责与状态

| 组件 | 拥有 | 禁止 |
| --- | --- | --- |
| 浏览器 | 渲染、输入、连接状态、UI 偏好 | 直连 Rust、持久化会话 |
| Node BFF | 静态资源、代理、SSE 转发、UI 扩展注册表 | 领域状态、turns 文件、模型密钥 |
| Rust 服务 | 会话、turn、事件、租约、并发配额 | HTML、UI 路由 |
| 启动器 | 进程生命周期、端口、token、锁 | 业务逻辑 |

`agent-store` 仍是 turn 状态的唯一所有者。BFF 的缓存是派生数据，可随时丢弃。

## 4. 配置

唯一用户配置文件是 `~/.hip/config.toml`，新增 `[web]` 段：

```toml
[web]
port = 8788
open_browser = true
```

该段在 P0 落地时加入 `config.example.toml`。当前模板尚未包含。

当前 schema 也不含监听地址字段。Rust 监听 loopback 临时端口，不读配置。配置合同见 [config.md](../specs/config.md)。

### 4.1 Node 为什么不直接读 config.toml

文件仍叫 `config.toml`，但解析器只有一个：Rust。Rust 校验后通过环境变量把 Node 需要的值传下去。

| 理由 | 说明 |
| --- | --- |
| 单一 schema 所有者 | 上限、错误码、fix 文案已经在 Rust 实现，不在 Node 重写 |
| 秘密隔离 | `config.toml` 含明文 api key。Node 解析整份文件就会看到密钥 |
| 单一热加载路径 | 配置变化只由 Rust 处理，避免两个进程各自缓存 |
| 依赖更少 | Node 不引入 TOML 解析器和第二套校验 |
| 错误一致 | 用户只看到一种配置错误格式 |

代价：Node 不能脱离 Rust 独立启动。开发模式用缺省值和环境变量覆盖，不读用户配置。

如果将来坚持让 Node 直接读文件，需要接受：两份 schema、两套错误文案、Node 能读到密钥。当前不采用。

### 4.2 传递的环境变量

| 变量 | 内容 |
| --- | --- |
| `HIP_HOME` | 配置根 |
| `HIP_API_URL` | `http://127.0.0.1:<port>` |
| `HIP_API_TOKEN` | Bearer token |
| `HIP_WEB_PORT` | 期望监听端口 |
| `HIP_WEB_OPEN_BROWSER` | `1` / `0` |
| `HIP_LOG_DIR` | 日志目录，Node 写 `web.log` |

Node 缺少必需变量时拒绝启动，并打印缺失项。开发模式例外：`pnpm dev` 提供缺省值。

## 5. 进程模型

### 5.1 启动顺序

1. 启动器解析 `--home`，初始化日志。
2. 获取 `~/.hip/run/agent.lock` 排他锁。已有实例时打印提示并退出。
3. Windows：创建 Job Object，设置 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`，把启动器自身加入。
4. 加载并校验配置。
5. `agent-api` 绑定 `127.0.0.1:0`，取得实际端口。
6. 生成 32 字节随机 token。
7. 原子写入 `run/api.json`：`{version, pid, port, token, started_at}`，权限 `0600`。
8. 启动 Node 子进程，传入环境变量；stdout/stderr 追加到 `logs/web.console.log`。
9. 轮询 Node 的 `/healthz`，10 秒内未就绪则记录失败并重启一次。
10. 按配置打开浏览器。
11. 进入监管循环：Node 退出后按 1s、2s、4s、8s、16s、30s 退避重启；连续 5 次失败后停止并记录。

### 5.2 为什么 Rust 是父进程

- agent 状态比 UI 状态重要。Node 崩溃只影响页面，重启即可恢复；反之会中断 turn。
- 退出顺序可控：先停 Node，再停 API，最后释放锁。
- Windows Job Object 以启动器为根，能一次回收整棵进程树。

### 5.3 孤儿进程与进程树

Windows 没有 POSIX 进程组语义。正确做法是 Job Object：

- `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`：最后一个 job 句柄关闭时，内核终止 job 内全部进程，包括孙进程。
- 启动器崩溃时句柄由内核关闭，Node 与工具进程一并回收。
- Rust 侧使用 `win32job` crate；Node 子进程创建后自动继承 job。
- 参考：Cargo 用同样机制保证 rustc 子进程不残留；Node 生态的 `@seydx/win-job` 说明 Node 默认 job 允许孙进程脱离，需要显式 job。

POSIX：

- 启动器 `setsid` 建立进程组；退出时向 `-pgid` 发 `SIGTERM`，超时后 `SIGKILL`。
- Node 用 `detached: true` 启动时同样形成独立进程组，但本项目由启动器统一管理，Node 不再自行派生。

禁止双头监管：Node 不启动 Rust，Rust 不依赖 Node 存活。

### 5.4 关闭顺序

1. 停止接受新连接。
2. 向 Node 发终止信号，等待 10 秒。
3. 关闭 job / 进程组。
4. 删除 `run/api.json`，释放锁。

未完成的 turn 不强行完成。租约 TTL 到期后可恢复，事件日志保证回放。

### 5.5 故障矩阵

| 故障 | 结果 |
| --- | --- |
| Node 崩溃 | 启动器重启 Node；turn 继续；浏览器 SSE 重连后拉快照 |
| Rust 崩溃 | 启动器进程消失，job 关闭，Node 被内核回收；浏览器显示断开 |
| 浏览器关闭 | turn 继续；重新打开后从快照与 `seq` 恢复 |
| 启动器被强杀 | Job Object 回收整棵树；下次启动检测到陈旧 `api.json` 并覆盖 |
| 锁被占用 | 新实例退出，提示已有实例与端口 |

## 6. 端口与发现

### 6.1 Rust 端口

绑定 `127.0.0.1:0`，由内核分配空闲端口，避免冲突与 TOCTOU 竞态。实际端口写入 `run/api.json`，同时通过 `HIP_API_URL` 传给 Node。

不采用固定端口：多个工作区、多个实例会冲突；也不采用先探测再绑定，探测与绑定之间存在竞态。

### 6.2 Node 端口

缺省 `8788`，来自 `[web].port`。被占用时依次尝试 `+1` 到 `+10`，记录实际端口，并用实际端口打开浏览器。

`get-port` 之类库适合“先找空闲端口再启动”的场景；本项目直接 `listen` 并读取实际端口，少一次竞态。参考 `get-port` 的用法说明。

端口变化会改变浏览器 origin，本地存储与 cookie 不跨端口共享。这是可接受代价：本地单用户，页面状态可从 Rust 重建。

### 6.3 命名管道

Rust 与 Node 都在本机，理论上可用命名管道或 Unix socket 替代 TCP。当前不采用：

- 浏览器只能访问 TCP，Node 对外仍需端口。
- Windows 命名管道接入 hyper/axum 需要额外平台代码。
- loopback + token 已满足本地安全边界。

作为后续优化保留，不改变 API 合同。

## 7. BFF 规则

BFF 是“为这一个前端服务的边缘层”，只做组合与转发。参考 Sam Newman 的 BFF 模式：一个体验一个 BFF，不做通用网关。

允许：

- 提供静态资源与前端路由回退。
- 把 `/api/*` 转发到 Rust，注入 token 与 `X-Request-Id`。
- 原样转发 SSE，不聚合、不改写事件。
- 加载 UI 扩展模块，注册页面与命令。
- 保存 UI 偏好到浏览器 `localStorage`，不存服务端。

禁止：

- 读写 `~/.hip/data/`。
- 缓存 turn、消息、工具结果。
- 调用模型供应商。
- 重新实现 turn 状态机、重试或配额。
- 在 BFF 内合并多个 turn 的事件流。

客户端缓存（React Query 等）是派生数据：收到 SSE 事件时失效或更新，重连时以 `GET /v1/turns/{id}` 为准。

## 8. SSE 转发

- Node 用流式 HTTP 客户端连接 Rust，边收边写响应。
- 关闭该路由的压缩与缓冲；设置 `Cache-Control: no-cache`、`X-Accel-Buffering: no`。
- 浏览器断开时，只中止到 Rust 的上游请求，不取消 turn。
- 心跳由 Rust 发注释行，Node 原样透传。
- 断线重连由浏览器 `EventSource` 负责，带 `Last-Event-ID`；Node 不保存事件。

## 9. 安全

| 面 | 措施 |
| --- | --- |
| 网络 | Rust 与 Node 都只绑 loopback；拒绝 `0.0.0.0` |
| 认证 | Rust 校验 Bearer token，常数时间比较 |
| 浏览器会话 | 同源；无跨域；不向浏览器下发 token |
| DNS rebinding | Node 校验 `Host` 属于 `localhost` / `127.0.0.1` 与本端口 |
| CSRF | 无 cookie 认证；写请求要求 `Content-Type: application/json` 并校验 `Origin` |
| XSS | CSP：`default-src 'self'`；禁止远程脚本；Markdown 渲染禁用原始 HTML |
| 扩展 | 默认可信进程内加载；第三方扩展走沙箱 iframe，见扩展设计 |
| 密钥 | 只在 Rust 内存与 `config.toml`；日志与 API 不返回 |

## 10. 数据流

```mermaid
flowchart LR
  U["用户输入"] --> B["浏览器"]
  B -->|POST /api/...| N["Node BFF"]
  N -->|POST /v1/... + token| A["agent-api"]
  A --> R["Runtime.run_turn"]
  R --> S["Store"]
  R --> M["Model"]
  R --> T["Toolbox"]
  M -->|事件| A
  T -->|事件| A
  A -->|SSE| N
  N -->|SSE 透传| B
  B -->|断线重连 + Last-Event-ID| N
  N -->|重放请求| A
```

异常分支：

- Rust 返回 409：BFF 原样返回，浏览器改为订阅已有 turn。
- SSE 中断：浏览器重连；服务端从 `Last-Event-ID` 续发；缺口由快照补齐。
- Node 重启：浏览器重连失败后重试，恢复后拉快照。

## 11. 分阶段

| 阶段 | 交付 |
| --- | --- |
| P0 | `agent-api` 骨架（health、tools、messages、SSE、EchoModel）、启动器、Node 代理、最小聊天页 |
| P1 | `agent-model` 真实 provider、取消、错误码（已交付）；`agent-api` 接入 |
| P2 | 快照与续传、多会话、历史回放 |
| P3 | 工具扩展 sidecar、UI 扩展加载与热重载 |
| P4 | 打包、孤儿清理验收、日志关联 |

## 12. 验证

- 启动后 `run/api.json` 存在且权限正确；重复启动被锁拒绝。
- 强杀启动器后，Node 与工具进程在 5 秒内消失（Windows 用任务管理器核对）。
- 端口被占用时 Node 顺延并打印实际端口。
- 关闭浏览器再打开，turn 继续且历史完整。
- 断开 SSE 5 秒后恢复，事件序号连续。
- Node 崩溃后自动重启，turn 不受影响。

## 13. 参考

- Windows Job Objects: https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects
- `win32job` Rust crate: https://docs.rs/win32job/latest/win32job/
- Cargo 的 job 实现: https://github.com/rust-lang/cargo/blob/master/src/cargo/util/job.rs
- `@seydx/win-job`（Node Job Object）: https://www.npmjs.com/package/@seydx/win-job
- `get-port`: https://github.com/sindresorhus/get-port
- BFF 模式: https://samnewman.io/patterns/architectural/bff/

