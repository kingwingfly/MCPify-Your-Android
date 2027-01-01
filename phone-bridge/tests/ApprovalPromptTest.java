package io.local.phonebridge;

import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;

public final class ApprovalPromptTest {
    static final String ID = "cd".repeat(32);
    static final String PIN = "34".repeat(48);
    private static final String QQ = "com.tencent.mobileqq";

    private static void check(boolean ok) {
        if (!ok) throw new AssertionError("Unexpected notification decision");
    }

    static Map<String, Object> row(Map<String, Object> operation) {
        return Map.of("request", ID, "sha384", PIN, "name", "demo", "seconds", 45, "operation", operation, "allow_once", true);
    }

    private static ApprovalPrompt verify(Map<String, Object> operation, String expectedAction) {
        Map<String, Object> entry = MiniJson.parseObject(MiniJson.stringify(row(operation)));
        Map<String, ApprovalPrompt> queue = ApprovalPrompt.parse(List.of(entry));
        check(queue.size() == 1);
        ApprovalPrompt prompt = queue.get(ID);
        check(Objects.equals(prompt.allowAction(), expectedAction));
        check(ApprovalPrompt.decision(queue, ID, null) == null);
        for (String action : List.of(ApprovalReceiver.ALLOW, ApprovalReceiver.ALLOW_ONCE,
                ApprovalReceiver.DENY, ApprovalReceiver.WAKE, ApprovalReceiver.HAND_BACK, "unknown")) {
            check(ApprovalPrompt.decision(queue, "ab".repeat(32), action) == null);
            check(ApprovalPrompt.decision(Map.of(), ID, action) == null);
            String reply = ApprovalPrompt.decision(queue, ID, action);
            boolean allow = action.equals(expectedAction);
            if (allow || ApprovalReceiver.DENY.equals(action)) {
                Map<String, Object> expected = new java.util.HashMap<>(Map.of("request", ID, "sha384", PIN, "allow", allow, "source", "notification"));
                if (ApprovalReceiver.ALLOW_ONCE.equals(action)) expected.put("notification_once", true);
                check(MiniJson.parseObject(reply).equals(expected));
            } else {
                check(reply == null);
            }
        }
        return prompt;
    }

    private static Map<String, Object> tap(String pkg, String keyword) {
        Map<String, Object> op = new HashMap<>(Map.of("kind", "tap", "package", pkg, "display_id", 3,
                "x", 100, "y", 200, "text", "test-data"));
        op.put("keyword", keyword);
        op.put("long_press_ms", null);
        return op;
    }

    private static Map<String, Object> input(String pkg, boolean clear) {
        return new HashMap<>(Map.of("kind", "input", "package", pkg, "display_id", 3,
                "submit", true, "clear_first", clear, "characters", 8));
    }

