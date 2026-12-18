# hibo（TypeScript/JavaScript）

无运行时依赖的薄客户端，只使用 Node 18+ 自带的 `fetch`、`fs` 与 `child_process`。

```sh
npm install hibo
```

```js
import { AgentClient, newClientId } from "hibo";

const client = await AgentClient.connect({
  home: "/home/user/.hibo",
  launch: true,
});
const session = client.session("my-session");
await session.submitMessage({ clientId: newClientId(), text: "你好" });
const snapshot = await session.waitForIdle();

for await (const event of session.events()) {
  if (event.type === "turn.ended") break;
}
```

连接方式：

- `connect({ home, launch: true })`：从 `<home>/run/api.json` 连接已有 Host，或启动平台包自带的 `hibo` 二进制；
- `connect({ baseUrl, token })`：连接已部署的 Host；
- `binary` / `HIBO_BINARY` 可覆盖二进制路径。

平台包由 npm 按 `os` / `cpu` 自动选择：`hibo-win32-x64`、`hibo-linux-x64`。

直接调用模型：`client.complete({ prompt, system, thinking })`，不创建会话或 Turn。
插话：`session.submitMessage({ clientId, text, delivery: "steer" | "interrupt" | "next_turn" })`。
附件：`client.uploadAttachment("notes.txt", "text", "text/plain")`，然后传 `attachmentIds`。
断线续传：`session.events({ after: cursor })` 或 `session.eventsJson({ after })`。

测试：

```sh
npm run build
cargo build -p agent-api
node --test test/*.test.mjs
```
