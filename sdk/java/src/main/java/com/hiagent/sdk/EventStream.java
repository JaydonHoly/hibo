package com.hiagent.sdk;

import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;

public class EventStream implements AutoCloseable {
    private final Session session;
    private final String turnId;
    private long cursor;
    private volatile boolean closed;
    private HttpResponse<InputStream> response;
    private BufferedReader reader;

    EventStream(Session session, long after, String turnId) {
        this.session = session;
        this.cursor = after;
        this.turnId = turnId;
    }

    private void closeConnection() {
        try {
            if (reader != null) reader.close();
        } catch (IOException ignored) {
        }
        try {
            if (response != null && response.body() != null) response.body().close();
        } catch (IOException ignored) {
        }
        reader = null;
        response = null;
    }

    private void connect() {
        closeConnection();
        String route = session.eventRoute(turnId) + "?after=" + cursor;
        try {
            HttpResponse<InputStream> current = session.client().openEventStream(route);
            if (current.statusCode() != 200) {
                String body = new String(current.body().readAllBytes(), StandardCharsets.UTF_8);
                throw session.client().errorFrom(current.statusCode(), body);
            }
            response = current;
            reader = new BufferedReader(new InputStreamReader(current.body(), StandardCharsets.UTF_8));
        } catch (IOException error) {
            throw new AgentException("network_error", error.getMessage(), true, 0, "");
        } catch (InterruptedException error) {
            Thread.currentThread().interrupt();
            throw new AgentException("cancelled", "event stream interrupted", false, 0, "");
        }
    }

    public Event next() {
        while (!closed) {
            try {
                if (reader == null) connect();
                List<String> frame = new ArrayList<>();
                while (true) {
                    String line = reader.readLine();
                    if (line == null) throw new IOException("SSE closed");
                    if (line.endsWith("\r")) line = line.substring(0, line.length() - 1);
                    if (line.isEmpty()) {
                        if (!frame.isEmpty()) break;
                        continue;
                    }
                    frame.add(line);
                }
                Event event = parseFrame(frame);
                if (event == null) continue;
                if (event.cursor() != null) {
                    try {
                        cursor = Math.max(cursor, Long.parseLong(event.cursor()));
                    } catch (NumberFormatException ignored) {
                    }
                }
                return event;
            } catch (IOException error) {
                closeConnection();
                if (closed) return null;
                try {
                    Thread.sleep(100);
                } catch (InterruptedException interrupted) {
                    Thread.currentThread().interrupt();
                    return null;
                }
            } catch (AgentException error) {
                if (error.getStatus() == 404 || error.getStatus() == 401) throw error;
                closeConnection();
                if (closed) return null;
                try {
                    Thread.sleep(100);
                } catch (InterruptedException interrupted) {
                    Thread.currentThread().interrupt();
                    return null;
                }
            }
        }
        return null;
    }

    @SuppressWarnings("unchecked")
    private Event parseFrame(List<String> lines) {
        String eventName = null;
        String eventId = null;
        StringBuilder data = new StringBuilder();
        boolean hasData = false;
        for (String line : lines) {
            if (line.startsWith(":")) continue;
            int colon = line.indexOf(':');
            String field = colon >= 0 ? line.substring(0, colon) : line;
            String value = colon >= 0 ? line.substring(colon + 1) : "";
            if (value.startsWith(" ")) value = value.substring(1);
            switch (field) {
                case "event" -> eventName = value;
                case "id" -> eventId = value;
                case "data" -> {
                    if (hasData) data.append('\n');
                    data.append(value);
                    hasData = true;
                }
                default -> {
                }
            }
        }
        if (!hasData) return null;
        try {
            Map<String, Object> payload = Json.parseObject(data.toString());
            if (payload.get("type") == null && eventName != null) payload.put("type", eventName);
            if (!payload.containsKey("cursor") || payload.get("cursor") == null) {
                if (eventId != null) payload.put("cursor", eventId);
            }
            return Event.fromMap(payload);
        } catch (Exception error) {
            return null;
        }
    }

    @Override
    public void close() {
        closed = true;
        closeConnection();
    }
}
