# hibo

Rust agent 引擎、语言中立本地 Agent Host（HTTP/SSE），以及 TS/JS、Python、Java 薄客户端。

- Rust SDK：`agent-runtime`（`Agent`、`AgentConfig`、多轮会话与插话）
- 配置与 CLI：`agent-config`（`Config::agent_config()`、`agent-config` 命令）
- 本地 Host：`agent-api`（`hibo`）
- 语言客户端：`sdk/typescript`、`sdk/python`、`sdk/java`
- 协议与架构：[docs/specs/API.md](docs/specs/API.md)、[docs/architecture.md](docs/architecture.md)

## 快速开始

```sh
cargo build -p agent-api
# 需要 ~/.hibo/config.toml（或 --home 指定目录）与可用模型
./target/debug/hibo --home ~/.hibo --workspace .
```

Host 启动后将连接信息写入 `<home>/run/api.json`。各语言 SDK 可读取该文件连接，或使用 `launch` 启动 Host。

## npm 安装

```sh
npm install hibo
```

主包按平台自动安装 `hibo-win32-x64` 或 `hibo-linux-x64` 平台包，`launch: true` 时直接使用平台包内的 `hibo` 二进制。

```ts
import { AgentClient, newClientId } from "hibo";

const client = await AgentClient.connect({ home: process.env.HOME + "/.hibo" });
const session = client.session("my-session");
await session.submitMessage({ clientId: newClientId(), text: "你好" });
for await (const event of session.events()) {
  if (event.type === "turn.ended") {
    console.log(event.data.end);
    break;
  }
}
```

```python
from agent_sdk import AgentClient, new_client_id

client = AgentClient.connect(home="/home/user/.hibo")
session = client.session("my-session")
session.submit_message(new_client_id(), "你好")
for event in session.events():
    if event["type"] == "turn.ended":
        print(event["data"]["end"])
        break
```

Java 客户端位于 `sdk/java`，只依赖 JDK 17 标准库，编译与用法见 `sdk/java/README.md`。

直接调用模型（不创建会话或 Turn）：Host 提供 `POST /v1/complete`，各语言客户端提供 `client.complete(...)`，Rust 提供 `Agent::complete_once`。协议见 [docs/specs/API.md](docs/specs/API.md)。

## 插话语义

- `steer`：运行中在下一个模型调用前并入当前 Turn；Turn 即将结束时成为下一 Turn 首条输入。
- `interrupt`：当前 Turn 收口为 `canceled`，消息成为下一 Turn 首条输入。
- `next_turn`：等当前 Turn 结束后作为下一 Turn 输入。

## 验证

```sh
cargo test --workspace
cargo build -p agent-api
node --test sdk/typescript/test/*.test.mjs
python -m unittest discover -s sdk/python/tests -v
# Java: 编译 sdk/java/src/main/java 与 src/test/java 后运行 com.hiagent.sdk.ClientTest
python test/e2e/cross_language.py
```
