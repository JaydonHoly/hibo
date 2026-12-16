# 扩展机制

## 1. 范围

扩展分两类，机制不同：

| 类型 | 运行位置 | 提供什么 | 热加载单位 |
| --- | --- | --- | --- |
| 工具扩展 | 独立进程（sidecar） | 工具、外部集成 | 进程 |
| UI 扩展 | Node BFF 进程内，或沙箱 iframe | 页面、命令、面板 | 模块 |

扩展不进入 Rust 宿主进程。工具扩展崩溃不影响 agent；UI 扩展崩溃只影响页面。

逐条故障、方案与验收见 [risk-register.md](risk-register.md) R9、R10。

## 2. 工具扩展

### 2.1 目录与清单

```text
~/.hibo/extensions/<id>/
  extension.toml
  dist/index.js        # 或任意可执行文件
```

```toml
id = "demo"
version = "0.1.0"
protocol = 1
command = "node"
args = ["dist/index.js"]
cwd = "."

[limits]
concurrency = 4
timeout_s = 60

[[tools]]
name = "demo_lookup"
class = "parallel"      # parallel | exclusive | heavy
description = "按关键字查询"
```

约束：

- `id` 唯一，只含小写字母、数字、连字符。
- 工具名必须匹配 `^[A-Za-z0-9_-]{1,64}$`。这个名字直接进入供应商的 tools 声明，点号和空格会被拒绝。
- `protocol` 是协议版本。宿主只加载支持的主版本；不匹配时拒绝并记录。
- `class` 决定执行配额。`exclusive` 工具必须声明 `key_arg`，用参数值做互斥键。
- `command` 是相对扩展目录的路径或 PATH 中的可执行名。不接受 shell 字符串。

### 2.2 协议

stdio 上的 JSON-RPC 2.0，行分隔。方法集与 MCP 的工具子集兼容：

| 方法 | 方向 | 说明 |
| --- | --- | --- |
| `initialize` | 宿主 → 扩展 | 握手，协商 `protocol`，返回扩展信息 |
| `tools/list` | 宿主 → 扩展 | 返回工具清单，宿主据此刷新注册表 |
| `tools/call` | 宿主 → 扩展 | 执行工具，返回 JSON 结果 |
| `shutdown` | 宿主 → 扩展 | 请求退出，超时后强杀 |

扩展的 stdout 只用于协议；日志写 stderr，由宿主追加到 `~/.hibo/logs/ext-<id>.log`。

### 2.3 生命周期

```text
spawn → initialize → tools/list → ready
                                 │
              reload/崩溃 ───────┤
                                 ↓
                        排空在途调用
                                 ↓
                       shutdown / kill
                                 ↓
                           重新 spawn
```

- 宿主在每次模型调用前读取当前工具清单；扩展重载在下一步生效，不切换在途调用。
- 重载时先启动新进程并握手，成功后再切换注册表；失败保留旧进程。
- 在途调用按 `call_id` 排空，超时后返回可重试错误。
- 扩展内存状态不跨重载保留。需要持久化时由扩展自己写文件，或后续接入宿主 KV。

### 2.4 注册表

`Toolbox::specs()` 与 `class_of()` 每次调用读取当前注册表，`run()` 按名称路由。注册表支持运行时增删，下一步模型调用即可看到新清单。

当前内置注册表在组装后只读；扩展 supervisor 落地时改成可换入换出的注册表，读取点不变。

工具名冲突时拒绝加载新扩展，保留旧版本，并记录错误。禁止同名覆盖。

### 2.5 工具扩展的信任

- 进程边界提供崩溃隔离，不是安全沙箱。扩展以当前用户权限运行。
- 只把 `args` 传给扩展，不传配置、api key、会话历史。
- 扩展清单由用户放置。不自动从网络安装。
- 后续可选 WASM 运行时提供更强隔离，协议不变。

## 3. UI 扩展

### 3.1 目录与清单

```text
web/extensions/<id>/
  package.json
  src/index.ts
```

```json
{
  "id": "demo",
  "pages": [{"path": "/ext/demo", "title": "Demo"}],
  "commands": [{"id": "demo.refresh", "title": "刷新"}]
}
```

BFF 启动时扫描目录，动态 `import()` 扩展入口，注册路由与命令。扩展只能调用 BFF 暴露的 `ctx`：

| 能力 | 说明 |
| --- | --- |
| `ctx.api` | 受限的 Rust API 客户端，注入 token |
| `ctx.log` | 带 `request_id` 的日志 |
| `ctx.bus` | 进程内事件总线，仅 UI 事件 |
| `ctx.storage` | 扩展自己的 KV，命名空间隔离 |

