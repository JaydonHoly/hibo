package com.hiagent.sdk;

import java.io.IOException;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;

public class ClientTest {
    private static Path root;
    private static Process mock;
    private static Process host;
    private static Path home;
    private static AgentClient client;

    public static void main(String[] args) throws Exception {
        root = Path.of("").toAbsolutePath();
        while (root != null && !Files.exists(root.resolve("Cargo.toml"))) {
            root = root.getParent();
        }
        if (root == null) throw new AssertionError("repository root not found");
        Path tmp = Files.createTempDirectory("agent-java-test-");
        home = tmp.resolve("home");
        Path workspace = tmp.resolve("work");
        Files.createDirectories(home);
        Files.createDirectories(workspace);
        Path portFile = tmp.resolve("mock.port");
        mock = new ProcessBuilder(
                "python",
                root.resolve("test/e2e/mock_openai.py").toString(),
                "--port-file",
                portFile.toString())
                .redirectOutput(ProcessBuilder.Redirect.DISCARD)
                .redirectError(ProcessBuilder.Redirect.DISCARD)
                .start();
        try {
            String mockPort = waitFile(portFile).trim();
            String config = """
version = 1
[agent]
model = "mock"
[model.mock]
provider = "openai-compatible"
base_url = "http://127.0.0.1:%s"
model = "mock-model"
api_key = "test"
timeout_s = 30
call_total_timeout_s = 60
max_request_body_bytes = 8388608
context_window = 128000
input = ["text"]
""".formatted(mockPort);
            Files.writeString(home.resolve("config.toml"), config, StandardCharsets.UTF_8);
            String binaryName = System.getProperty("os.name").toLowerCase().contains("win")
                    ? "hibo.exe"
                    : "hibo";
            Path binary = root.resolve("target/debug").resolve(binaryName);
            host = new ProcessBuilder(
                    binary.toString(),
                    "--home",
                    home.toString(),
                    "--workspace",
                    workspace.toString())
                    .redirectOutput(ProcessBuilder.Redirect.DISCARD)
                    .redirectError(ProcessBuilder.Redirect.DISCARD)
                    .start();
            waitFile(home.resolve("run/api.json"));
            client = AgentClient.connectHome(home.toString());

            testHealthInfoAuth();
            testComplete();
            testMultiTurn();
            testIdempotencyAndEvents();
            testSteer();
            testInterrupt();
            testNextTurnAndAttachment();
            System.out.println("JAVA SDK TESTS OK");
        } finally {
            if (host != null) host.destroyForcibly();
            if (mock != null) mock.destroyForcibly();
        }
    }

    private static String waitFile(Path file) throws Exception {
        long deadline = System.currentTimeMillis() + 15000;
        while (System.currentTimeMillis() < deadline) {
            if (Files.exists(file)) {
                try {
                    String text = Files.readString(file, StandardCharsets.UTF_8).trim();
                    if (!text.isEmpty()) return text;
                } catch (IOException ignored) {
                }
            }
            Thread.sleep(50);
        }
        throw new IllegalStateException("timeout waiting for " + file);
    }

    private static void check(boolean condition, String message) {
        if (!condition) throw new AssertionError(message);
    }

    @SuppressWarnings("unchecked")
    private static void testHealthInfoAuth() throws Exception {
        Map<String, Object> health = client.health();
        check("ok".equals(health.get("status")), "health status");
        Map<String, Object> info = client.info();
        check(((Number) info.get("protocol")).intValue() == 1, "protocol version");
        Map<String, Object> caps = (Map<String, Object>) info.get("capabilities");
        check(((List<Object>) caps.get("delivery")).size() == 3, "delivery capabilities");
        boolean unauthorized = false;
        try {
            AgentClient.connect(client.baseUrl(), "wrong").info();
        } catch (AgentException error) {
            unauthorized = "unauthorized".equals(error.getCode());
        }
        check(unauthorized, "wrong token must be unauthorized");
    }

    private static void testComplete() {
        CompletionResult result = client.complete("title me", "short titles", "off");
        check("echo:title me|users:1".equals(result.text()), "complete text");
        check("normal".equals(result.finish()), "complete finish");
        check(result.usage() != null && result.usage().inputTokens() == 10 && result.usage().outputTokens() == 3, "complete usage");
        boolean invalid = false;
        try {
            client.complete("   ");
        } catch (AgentException error) {
            invalid = "invalid_argument".equals(error.getCode());
        }
        check(invalid, "blank prompt invalid");
    }

    @SuppressWarnings("unchecked")
    private static void testMultiTurn() {
        Session session = client.session("java-multi");
        session.submitMessage(AgentClient.newClientId(), "first");
        Map<String, Object> snapshot = session.waitForIdle(15000);
        List<Object> turns = (List<Object>) snapshot.get("turns");
        check("echo:first|users:1".equals(((Map<String, Object>) turns.get(turns.size() - 1)).get("final_text")), "first text");
        session.submitMessage(AgentClient.newClientId(), "second");
        snapshot = session.waitForIdle(15000);
        turns = (List<Object>) snapshot.get("turns");
        check(turns.size() == 2, "two turns");
        check("echo:second|users:2".equals(((Map<String, Object>) turns.get(turns.size() - 1)).get("final_text")), "second text");
    }

