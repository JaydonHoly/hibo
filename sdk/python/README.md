# hibo（Python）

无第三方依赖的同步薄客户端，使用标准库 `http.client`。

```python
from agent_sdk import AgentClient, new_client_id

client = AgentClient.connect(home="/home/user/.hibo")
# 或：AgentClient.connect(home, launch=True, binary="./hibo", workspace=".")
# 或：AgentClient.connect(base_url="http://127.0.0.1:54321", token="...")
session = client.session("my-session")
session.submit_message(new_client_id(), "你好")
snapshot = session.wait_for_idle()

stream = session.events()
try:
    for event in stream:
        if event["type"] == "turn.ended":
            break
finally:
    stream.close()
```

直接调用模型：`client.complete(prompt, system=None, thinking=None)`，不创建会话或 Turn。
插话：`session.submit_message(client_id, text, delivery="steer" | "interrupt" | "next_turn")`。
附件：`client.upload_attachment("notes.txt", b"...", "text/plain")`，然后传 `attachment_ids=[...]`。
断线续传：`session.events(after=cursor)` 或 `session.events_json(after=...)`。

测试：

```sh
cargo build -p agent-api
python -m unittest discover -s tests -v
```
