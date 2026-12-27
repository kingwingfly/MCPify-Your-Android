package io.local.phonebridge;

import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/** Local projection of an authenticated pending operation. Never copy its payload to Android. */
final class ApprovalPrompt {
    final String request;
    final String pin;
    final String name;
    final boolean session;
    final int seconds;

    private ApprovalPrompt(String request, String pin, String name, boolean session, int seconds) {
        this.request = request;
        this.pin = pin;
        this.name = name;
        this.session = session;
        this.seconds = seconds;
    }

    @SuppressWarnings("unchecked")
    static Map<String, ApprovalPrompt> parse(List<Object> entries) {
        Map<String, ApprovalPrompt> result = new LinkedHashMap<>();
        if (entries == null) return result;
        for (Object item : entries) {
            if (!(item instanceof Map)) continue;
            Map<String, Object> row = (Map<String, Object>) item;
            String request = MiniJson.getString(row, "request");
            String pin = MiniJson.getString(row, "sha384");
            String name = MiniJson.getString(row, "name");
            String kind = MiniJson.getString(MiniJson.getMap(row, "operation"), "kind");
            int seconds = MiniJson.getInt(row, "seconds", 0);
            if (request == null || !request.matches("[0-9a-f]{64}") ||
                    pin == null || !pin.matches("[0-9a-f]{96}") ||
                    name == null || name.isEmpty() || seconds < 1 || seconds > 56 ||
                    !("session".equals(kind) || "viewer".equals(kind) ||
                      "tap".equals(kind) || "input".equals(kind))) continue;
            result.put(request, new ApprovalPrompt(request, pin, name, "session".equals(kind), seconds));
        }
        return result;
    }

    /** A stale click can never approve the current card by position or agent name. */
    static String decision(Map<String, ApprovalPrompt> current, String key, boolean allow) {
        ApprovalPrompt prompt = current.get(key);
        if (prompt == null || (allow && !prompt.session)) return null;
        Map<String, Object> reply = new LinkedHashMap<>();
        reply.put("request", prompt.request);
        reply.put("sha384", prompt.pin);
        reply.put("allow", allow);
        return MiniJson.stringify(reply);
    }
}
