# hibo（TypeScript/JavaScript）

无运行时依赖的薄客户端，只使用 Node 18+ 自带的 `fetch`、`fs` 与 `child_process`。

```sh
npm install hibo
```

```js
import { AgentClient } from "hibo";

const client = await AgentClient.connect({
  home: "/home/user/.hibo",
  launch: true,
});
const session = client.session("my-session");
const reply = await session.ask("你好");
console.log(reply.text);

for await (const event of session.events({ after: 0 })) {
  if (event.type === "turn.ended") break;
}
```

连接方式：

- `connect({ home, launch: true })`：从 `<home>/run/api.json` 连接已有 Host，或启动平台包自带的 `hibo` 二进制；
- `connect({ baseUrl })`：连接已部署的 Host；
- `binary` / `HIBO_BINARY` 可覆盖二进制路径；
- `client.close()` 关闭本客户端启动的 Host。

平台包由 npm 按 `os` / `cpu` 自动选择：`hibo-win32-x64`、`hibo-linux-x64`。

直接调用模型：`client.complete({ prompt, system, thinking })`，不创建会话或 Turn。
发送消息：`session.send(text, { attachments, delivery, clientId })`，`delivery` 为 `steer` | `interrupt` | `next_turn`。
等待回答：`session.ask(text, { attachments })`。
附件：`client.uploadAttachment("notes.txt", "text", "text/plain")`，返回 `{ id, name, media_type, size }`。
断线续传：`session.events({ after: cursor, turnId })`。

测试：

```sh
npm run build
cargo build -p agent-api
node --test test/*.test.mjs
```
