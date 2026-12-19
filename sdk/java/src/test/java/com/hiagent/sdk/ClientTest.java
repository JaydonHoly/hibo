package com.hiagent.sdk;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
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

            testComplete();
            testAskMultiTurn();
            testIdempotencyAndEvents();
            testSteer();
            testInterrupt();
            testNextTurnAndAttachment();
            testControlAndBlankClientId();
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

    private static SessionSnapshot waitTurns(Session session, int count, long timeoutMs) throws Exception {
        long deadline = System.currentTimeMillis() + timeoutMs;
        while (System.currentTimeMillis() < deadline) {
            SessionSnapshot snapshot = session.snapshot();
            List<TurnSummary> turns = snapshot.turns();
            if (turns.size() >= count && !"running".equals(turns.get(turns.size() - 1).status())) {
                return snapshot;
            }
            Thread.sleep(100);
        }
        throw new IllegalStateException("timeout waiting for " + count + " turns");
    }

    private static List<Event> collectUntilEnded(Session session, long after, String turnId) {
        List<Event> events = new ArrayList<>();
        EventStream stream = turnId == null ? session.events(after) : session.events(after, turnId);
        try {
            while (true) {
                Event event = stream.next();
                if (event == null) throw new IllegalStateException("event stream closed");
                events.add(event);
                if ("turn.ended".equals(event.type())) break;
            }
        } finally {
            stream.close();
        }
        return events;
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

    private static void testAskMultiTurn() {
        Session session = client.session("java-multi");
        TurnResult first = session.ask("first");
        check("echo:first|users:1".equals(first.text()), "first text");
        check(first.turnId().startsWith("t_"), "turn id");
        check(first.usage() != null && first.usage().inputTokens() == 10, "usage");
        TurnResult second = session.ask("second");
        check("echo:second|users:2".equals(second.text()), "second text");
        SessionSnapshot snapshot = session.snapshot();
        check(snapshot.turns().size() == 2, "two turns");
        check("echo:second|users:2".equals(snapshot.turns().get(1).text()), "second snapshot text");
        check(snapshot.blocked() == null, "not blocked");
    }

    private static void testIdempotencyAndEvents() {
        Session session = client.session("java-events");
        MessageReceipt receipt = session.send("streamed", List.of(), "steer", "c-1");
        List<Event> events = collectUntilEnded(session, 0, null);
        boolean sawDelta = false;
        Event ended = null;
        for (Event event : events) {
            if ("model.delta".equals(event.type())) {
                sawDelta = true;
                check(event.seq() == null, "delta has no seq");
            }
            if ("turn.ended".equals(event.type())) ended = event;
        }
        check(sawDelta, "saw model.delta");
        check(ended != null, "saw turn.ended");
        check("completed".equals(ended.data().get("status")), "completed status");
        check("echo:streamed|users:1".equals(ended.data().get("text")), "completed text");
        check(ended.seq() != null, "ended has seq");
        MessageReceipt duplicate = session.send("streamed", List.of(), "steer", "c-1");
        check(receipt.messageId().equals(duplicate.messageId()), "idempotent message id");
        long accepted = events.stream()
                .filter(item -> "message.accepted".equals(item.type()))
                .count();
        check(accepted == 1, "one message.accepted event");
        String endedTurnId = ended.turnId();
        List<Event> byTurn = collectUntilEnded(session, 0, endedTurnId);
        check(!byTurn.isEmpty(), "turn events present");
        check(byTurn.stream().allMatch(event -> endedTurnId.equals(event.turnId())), "turn filtered");
    }

    private static void testSteer() throws Exception {
        Session session = client.session("java-steer");
        session.send("call sleep please");
        Thread.sleep(250);
        session.send("steer remember banana", List.of(), "steer");
        SessionSnapshot snapshot = waitTurns(session, 1, 20000);
        check(snapshot.turns().size() == 1, "steer stays in one turn");
        check("steered: banana".equals(snapshot.turns().get(0).text()), "steer text");
        List<Event> events = collectUntilEnded(session, 0, null);
        boolean consumed = events.stream()
                .anyMatch(event -> "input.consumed".equals(event.type())
                        && "steer".equals(event.data().get("kind")));
        check(consumed, "steer consumed event");
    }

    private static void testInterrupt() throws Exception {
        Session session = client.session("java-interrupt");
        session.send("long sleep please");
        Thread.sleep(250);
        session.send("say hello now", List.of(), "interrupt");
        SessionSnapshot snapshot = waitTurns(session, 2, 25000);
        check(snapshot.turns().size() == 2, "interrupt produces two turns");
        check("canceled".equals(snapshot.turns().get(0).status()), "first turn canceled");
        check("echo:say hello now|users:1".equals(snapshot.turns().get(1).text()), "second turn answer");
    }

    private static void testControlAndBlankClientId() throws Exception {
        Session session = client.session("java-control");
        session.send("long sleep please");
        Thread.sleep(250);
        String status = session.cancel();
        check(status != null && !status.isBlank(), "cancel status");
        long deadline = System.currentTimeMillis() + 15000;
        while (System.currentTimeMillis() < deadline) {
            SessionSnapshot snapshot = session.snapshot();
            List<TurnSummary> turns = snapshot.turns();
            if (!turns.isEmpty() && "canceled".equals(turns.get(turns.size() - 1).status())) break;
            Thread.sleep(100);
        }
        check("canceled".equals(session.snapshot().turns().get(session.snapshot().turns().size() - 1).status()), "canceled");
        session.resume();
        session.delete();
        boolean invalid = false;
        try {
            client.session("java-blank").send("hi", List.of(), "steer", "  ");
        } catch (AgentException error) {
            invalid = "invalid_argument".equals(error.getCode());
        }
        check(invalid, "blank client_id invalid");
    }

    private static void testNextTurnAndAttachment() throws Exception {
        Session session = client.session("java-next");
        session.send("call sleep please");
        session.send("after waiting", List.of(), "next_turn");
        SessionSnapshot snapshot = waitTurns(session, 2, 20000);
        check(snapshot.turns().size() == 2, "next_turn produces two turns");
        check("echo:after waiting|users:2".equals(snapshot.turns().get(1).text()), "next turn answer");

        AttachmentRecord attachment = client.uploadAttachment(
                "notes.txt", "hello attachment".getBytes(StandardCharsets.UTF_8), "text/plain");
        check(attachment.id().startsWith("att_"), "attachment id");
        Session attach = client.session("java-attach");
        TurnResult result = attach.ask("with file", List.of(attachment.id()));
        check("echo:with file [File: notes.txt]\nhello attachment|users:1".equals(result.text()), "attachment turn text");
        List<Event> events = collectUntilEnded(attach, 0, null);
        Map<String, Object> accepted = events.stream()
                .filter(item -> "message.accepted".equals(item.type()))
                .map(item -> item.data())
                .findFirst()
                .orElseThrow();
        @SuppressWarnings("unchecked")
        List<Object> attachments = (List<Object>) accepted.get("attachments");
        check(attachments != null && attachments.size() == 1, "attachment recorded");
    }
}
