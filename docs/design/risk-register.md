# 风险与解决方案

## 1. 使用规则

- 每条风险包含：触发条件、方案、被否方案、验收、落点章节。
- 方案改变架构时，先改 [architecture.md](../architecture.md)，再改本文件。
- 已批准但未实现的决定标注“已批准”。
- 未处理的风险集中列在第 7 节，不隐藏。

## 2. 进程与生命周期

### R1 孤儿进程

**触发**：启动器崩溃、被强杀、断电后重启。Node 或工具扩展仍在运行，占用端口与文件。

**方案**：

1. 启动器是唯一监管者。Node 不启动 Rust，Rust 不依赖 Node 存活。
2. Windows：
   - 启动器创建 Job Object，设置 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`。
   - 把启动器自身加入 job。之后创建的 Node 与工具进程自动继承。
   - 启动器崩溃时内核关闭最后一个句柄，整棵树被终止。
   - 不依赖 Node 自带的 child job：它允许孙进程 breakaway。
3. POSIX：
   - 启动器用 `setsid` 建立进程组。
   - 关闭时向 `-pgid` 发 `SIGTERM`，10 秒后 `SIGKILL`。
4. 下次启动覆盖陈旧的 `run/api.json`，重新生成端口。

**被否**：

- 只用 pid 文件杀进程：pid 会复用，可能杀错。
- 依赖 Node `tree-kill`：启动器已死时无人调用它。
- 双头监管：两边都可能重启对方，形成风暴。

**参考**：

- Microsoft Job Objects: https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects
- `win32job`: https://docs.rs/win32job/latest/win32job/
- Cargo 的 job 实现: https://github.com/rust-lang/cargo/blob/master/src/cargo/util/job.rs
- `@seydx/win-job`: https://www.npmjs.com/package/@seydx/win-job
- `node-tree-kill`: https://github.com/pkrumins/node-tree-kill

**验收**：

- 强杀启动器后 5 秒内 Node 与工具进程消失，端口释放。
- 强杀 Node 后启动器自动重启它，turn 不中断。
- 第二个实例被锁拒绝，不产生第二棵进程树。

**落点**：[web.md](web.md) §5。

### R2 端口冲突与 TOCTOU

**触发**：固定端口被其他进程占用；先探测再绑定之间端口被抢。

**方案**：

1. Rust 绑定 `127.0.0.1:0`，由内核分配端口，绑定时即确定，不存在探测与绑定之间的竞态。
2. 实际端口原子写入 `run/api.json`：临时文件 + rename，权限 `0600`。
3. Node 从 `HIP_API_URL` 取得端口；自身 `listen` 后读取实际地址。
4. Node 缺省端口来自 `[web].port`。被占用时依次尝试 `+1` 到 `+10`，记录并打印实际端口。
5. 浏览器使用 Node 实际端口；端口变化导致 origin 变化，页面状态从 Rust 重建。

**被否**：

- Rust 固定端口：多实例冲突。
- 先 `get-port` 再 `listen`：两步之间仍有竞态；`get-port` 适合必须先知道端口的场景，本项目不需要。
- 命名管道：浏览器不能连；Rust↔Node 的管道化留作后续优化。

**参考**：

- `get-port`: https://github.com/sindresorhus/get-port
- Node `server.address()`: https://nodejs.org/api/net.html#serveraddress

**验收**：

- 占用 8788 启动，Node 顺延并打印实际端口。
- 同时启动两个实例，第二个被锁拒绝，不抢占端口。
- `run/api.json` 内容与监听端口一致。

**落点**：[web.md](web.md) §6。

### R3 Node 启动失败与重启风暴

**触发**：Node 依赖缺失、端口全被占用、扩展模块语法错误。

**方案**：

1. 启动器等待 Node `/healthz`，10 秒超时。
2. 失败按 1s、2s、4s、8s、16s、30s 退避重启。
3. 连续 5 次失败后停止，日志记录原因，保留浏览器错误页。
4. 成功运行 60 秒后重置退避计数。
5. Node 自身错误写 `web.log`，启动器只记录退出码与信号。

**验收**：

- 删除 Node 入口文件后启动，10 秒内给出明确错误，不静默挂起。
- 恢复文件后重启，服务可用。

**落点**：[web.md](web.md) §5.1、[logging.md](../specs/logging.md)。

### R4 两进程日志分裂

**触发**：Rust 与 Node 各写各的文件，排障时无法串联。

**方案**：

1. BFF 为每个 `/api/*` 请求生成 `request_id`，通过 `X-Request-Id` 传给 Rust。
2. Rust 日志与错误响应回显同一个 id。
3. 两个进程写不同文件：`agent.log`、`web.log`，禁止多写者。
4. 同一请求可在两个文件按 `request_id` 检索。

**验收**：

- 触发一次 500，两个日志中都能用同一 `request_id` 找到记录。
- 并发 100 个请求，`request_id` 不重复。

**落点**：[logging.md](../specs/logging.md) §5。

## 3. 状态与一致性

### R5 BFF 复制状态

**触发**：BFF 为提速缓存 turn 或消息，或多个进程写同一份数据。

**方案**：

1. BFF 不持有领域状态。它只代理、转发 SSE、提供静态资源。
2. 客户端缓存是派生数据。收到 SSE 事件时更新或失效。
3. 重连或刷新时调用 `GET /v1/turns/{id}` 拉快照，以 Rust 为准。
4. turn 的唯一写者是 `agent-store`。BFF 不读 `data/`，不写 turn 文件。
5. BFF 不实现重试、配额、状态机。

**被否**：

- BFF 缓存 turn：两个真相源，失效逻辑复杂。
- 浏览器直连 Rust：跨域与 DNS rebinding 面变大。

**参考**：

- Sam Newman, Backends For Frontends: https://samnewman.io/patterns/architectural/bff/

**验收**：

- turn 执行中杀掉 Node，turn 继续完成。
- Node 重启后浏览器刷新，历史与当前状态完整。
- 断网期间产生的事件，重连后无丢失、无重复。

**落点**：[web.md](web.md) §7、[API.md](../specs/API.md) §5。

### R6 SSE 缓冲与断线

**触发**：代理压缩或缓冲、网络中断、页面休眠。

**方案**：

1. Node 转发时关闭压缩与缓冲，设置 `Cache-Control: no-cache`、`X-Accel-Buffering: no`。
2. 每条事件带 `id`（等于 `seq`），心跳用注释行，不占序号。
3. 浏览器 `EventSource` 自动重连，带 `Last-Event-ID`。
4. Rust 从下一个 `seq` 续发；缺口由快照补齐。
5. 浏览器断开时只中止上游请求，不取消 turn。

**验收**：

- 断开 5 秒再恢复，事件序号连续，无重复。
- 页面休眠 60 秒后恢复，仍能拿到当前状态。
- 通过 Node 代理的流式输出没有整段延迟。

**落点**：[web.md](web.md) §8、[API.md](../specs/API.md) §5。

### R7 重复提交与丢请求

**触发**：用户重复点击、网络重试、BFF 在转发后崩溃。

**方案**：

1. 客户端为每次用户意图生成 `client_id`。
2. Rust 在执行前持久化 `(session_id, client_id) → turn_id` 映射。
3. 重复提交返回同一个 `turn_id`，不新建 turn。
4. 取消幂等；turn 已结束时返回当前状态。

**验收**：

- 同一 `client_id` 连续提交两次，只产生一个 turn。
- 在映射写入后、执行前杀掉 Rust，重启后重试仍返回同一个 turn。

**落点**：[API.md](../specs/API.md) §7。

## 4. 安全与信任

### R8 本机端口未认证访问与 DNS rebinding

**触发**：恶意网页通过 DNS rebinding 或直接扫描端口访问本机 Host。

**方案**：

1. Rust 只绑 loopback，拒绝 `0.0.0.0`。
2. 开发版不提供请求认证，这是已知取舍；需要恢复边界时改用命名管道/Unix socket 或重新加注认证。
3. Node 校验 `Host` 必须是 `localhost` / `127.0.0.1` 加当前端口。
4. 写请求要求 `Content-Type: application/json` 并校验 `Origin`。
5. 不使用 cookie 认证，减少 CSRF 面。
6. 页面 CSP：`default-src 'self'`，禁止远程脚本，Markdown 禁用原始 HTML。

**参考**：

- OWASP DNS Rebinding: https://owasp.org/www-community/attacks/DNS_Rebinding

**验收**：

- 当前直接访问 Rust Host 无 Host/Origin 校验，属于已接受的开发版边界。
- Node BFF 实现后：伪造 `Host` 返回 403，跨源页面无法读取 API 响应。

**落点**：[web.md](web.md) §9。

### R9 UI 扩展不可信

**触发**：加载第三方扩展页面，扩展尝试读取宿主数据。

**方案**：

1. 分级：T0 进程内（仅自带）、T1 独立 origin 的 sandbox iframe（第三方）、T2 独立进程（重依赖）。
2. T1：
   - iframe 使用独立 origin（独立端口或子域），不与宿主同源。
   - `sandbox="allow-scripts"`，不加 `allow-same-origin`。
   - 子页面 CSP 默认拒绝所有来源，只允许自身脚本。
   - 父子只通过 `postMessage` 通信，校验 `origin` 与 `source`。
   - 消息带请求 id，只接受白名单方法；超时卸载 iframe。
3. 不使用 `vm2`：已停止维护且多次出现逃逸。
4. `worker_threads` 与 `vm` 不是安全边界；需要进程内隔离时用 `isolated-vm` 或 QuickJS。

**参考**：

- VS Code Webview: https://code.visualstudio.com/api/extension-guides/webview
- MDN iframe sandbox: https://developer.mozilla.org/en-US/docs/Web/HTML/Reference/Elements/iframe
- `isolated-vm`: https://github.com/laverdet/isolated-vm
- `quickjs-emscripten`: https://github.com/justjake/quickjs-emscripten

**验收**：

- T1 扩展无法读取宿主 DOM 与 cookie。
- 扩展脚本死循环时，宿主页面仍可操作，iframe 被卸载。
- 扩展请求未声明的方法被拒绝并记录。

**落点**：[extensions.md](extensions.md) §3.3。

### R10 工具扩展越权

**触发**：扩展进程读取环境变量、配置文件或会话数据。

**方案**：

1. 扩展以当前用户权限运行，进程边界只提供崩溃隔离，不提供安全隔离。
2. 只通过协议传 `args`，不传配置、api key、会话历史。
3. 子进程环境变量最小化：不传模型密钥。
4. 清单由用户放置，不自动从网络安装。
5. stdout 只走协议，stderr 写独立日志文件。
6. 调用超时后返回可重试错误，不自动重发。

**验收**：

- 扩展进程环境中不存在模型密钥。
- 扩展崩溃或死循环不影响 agent 其他工具与 turn。
- 超时调用返回 `retryable`，由调用方决定重试。

**落点**：[extensions.md](extensions.md) §2。

## 5. 配置与运维

### R11 配置分裂

**触发**：Rust 与 Node 各读一份配置，schema 与错误文案不一致。

**方案（已批准）**：

1. 唯一用户文件是 `~/.hibo/config.toml`，含 `[web]` 段。
2. Rust 是唯一解析器与校验器。
3. Node 接收解析后的环境变量，不读 TOML，不接触 api key。
4. 开发模式用缺省值，不读用户配置。

**验收**：

- 配置错误只出现一种格式与一套错误码。
- Node 环境变量中没有 api key。
- 修改 `[web].port` 后重启生效，Node 不缓存旧值。

**落点**：[web.md](web.md) §4、[config.md](../specs/config.md)。

### R12 单实例与陈旧运行时文件

**触发**：上次异常退出留下 `run/api.json` 或锁文件。

**方案**：

1. `run/agent.lock` 使用排他文件锁，进程死亡时由操作系统释放。
2. 启动时尝试加锁；失败则打印已有实例并退出。
3. 加锁成功后无条件覆盖 `run/api.json`，不信任旧内容。
4. 覆盖使用临时文件 + rename，避免读到半截 JSON。

**验收**：

- 强杀后再次启动成功，不因陈旧文件失败。
- 两个实例同时启动，只有一个进入服务状态。

**落点**：[web.md](web.md) §5.1、§6。

### R13 版本不匹配

**触发**：Rust、Node、扩展协议版本不一致。

**方案**：

1. `run/api.json` 带 `version`。
2. Node 启动时调用 `GET /v1/info`，主版本不匹配则显示错误页，不进入服务。
3. 工具扩展清单声明 `protocol` 主版本；不支持时拒绝加载。
4. `v1` 内只做加法，见 [API.md](../specs/API.md) §9。

**验收**：

- 伪造不兼容版本，Node 显示明确错误，不白屏。
- 扩展协议不匹配时，其他扩展仍可用。

**落点**：[API.md](../specs/API.md) §9、[extensions.md](extensions.md) §2.1。

## 6. 汇总

| ID | 风险 | 方案摘要 | 验收要点 |
| --- | --- | --- | --- |
| R1 | 孤儿进程 | Windows Job Object kill-on-close；POSIX 进程组 | 强杀后无残留 |
| R2 | 端口冲突 | Rust `bind(0)` + 运行时文件；Node 顺延 | 占用后仍可启动 |
| R3 | 重启风暴 | 退避 + 上限 + 健康重置 | 失败有明确错误 |
| R4 | 日志分裂 | `request_id` 跨进程 | 两边可检索同一 id |
| R5 | BFF 复制状态 | 无领域状态 + 快照对齐 | 杀 Node 不丢 turn |
| R6 | SSE 断线 | 序号 + Last-Event-ID + 快照 | 断 5 秒无重复 |
| R7 | 重复提交 | `client_id` 幂等 | 两次提交一个 turn |
| R8 | 本机端口未认证访问 | loopback + 后续认证或 OS 级通道 | Host/Origin 校验生效 |
| R9 | UI 扩展不可信 | 独立 origin sandbox iframe | 读不到宿主数据 |
| R10 | 工具扩展越权 | 最小环境 + 只传 args | 环境无模型密钥 |
| R11 | 配置分裂 | Rust 唯一解析器 | 一种错误格式 |
| R12 | 陈旧运行时文件 | 锁 + 原子覆盖 | 二次启动正常 |
| R13 | 版本不匹配 | 主版本校验 | 明确错误页 |

## 7. 未处理的风险

以下风险明确不在当前范围。出现时重新评估，不默默假设已解决。

| 风险 | 原因 |
| --- | --- |
| 多用户与远程访问 | 当前只支持本机单用户，loopback 是边界；开发版未启用认证 |
| 扩展签名与供应链 | 扩展由用户手动放置，不做自动安装与签名校验 |
| macOS 进程组细节 | 当前只在 Windows 验证；macOS 上线前补 |
| Windows ACL 继承 | 配置文件依赖用户目录默认权限，未显式设 ACL |
| 本机任意进程与浏览器页面 | 开发版 Host 不校验认证，本机进程与网页均可访问 Host |
| 断电导致 JSONL 尾部损坏 | 回放容错策略在 store 层另定，本文件不假设 |

