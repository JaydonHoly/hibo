# Java 客户端（JDK 17）

只依赖 JDK 17 标准库（`java.net.http`）。包名 `com.hiagent.sdk`。

```java
import com.hiagent.sdk.*;

AgentClient client = AgentClient.connectHome("/home/user/.hibo");
// 或：AgentClient.connect("http://127.0.0.1:54321")
// 或：AgentClient.launch(home, workspace, binary)
Session session = client.session("my-session");
TurnResult reply = session.ask("你好");
System.out.println(reply.text());

EventStream stream = session.events(0);
try {
    Event event;
    while ((event = stream.next()) != null) {
        if ("turn.ended".equals(event.type())) break;
    }
} finally {
    stream.close();
}
client.close();
```

直接调用模型：`client.complete(prompt, system, thinking)`，不创建会话或 Turn。
发送消息：`session.send(text, attachments, delivery, clientId)`；`delivery` 为 `steer` | `interrupt` | `next_turn`。
等待回答：`session.ask(text, attachments)`。
附件：`client.uploadAttachment("notes.txt", bytes, "text/plain")`，返回 `AttachmentRecord(id, name, mediaType, size)`。
断线续传：`session.events(after)` 或 `session.events(after, turnId)`。

编译与测试：

```sh
javac -d build $(find src/main/java src/test/java -name '*.java')
java -cp build com.hiagent.sdk.ClientTest
```
