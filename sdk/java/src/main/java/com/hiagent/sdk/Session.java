package com.hiagent.sdk;

import java.net.URLEncoder;
import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Map;

public class Session {
    private final AgentClient client;
    private final String sessionId;

    Session(AgentClient client, String sessionId) {
        this.client = client;
        this.sessionId = sessionId;
    }

    public String sessionId() {
        return sessionId;
    }

    private String path(String suffix) {
        return "/v1/sessions/" + encode(sessionId) + suffix;
    }

    private static String encode(String value) {
        return URLEncoder.encode(value, StandardCharsets.UTF_8).replace("+", "%20");
    }

    @SuppressWarnings("unchecked")
    public MessageReceipt submitMessage(String clientId, String text, String delivery, List<String> attachmentIds) {
        if (clientId == null || clientId.isBlank()) {
            throw new IllegalArgumentException("clientId is required");
        }
        Map<String, Object> body = Map.of(
                "client_id", clientId,
                "delivery", delivery == null ? "steer" : delivery,
                "input", Map.of(
                        "text", text == null ? "" : text,
                        "attachment_ids", attachmentIds == null ? List.of() : attachmentIds));
        Map<String, Object> map = client.requestObject("POST", path("/messages"), body, null);
        return new MessageReceipt(
                String.valueOf(map.get("message_id")),
                ((Number) map.get("seq")).longValue(),
                String.valueOf(map.get("accepted_at")));
    }

    public MessageReceipt submitMessage(String clientId, String text) {
        return submitMessage(clientId, text, "steer", List.of());
    }

    public Map<String, Object> cancel() {
        return client.requestObject("POST", path("/cancel"), null, null);
    }

    public Map<String, Object> resume() {
        return client.requestObject("POST", path("/resume"), null, null);
    }

    public Map<String, Object> snapshot() {
        return client.requestObject("GET", path(""), null, null);
    }

    public Map<String, Object> eventsJson(long after) {
        return client.requestObject("GET", path("/events?after=" + after), null, null);
    }

    public Map<String, Object> turn(String turnId) {
        return client.requestObject("GET", "/v1/turns/" + encode(turnId), null, null);
    }

    public Map<String, Object> turnEvents(String turnId, long after) {
        return client.requestObject("GET", "/v1/turns/" + encode(turnId) + "/events?after=" + after, null, null);
    }

    public void deleteData() {
        client.requestNoContent("DELETE", path("/data"));
    }

    public EventStream events(long after) {
        return new EventStream(this, after, null);
    }

    public EventStream events(long after, String turnId) {
        return new EventStream(this, after, turnId);
    }

    @SuppressWarnings("unchecked")
    public Map<String, Object> waitForIdle(long timeoutMs) {
        long deadline = System.currentTimeMillis() + timeoutMs;
        while (System.currentTimeMillis() < deadline) {
            Map<String, Object> snapshot = snapshot();
            Object active = snapshot.get("active_turn");
            Object pending = snapshot.get("pending_inputs");
            List<Object> turns = (List<Object>) snapshot.get("turns");
            boolean idle = active == null
                    && (!(pending instanceof List<?> list) || list.isEmpty())
                    && (turns == null || turns.isEmpty()
                            || !"running".equals(((Map<String, Object>) turns.get(turns.size() - 1)).get("status")));
            if (idle) return snapshot;
            try {
                Thread.sleep(100);
            } catch (InterruptedException error) {
                Thread.currentThread().interrupt();
                break;
            }
        }
        throw new AgentException("timeout", "session " + sessionId + " did not become idle", true, 0, "");
    }

    AgentClient client() {
        return client;
    }

    String eventRoute(String turnId) {
        return turnId == null ? path("/events") : "/v1/turns/" + encode(turnId) + "/events";
    }
}
