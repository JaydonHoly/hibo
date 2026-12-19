# hibo（Python）

无第三方依赖的同步薄客户端，使用标准库 `http.client`。

```python
from agent_sdk import AgentClient

client = AgentClient.connect(home="/home/user/.hibo")
# 或：AgentClient.connect(home, launch=True, binary="./hibo", workspace=".")
# 或：AgentClient.connect(base_url="http://127.0.0.1:54321")
session = client.session("my-session")
reply = session.ask("你好")
print(reply["text"])

stream = session.events(after=0)
try:
    for event in stream:
        if event["type"] == "turn.ended":
            break
finally:
    stream.close()
```

直接调用模型：`client.complete(prompt, system=None, thinking=None)`，不创建会话或 Turn。
发送消息：`session.send(text, attachments=None, delivery="steer" | "interrupt" | "next_turn", client_id=None)`。
等待回答：`session.ask(text, attachments=None)`。
附件：`client.upload_attachment("notes.txt", b"...", "text/plain")`，返回 `{id, name, media_type, size}`。
断线续传：`session.events(after=cursor, turn_id=...)`。

测试：

```sh
cargo build -p agent-api
python -m unittest discover -s tests -v
```
