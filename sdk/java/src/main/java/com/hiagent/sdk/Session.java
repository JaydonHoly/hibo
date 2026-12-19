package com.hiagent.sdk;

import java.net.URLEncoder;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.UUID;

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
        return "/sessions/" + encode(sessionId) + suffix;
    }

    private static String encode(String value) {
        return URLEncoder.encode(value, StandardCharsets.UTF_8).replace("+", "%20");
    }

    static String text(Object value, String fallback) {
        return value == null ? fallback : String.valueOf(value);
    }

    static Usage parseUsage(Object value) {
        if (!(value instanceof Map<?, ?> map)) return null;
        long input = map.get("input_tokens") instanceof Number number ? number.longValue() : 0L;
        long output = map.get("output_tokens") instanceof Number number ? number.longValue() : 0L;
        return new Usage(input, output);
    }

    public MessageReceipt send(String text) {
        return send(text, List.of(), "steer", null);
    }

    public MessageReceipt send(String text, List<String> attachments) {
        return send(text, attachments, "steer", null);
    }

    public MessageReceipt send(String text, List<String> attachments, String delivery) {
        return send(text, attachments, delivery, null);
    }

    public MessageReceipt send(String text, List<String> attachments, String delivery, String clientId) {
        Map<String, Object> body = new LinkedHashMap<>();
        body.put("text", text == null ? "" : text);
        body.put("attachments", attachments == null ? List.of() : attachments);
        body.put("delivery", delivery == null ? "steer" : delivery);
        body.put("client_id", clientId == null ? UUID.randomUUID().toString() : clientId);
        Map<String, Object> map = client.requestObject("POST", path("/messages"), body, null);
        return new MessageReceipt(
                String.valueOf(map.get("message_id")),
                ((Number) map.get("seq")).longValue());
    }

    public TurnResult ask(String text) {
        return ask(text, List.of());
    }

    public TurnResult ask(String text, List<String> attachments) {
        MessageReceipt receipt = send(text, attachments, "next_turn", null);
        EventStream stream = events(0);
        String turnId = null;
        try {
            while (true) {
                Event event = stream.next();
                if (event == null) {
                    throw new AgentException("incomplete", "event stream closed before turn ended", true, 0, "");
                }
                Map<String, Object> data = event.data();
                if ("turn.started".equals(event.type())
                        && receipt.messageId().equals(text(data.get("trigger_message_id"), null))) {
                    turnId = event.turnId() != null ? event.turnId() : text(data.get("turn_id"), null);
                    continue;
                }
                if ("turn.blocked".equals(event.type())) {
                    BlockedInfo blocked = snapshot().blocked();
                    if (blocked != null) {
                        throw new AgentException(blocked.code(), blocked.message(), blocked.retryable(), 0, "");
                    }
                    continue;
                }
                if (turnId == null || !turnId.equals(event.turnId())) continue;
                if ("turn.ended".equals(event.type())) {
                    if ("completed".equals(data.get("status"))) {
                        return new TurnResult(
                                turnId,
                                text(data.get("text"), ""),
                                text(data.get("reason"), "complete"),
                                parseUsage(data.get("usage")));
                    }
                    throw new AgentException(
                            text(data.get("code"), text(data.get("status"), "failed")),
                            text(data.get("message"), text(data.get("text"), "turn failed")),
                            false,
                            0,
                            "");
                }
            }
        } finally {
            stream.close();
        }
    }

    public String cancel() {
        Map<String, Object> map = client.requestObject("POST", path("/cancel"), null, null);
        return text(map.get("status"), "idle");
    }

    public void resume() {
        client.requestObject("POST", path("/resume"), null, null);
    }

    public SessionSnapshot snapshot() {
        Map<String, Object> map = client.requestObject("GET", path(""), null, null);
        List<TurnSummary> turns = new ArrayList<>();
        Object rawTurns = map.get("turns");
        if (rawTurns instanceof List<?> list) {
            for (Object item : list) {
                if (!(item instanceof Map<?, ?> turn)) continue;
                turns.add(new TurnSummary(
                        text(turn.get("turn_id"), ""),
                        text(turn.get("status"), ""),
                        turn.get("text") == null ? null : String.valueOf(turn.get("text")),
                        parseUsage(turn.get("usage"))));
            }
        }
        BlockedInfo blocked = null;
        Object rawBlocked = map.get("blocked");
        if (rawBlocked instanceof Map<?, ?> info) {
            blocked = new BlockedInfo(
                    text(info.get("turn_id"), ""),
                    text(info.get("code"), ""),
                    text(info.get("message"), ""),
                    Boolean.TRUE.equals(info.get("retryable")));
        }
        return new SessionSnapshot(turns, blocked);
    }

    public void delete() {
        client.requestNoContent("DELETE", path(""));
    }

    public EventStream events(long after) {
        return new EventStream(this, after, null);
    }

    public EventStream events(long after, String turnId) {
        return new EventStream(this, after, turnId);
    }

    AgentClient client() {
        return client;
    }

    String eventRoute(long after, String turnId) {
        String route = path("/events") + "?after=" + after;
        if (turnId != null && !turnId.isBlank()) {
            route += "&turn_id=" + encode(turnId);
        }
        return route;
    }
}