扩展不能直接读 `~/.hibo/data/`，不能拿到模型密钥，不能修改宿主路由。

### 3.2 热加载

- 开发：Vite HMR，保存即生效。
- 生产：`POST /api/extensions/reload` 重新 `import()`，用查询串破坏模块缓存。
- 重载失败保留旧模块；错误进日志与页面提示。
- 页面状态由浏览器持有，重载后重新拉取。

### 3.3 UI 扩展的信任分级

| 级别 | 运行方式 | 隔离 | 适用 |
| --- | --- | --- | --- |
| T0 可信 | BFF 进程内模块 | 无 | 自带扩展、本地开发 |
| T1 沙箱 | 独立 origin 的 iframe | 浏览器同源策略 + CSP | 第三方扩展 |
| T2 独立进程 | 单独 Node/utility 进程 | 进程边界 | 重依赖、可能崩溃的扩展 |

worker_threads 与 `vm` 不是安全边界，不能用于不可信代码。需要进程内隔离时用 `isolated-vm` 或 QuickJS 运行时，代价是 API 受限。

T1 规则，参考 VS Code Webview 的做法：

- iframe 使用独立 origin（独立端口或独立子域），不与宿主同源。
- `sandbox="allow-scripts"`，不加 `allow-same-origin`；脚本运行在不透明 origin。
- 父页面校验 `message` 的 `origin` 与 `source`，只接受白名单方法。
- 子页面设置 CSP：`default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'none'`。
- 数据通过 `postMessage` 请求/响应，不直接暴露 token。
- iframe 资源开销大，只在必要时使用；简单页面用宿主组件。

## 4. 模块关系

```mermaid
graph TD
  A["agent-api"] --> R["agent-runtime"]
  R --> T["agent-tools"]
  T --> REG["动态注册表"]
  REG -->|stdio JSON-RPC| E1["工具扩展 A"]
  REG -->|stdio JSON-RPC| E2["工具扩展 B"]
  N["Node BFF"] --> U1["UI 扩展 T0（进程内）"]
  N --> U2["UI 扩展 T1（iframe）"]
  U1 -->|受限 API| A
  U2 -->|postMessage| N
  S["扩展 supervisor"] --> REG
  S -->|watch / 重启| E1
```

异常分支：握手失败或版本不匹配时，supervisor 保留上一版并记录；没有上一版时该扩展的工具不可用，其他工具不受影响。

## 5. 数据流

```mermaid
flowchart LR
  M["模型 tool_calls"] --> TB["Toolbox.run"]
  TB --> REG["注册表快照"]
  REG -->|call_id, args| P["扩展进程"]
  P -->|result / error| REG
  REG --> TB
  TB --> ST["Store.append 观察"]
  W["manifest 变化"] --> SUP["supervisor"]
  SUP -->|先起新进程| P2["新扩展进程"]
  P2 -->|initialize 成功| REG
  SUP -->|失败| KEEP["保留旧进程"]
```

## 6. 失败语义

| 情况 | 行为 |
| --- | --- |
| 扩展启动失败 | 记录错误；该扩展工具不可用；turn 继续 |
| 握手版本不匹配 | 拒绝加载；保留上一版 |
| 调用中超时 | 返回可重试错误；不自动重发 |
| 调用中进程死亡 | 返回可重试错误；下次调用前重启 |
| 清单损坏 | 跳过该扩展；其余扩展正常 |
| 工具重名 | 拒绝新扩展；记录冲突双方 |
| UI 扩展入口抛错 | 保留旧模块；页面显示错误提示 |
| T1 iframe 无响应 | 超时后卸载 iframe，不影响宿主 |

## 7. 分阶段

| 阶段 | 内容 |
| --- | --- |
| P0 | 工具扩展：清单、协议、注册表、单目录 supervisor |
| P1 | 重载排空、版本回滚、调用超时 |
| P2 | UI 扩展 T0：路由、命令、热重载 |
| P3 | UI 扩展 T1：独立 origin、iframe、消息桥 |
| P4 | 可选 WASM 运行时 |

## 8. 参考

- MCP 规范（工具与 JSON-RPC 形状）: https://modelcontextprotocol.io/specification
- VS Code Webview（iframe、CSP、消息传递）: https://code.visualstudio.com/api/extension-guides/webview
- MDN `iframe sandbox`: https://developer.mozilla.org/en-US/docs/Web/HTML/Reference/Elements/iframe
- `isolated-vm`: https://github.com/laverdet/isolated-vm
- `quickjs-emscripten`: https://github.com/justjake/quickjs-emscripten
