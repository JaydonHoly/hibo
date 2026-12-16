package com.hiagent.sdk;

import java.util.Map;

public record Event(
        int v,
        String type,
        String ts,
        String cursor,
        String turnId,
        Map<String, Object> data) {
    @SuppressWarnings("unchecked")
    static Event fromMap(Map<String, Object> map) {
        Object data = map.get("data");
        Map<String, Object> dataMap = data instanceof Map<?, ?> value
                ? (Map<String, Object>) value
                : Map.of();
        Object cursor = map.get("cursor");
        Object turnId = map.get("turn_id");
        Object v = map.get("v");
        return new Event(
                v instanceof Number number ? number.intValue() : 1,
                String.valueOf(map.getOrDefault("type", "")),
                map.get("ts") == null ? null : String.valueOf(map.get("ts")),
                cursor == null ? null : String.valueOf(cursor),
                turnId == null ? null : String.valueOf(turnId),
                dataMap);
    }
}