    @SuppressWarnings("unchecked")
    private static void testIdempotencyAndEvents() {
        Session session = client.session("java-events");
        String clientId = AgentClient.newClientId();
        MessageReceipt receipt = session.submitMessage(clientId, "streamed");
        EventStream stream = session.events(0);
        boolean sawDelta = false;
        Event ended = null;
        try {
            Event event;
            while ((event = stream.next()) != null) {
                if ("model.delta".equals(event.type())) {
                    sawDelta = true;
                    check(event.cursor() == null, "delta has no cursor");
                }
                if ("turn.ended".equals(event.type())) {
                    ended = event;
                    break;
                }
            }
        } finally {
            stream.close();
        }
        check(sawDelta, "saw model.delta");
        check(ended != null, "saw turn.ended");
        MessageReceipt duplicate = session.submitMessage(clientId, "streamed");
        check(receipt.messageId().equals(duplicate.messageId()), "idempotent message id");
        Map<String, Object> replay = session.eventsJson(0);
        List<Object> events = (List<Object>) replay.get("events");
        long accepted = events.stream()
                .map(item -> (Map<String, Object>) item)
                .filter(item -> "message.accepted".equals(item.get("type")))
                .count();
        check(accepted == 1, "one message.accepted event");
        Map<String, Object> tail = session.eventsJson(Long.parseLong(ended.cursor()));
        check(((List<Object>) tail.get("events")).isEmpty(), "tail replay empty");
        Map<String, Object> byTurn = session.turnEvents(ended.turnId(), 0);
        check(!((List<Object>) byTurn.get("events")).isEmpty(), "turn events present");
    }

    @SuppressWarnings("unchecked")
    private static void testSteer() throws Exception {
        Session session = client.session("java-steer");
        session.submitMessage(AgentClient.newClientId(), "call sleep please");
        Thread.sleep(250);
        session.submitMessage(AgentClient.newClientId(), "steer remember banana", "steer", List.of());
        Map<String, Object> snapshot = session.waitForIdle(20000);
        List<Object> turns = (List<Object>) snapshot.get("turns");
        check(turns.size() == 1, "steer stays in one turn");
        check("steered: banana".equals(((Map<String, Object>) turns.get(0)).get("final_text")), "steer text");
        Map<String, Object> events = session.eventsJson(0);
        boolean consumed = ((List<Object>) events.get("events")).stream()
                .map(item -> (Map<String, Object>) item)
                .anyMatch(item -> "input.consumed".equals(item.get("type"))
                        && "steer".equals(((Map<String, Object>) item.get("data")).get("kind")));
        check(consumed, "steer consumed event");
    }

    @SuppressWarnings("unchecked")
    private static void testInterrupt() throws Exception {
        Session session = client.session("java-interrupt");
        session.submitMessage(AgentClient.newClientId(), "long sleep please");
        Thread.sleep(250);
        session.submitMessage(AgentClient.newClientId(), "say hello now", "interrupt", List.of());
        Map<String, Object> snapshot = session.waitForIdle(25000);
        List<Object> turns = (List<Object>) snapshot.get("turns");
        check(turns.size() == 2, "interrupt produces two turns");
        check("canceled".equals(((Map<String, Object>) turns.get(0)).get("status")), "first turn canceled");
        check("echo:say hello now|users:1".equals(((Map<String, Object>) turns.get(1)).get("final_text")), "second turn answer");
    }

    @SuppressWarnings("unchecked")
    private static void testNextTurnAndAttachment() throws Exception {
        Session session = client.session("java-next");
        session.submitMessage(AgentClient.newClientId(), "call sleep please");
        session.submitMessage(AgentClient.newClientId(), "after waiting", "next_turn", List.of());
        Map<String, Object> snapshot = session.waitForIdle(20000);
        List<Object> turns = (List<Object>) snapshot.get("turns");
        check(turns.size() == 2, "next_turn produces two turns");
        check("echo:after waiting|users:2".equals(((Map<String, Object>) turns.get(1)).get("final_text")), "next turn answer");

        AttachmentRecord attachment = client.uploadAttachment("notes.txt", "hello attachment".getBytes(StandardCharsets.UTF_8), "text/plain");
        check(attachment.attachmentId().startsWith("att_"), "attachment id");
        Session attach = client.session("java-attach");
        attach.submitMessage(AgentClient.newClientId(), "with file", "steer", List.of(attachment.attachmentId()));
        Map<String, Object> attachSnapshot = attach.waitForIdle(15000);
        List<Object> attachTurns = (List<Object>) attachSnapshot.get("turns");
        check("completed".equals(((Map<String, Object>) attachTurns.get(attachTurns.size() - 1)).get("status")), "attachment turn completed");
        Map<String, Object> events = attach.eventsJson(0);
        Map<String, Object> accepted = ((List<Object>) events.get("events")).stream()
                .map(item -> (Map<String, Object>) item)
                .filter(item -> "message.accepted".equals(item.get("type")))
                .map(item -> (Map<String, Object>) item.get("data"))
                .findFirst()
                .orElseThrow();
        check(((List<Object>) accepted.get("attachments")).size() == 1, "attachment recorded");
    }
}