    public static void main(String[] args) {
        final String once = ApprovalReceiver.ALLOW_ONCE;
        Map<String,Object> request = new HashMap<>(Map.of("kind","app_access","package","org.test.clock",
                "quick_allow",true,"actions",List.of("launch","tap","destroy"),"reason","PRIVATE_PURPOSE"));
        ApprovalPrompt temporary = verify(request, ApprovalReceiver.ALLOW);
        check(temporary.title(false).contains("demo") && temporary.appSummary(false).contains("org.test.clock")
                && temporary.appSummary(false).contains("Tap") && !temporary.appSummary(false).contains("PRIVATE_PURPOSE"));
        request.put("actions",List.of("launch","text"));
        verify(request, null);
        request.put("actions",List.of("launch"));
        request.put("quick_allow",false);
        verify(request, null);
        verify(Map.of("kind", "session"), ApprovalReceiver.ALLOW);
        ApprovalPrompt unlabelled = verify(Map.of("kind","unidentified_tap_session","package",QQ,"display_id",7),null);
        check(unlabelled.title(false).contains("Unidentified taps") && !unlabelled.chooseDuration);
        ApprovalPrompt destroy=verify(Map.of("kind","once","viewer",true,"tool","destroy","package",QQ), null);
        check(destroy.title(false).contains("Destroy display") && destroy.source(false).equals("Viewer"));
        ApprovalPrompt app = verify(Map.of("kind","session","tool","tap","package",QQ),ApprovalReceiver.ALLOW);
        check(app.source(false).equals("MCP") && app.title(false).equals("App session · Tap · QQ"));
        check(verify(Map.of("kind","once","tool","ack_shared_messages"),null)
                .title(false).startsWith("Confirm progress once"));
        check(verify(Map.of("kind","once","tool","claim_shared_messages"),null)
                .title(false).startsWith("Claim and confirm one batch"));
        check(verify(Map.of("kind","session","tool","claim_shared_messages",
                "subscription","private-title","text","private-content"),ApprovalReceiver.ALLOW)
                .title(false).equals("Session · Claim and confirm batches"));
        ApprovalPrompt ack = verify(Map.of("kind", "session", "tool", "ack_shared_messages",
                "subscription", "private-title", "text", "private-content"), ApprovalReceiver.ALLOW);
        check(ack.title(true).equals("会话授权 · 确认订阅进度"));
        check(ack.title(false).equals("Session · Confirm subscription progress"));
        for (String kind : List.of("tap", "swipe", "input", "viewer")) {
            verify(Map.of("kind", kind, "text", "test-data"), null);
        }
        for (String pkg : List.of("com.tencent.mm", QQ, "com.alibaba.android.rimet", "com.ss.android.lark",
                "org.telegram.messenger", "com.android.mms", "com.google.android.apps.messaging")) {
            for (String word : List.of("发送", "回复", "Send", "REPLY")) {
                verify(tap(pkg, word), once);
            }
            verify(input(pkg, false), once);
            verify(input(pkg, true), once);
        }
        Map<String, Object> unconfirmed = new java.util.HashMap<>(row(tap(QQ, "send")));
        unconfirmed.remove("allow_once");
        check(ApprovalPrompt.parse(List.of(unconfirmed)).get(ID).allowAction() == null);
        check(verify(Map.of("kind","session","tool","launch_app"), ApprovalReceiver.ALLOW).title(true).contains("打开应用"));
        check(!verify(Map.of("kind","session","tool","private"), ApprovalReceiver.ALLOW).title(false).contains("private"));
        check(verify(tap(QQ, "send"), once).title(true).equals("QQ · 发送消息"));
        check(verify(tap("com.tencent.mm", "回复"), once).title(false).equals("WeChat · Reply to message"));
        check(verify(input(QQ, false), once).title(false).equals("QQ · Type and submit"));
        check(verify(input(QQ, true), once).title(true).equals("QQ · 替换文字并提交"));

        for (String pkg : List.of("com.taobao.taobao", QQ + ".other", "com.sina.weibo", "")) {
            verify(tap(pkg, "发送"), null);
            verify(input(pkg, true), null);
        }
        verify(tap(QQ, null), null);
        for (String word : List.of("Pay", "Transfer", "删除", "Grant", "Allow", "购买", "评论", "Post",
                "Publish", "发送文件", "Send money", "Reply all", "")) {
            verify(tap(QQ, word), null);
        }
        Map<String, Object> press = tap(QQ, "Send");
        press.put("long_press_ms", 100);
        verify(press, null);
        Map<String, Object> twice = tap(QQ, "Send");
        twice.put("kind", "double_tap");
        ApprovalPrompt reviewed = verify(twice, null);
        check(reviewed.title(false).equals("Double tap · QQ · Review in Prism Manager"));
        check(reviewed.title(true).contains("双击"));
        for (Object display : List.of(-1, 0, "3")) {
            Map<String, Object> tap = tap(QQ, "Send");
            tap.put("display_id", display);
            verify(tap, null);
        }
        for (String key : List.of("submit", "package", "display_id", "clear_first", "characters")) {
            Map<String, Object> op = input(QQ, true);
            op.remove(key);
            verify(op, null);
        }
        for (Object submit : List.of(false, "true", 1)) {
            Map<String, Object> op = input(QQ, true);
            op.put("submit", submit);
            verify(op, null);
        }
        for (int count : List.of(-1, 0, 4097)) {
            Map<String, Object> op = input(QQ, true);
            op.put("characters", count);
            verify(op, null);
        }
        for (String field : List.of("request", "sha384", "seconds", "operation")) {
            Map<String, Object> bad = new HashMap<>(row(tap(QQ, "send")));
            bad.put(field, "seconds".equals(field) ? 0 : "unknown");
            check(ApprovalPrompt.parse(List.of(bad)).isEmpty());
        }
        for (Object code : List.of("012345", "123", "1234567", "12abc3", 123456)) {
            Map<String, ApprovalPrompt> queue = ApprovalPrompt.parse(List.of(row(Map.of("kind", "help",
                    "display_id", 3, "reason", "manual_input", "viewer_check", code))));
            String decision = ApprovalPrompt.decision(queue, ID, ApprovalReceiver.WATCH);
            if ("012345".equals(code)) {
                check(MiniJson.parseObject(decision).equals(Map.of("request", ID, "sha384", PIN,
                        "help_action", "take_with_viewer", "viewer_check", code)));
            } else check(decision == null);
            check(!ApprovalPrompt.decision(queue, ID, ApprovalReceiver.TAKE).contains("viewer_check"));
            check(ApprovalPrompt.decision(queue, ID, ApprovalReceiver.HAND_BACK) == null);
        }
        Map<String, Object> main = new HashMap<>(Map.of("kind", "help", "display_id", 3,
                "reason", "main_screen_input", "package", "com.tencent.mm", "viewer_check", "012345"));
        Map<String, ApprovalPrompt> mainQueue = ApprovalPrompt.parse(List.of(row(main)));
        ApprovalPrompt ask = mainQueue.get(ID);
        check(ask.title(true).contains("主屏输入") && ask.title(false).contains("WeChat"));
        check(ask.viewerCheck == null && ApprovalPrompt.decision(mainQueue, ID, ApprovalReceiver.WATCH) == null);
        main.put("on_phone", true);
        check(ApprovalPrompt.parse(List.of(row(main))).isEmpty());
        main.put("kind", "assisting");
        main.put("view_only", true);
        for (boolean moved : List.of(false, true)) {
            main.put("on_phone", moved);
            ApprovalPrompt card = ApprovalPrompt.parse(List.of(row(main))).get(ID);
            check(!card.viewOnly && card.viewerCheck == null);
            check(card.title(true).contains(moved ? "正在主屏操作" : "主屏打开微信"));
            check(card.title(false).contains(moved ? "You have control" : "Open WeChat"));
            check(card.handbackHint(true).contains("回桌面") && card.handbackHint(false).contains("Go Home"));
        }
        for (boolean watching : List.of(false, true)) {
            Map<String, Object> held = new HashMap<>(row(Map.of("kind", "assisting", "display_id", 3,
                    "reason", "verification", "view_only", watching)));
            held.put("seconds", null);
            Map<String, ApprovalPrompt> queue = ApprovalPrompt.parse(List.of(held));
            ApprovalPrompt card = queue.get(ID);
            check(card.remainingMillis() > 0 && card.allowAction() == null);
            check(card.title(true).contains("副屏 3") && card.title(false).contains("display 3"));
            check(card.title(true).contains("电脑可观看") == watching);
            check(card.title(false).contains("Desktop") == watching);
            check(ApprovalPrompt.decision(queue, "ab".repeat(32), ApprovalReceiver.HAND_BACK) == null);
            String decision = ApprovalPrompt.decision(queue, ID, ApprovalReceiver.HAND_BACK);
            check(MiniJson.parseObject(decision).equals(Map.of("request", ID, "sha384", PIN, "help_action", "return")));
        }
        for (String kind : List.of("viewer", "tap", "session")) {
            Map<String, Object> timed = new HashMap<>(row(Map.of("kind", kind)));
            Map<String, ApprovalPrompt> old = ApprovalPrompt.parse(List.of(timed));
            check(!old.get(ID).chooseDuration);
            timed.put("duration_options", List.of(Map.of("minutes", 10), Map.of("minutes", 60), "until_disconnect"));
            Map<String, ApprovalPrompt> queue = ApprovalPrompt.parse(List.of(timed));
            check(queue.get(ID).chooseDuration == kind.equals("session"));
            check(ApprovalPrompt.decision(queue, ID, "io.local.phonebridge.CHANGE_DURATION") == null);
        }
        System.out.println("Approval action scope, localized summaries and stale requests passed");
    }
}
