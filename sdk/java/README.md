# Java 客户端（JDK 17）

只依赖 JDK 17 标准库（`java.net.http`）。包名 `com.hiagent.sdk`。

```java
import com.hiagent.sdk.*;

AgentClient client = AgentClient.connectHome("/home/user/.hibo");
// 或：AgentClient.connect("http://127.0.0.1:54321", token)
// 或：AgentClient.launch(home, workspace, binary)
Session session = client.session("my-session");
session.submitMessage(AgentClient.newClientId(), "你好");
var snapshot = session.waitForIdle(15000);

EventStream stream = session.events(0);
try {
    Event event;
    while ((event = stream.next()) != null) {
        if ("turn.ended".equals(event.type())) break;
    }
} finally {
    stream.close();
}
```

直接调用模型：`client.complete(prompt, system, thinking)`，不创建会话或 Turn。
插话：`session.submitMessage(clientId, text, "steer" | "interrupt" | "next_turn", List.of())`。
附件：`client.uploadAttachment("notes.txt", bytes, "text/plain")`。
断线续传：`session.events(cursor)` 或 `session.eventsJson(cursor)`。

编译与测试：

```sh
javac -d build $(find src/main/java src/test/java -name '*.java')
java -cp build com.hiagent.sdk.ClientTest
```
