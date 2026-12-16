# @hi-agent/sdk（TypeScript/JavaScript）

无运行时依赖的薄客户端。只使用 Node 18+ 自带的 `fetch`、`fs` 与 `child_process`。

```js
import { AgentClient, newClientId } from "./src/index.mjs";

const client = await AgentClient.connect({ home: "/home/user/.hip" });
// 或：await AgentClient.connect({ home, launch: true, binary: "./agent-host", workspace: process.cwd() });
// 或：await AgentClient.connect({ baseUrl: "http://127.0.0.1:54321", token });
const session = client.session("my-session");
await session.submitMessage({ clientId: newClientId(), text: "你好" });
const snapshot = await session.waitForIdle();

for await (const event of session.events()) {
  if (event.type === "turn.ended") break;
}
```

插话：`session.submitMessage({ clientId, text, delivery: "steer" | "interrupt" | "next_turn" })`。
附件：`client.uploadAttachment("notes.txt", "text", "text/plain")`，然后传 `attachmentIds`。
断线续传：`session.events({ after: cursor })` 或 `session.eventsJson({ after })`。

测试：

```sh
cargo build -p agent-api
node --test test/*.test.mjs
```
