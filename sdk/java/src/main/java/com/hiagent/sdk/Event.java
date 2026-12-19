package com.hiagent.sdk;

import java.util.Map;

public record Event(
        Long seq,
        String type,
        String ts,
        String turnId,
        Map<String, Object> data) {
    @SuppressWarnings("unchecked")
    static Event fromMap(Map<String, Object> map) {
        Object data = map.get("data");
        Map<String, Object> dataMap = data instanceof Map<?, ?> value
                ? (Map<String, Object>) value
                : Map.of();
        Object seq = map.get("seq");
        Object turnId = map.get("turn_id");
        return new Event(
                seq instanceof Number number ? number.longValue() : null,
                String.valueOf(map.getOrDefault("type", "")),
                map.get("ts") == null ? null : String.valueOf(map.get("ts")),
                turnId == null ? null : String.valueOf(turnId),
                dataMap);
    }
}
