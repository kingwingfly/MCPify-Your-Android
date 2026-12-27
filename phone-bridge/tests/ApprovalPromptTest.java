package io.local.phonebridge;

import java.util.List;
import java.util.Map;

public final class ApprovalPromptTest {
    static void check(boolean ok) {
        if (!ok) throw new AssertionError("unexpected notification decision");
    }

    public static void main(String[] args) {
        String old = "ab".repeat(32);
        String id = "cd".repeat(32);
        String pin = "34".repeat(48);
        for (String kind : List.of("tap", "input", "viewer", "session")) {
            Map<String, Object> row = Map.of("request", id, "sha384", pin, "name", "demo",
                    "seconds", 45, "operation", Map.of("kind", kind, "text", "test-data"));
            Map<String, ApprovalPrompt> queue = ApprovalPrompt.parse(List.of(row));
            check(queue.size() == 1);
            check(ApprovalPrompt.decision(queue, old, true) == null);
            check(ApprovalPrompt.decision(Map.of(), id, true) == null);
            for (boolean allow : new boolean[]{true, false}) {
                String reply = ApprovalPrompt.decision(queue, id, allow);
                if (allow && !"session".equals(kind)) {
                    check(reply == null);
                } else {
                    check(MiniJson.parseObject(reply).equals(Map.of("request", id, "sha384", pin, "allow", allow)));
                }
            }
            for (String field : List.of("request", "sha384", "seconds", "operation")) {
                Map<String, Object> bad = new java.util.HashMap<>(row);
                bad.put(field, "seconds".equals(field) ? 0 : "unknown");
                check(ApprovalPrompt.parse(List.of(bad)).isEmpty());
            }
        }
        System.out.println("Approval buttons, stale requests and sensitive review checks passed");
    }
}
