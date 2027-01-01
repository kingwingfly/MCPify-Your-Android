package io.local.phonebridge;

import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;

/** Local projection of an authenticated pending operation. Never copy its payload to Android. */
final class ApprovalPrompt {
    enum Kind { SESSION, REVIEW, SEND, REPLY, SUBMIT, REPLACE_AND_SUBMIT, HELP, ASSISTING }

    final String request;
    final String pin;
    final String name;
    final Kind kind;
    private final long deadline;
    private final int displayId;
    final String viewerCheck;
    final boolean viewOnly;
    private final boolean mainInput;
    private final boolean onPhone;
    private final String chatPackage;
    private final String detail;
    private final List<Object> requestedActions;
    final boolean chooseDuration;
    private final boolean viewer;

    private ApprovalPrompt(String request, String pin, String name, int seconds, Map<String, Object> op, boolean once, boolean choices) {
        this.request = request;
        this.pin = pin;
        this.name = name;
        this.deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(seconds);
        this.chatPackage = MiniJson.getString(op, "package");
        this.displayId = MiniJson.getInt(op, "display_id", 0);
        this.requestedActions = "app_access".equals(MiniJson.getString(op, "kind")) ? MiniJson.getList(op,"actions") : null;
        this.kind = classify(op, once);
        this.chooseDuration = this.kind == Kind.SESSION && choices;
        this.mainInput = "main_screen_input".equals(MiniJson.getString(op, "reason"));
        this.onPhone = this.kind == Kind.ASSISTING && Boolean.TRUE.equals(op.get("on_phone"));
        Object check = op.get("viewer_check");
        this.viewerCheck = this.kind == Kind.HELP && !mainInput && check instanceof String
                && ((String) check).matches("[0-9]{6}") ? (String) check : null;
        this.viewOnly = this.kind == Kind.ASSISTING && !mainInput && !onPhone && Boolean.TRUE.equals(op.get("view_only"));
        String type = MiniJson.getString(op, "kind");
        this.viewer="viewer".equals(type)||("once".equals(type) && Boolean.TRUE.equals(op.get("viewer")));
        if ("session".equals(type)||"once".equals(type)) this.detail = MiniJson.getString(op, "tool");
        else if ("help".equals(type)) this.detail = MiniJson.getString(op, "reason");
        else if ("tap".equals(type)) this.detail = op.get("long_press_ms") != null ? "long_press" : "tap";
        else this.detail = type;
    }

    long remainingMillis() {
        // The 55-second deadline ends at takeover. The daemon rotates the card
        // and keeps it in the authenticated queue until handback or teardown.
        if (kind == Kind.ASSISTING) return Long.MAX_VALUE;
        return Math.max(0, TimeUnit.NANOSECONDS.toMillis(deadline - System.nanoTime()));
    }

    // A strict subset of the daemon's outbound packages. Commerce apps also
    // support submit, and generic taps in a chat app can grant access or pay.
    private String chatApp(boolean zh) {
        if (chatPackage == null) return null;
        switch (chatPackage) {
            case "com.tencent.mm": return zh ? "微信" : "WeChat";
            case "com.tencent.mobileqq": return "QQ";
            case "com.alibaba.android.rimet": return zh ? "钉钉" : "DingTalk";
            case "com.ss.android.lark": return zh ? "飞书" : "Lark";
            case "org.telegram.messenger": return "Telegram";
            case "com.android.mms": return zh ? "短信" : "Messaging";
            case "com.google.android.apps.messaging": return zh ? "Google 信息" : "Google Messages";
            default: return null;
        }
    }

    private Kind classify(Map<String, Object> op, boolean once) {
        String type = MiniJson.getString(op, "kind");
        if ("app_access".equals(type)) {
            if (!Boolean.TRUE.equals(op.get("quick_allow")) || chatPackage==null || chatPackage.length()>40
                    || requestedActions==null || !requestedActions.contains("launch")) return Kind.REVIEW;
            for (Object action : requestedActions) {
                if (!"launch".equals(action) && !"tap".equals(action) && !"swipe".equals(action)
                        && !"destroy".equals(action)) return Kind.REVIEW;
            }
            return Kind.SESSION;
        }
        if ("session".equals(type)) return Kind.SESSION;
        if ("help".equals(type)) return Kind.HELP;
        if ("assisting".equals(type)) return Kind.ASSISTING;
        if (!once || chatApp(false) == null || MiniJson.getInt(op, "display_id", 0) <= 0) return Kind.REVIEW;
        if ("tap".equals(type) && op.get("long_press_ms") == null) {
            // Only the daemon's matched keyword is available. A blind coordinate
            // tap has no keyword, even when the agent claims it means "send".
            String keyword = MiniJson.getString(op, "keyword");
            if ("发送".equals(keyword) || "send".equalsIgnoreCase(keyword)) return Kind.SEND;
            if ("回复".equals(keyword) || "reply".equalsIgnoreCase(keyword)) return Kind.REPLY;
        } else if ("input".equals(type) && Boolean.TRUE.equals(op.get("submit"))
                && op.get("clear_first") instanceof Boolean) {
            int count = MiniJson.getInt(op, "characters", 0);
            if (count > 0 && count <= 4096) {
                return Boolean.TRUE.equals(op.get("clear_first")) ? Kind.REPLACE_AND_SUBMIT : Kind.SUBMIT;
            }
        }
        return Kind.REVIEW;
    }

    // Render only fixed strings. Never copy a tool name or a parameter to SystemUI.
    private String summary(boolean zh) {
        switch (detail == null ? "" : detail) {
            case "viewer": return zh ? "投屏控制" : "Viewer control";
            case "claim_shared_messages":
                if (kind != Kind.SESSION) return zh ? "领取并确认这一批消息" : "Claim and confirm one batch";
                return zh ? "会话授权 · 领取并确认消息" : "Session · Claim and confirm batches";
            case "ack_shared_messages":
                if (kind != Kind.SESSION) return zh ? "确认本次订阅进度" : "Confirm progress once";
                return zh ? "会话授权 · 确认订阅进度" : "Session · Confirm subscription progress";
            case "manage_virtual_display": return zh ? "管理副屏" : "Manage displays";
            case "destroy": return zh ? "销毁副屏" : "Destroy display";
            case "create": return zh ? "创建副屏" : "Create display";
            case "reopen": return zh ? "重开应用" : "Reopen app";
            case "launch_app": return zh ? "打开应用" : "Open app";
            case "batch": return zh ? "连续操作" : "Multiple actions";
            case "input":
            case "input_text": return zh ? "输入文字" : "Enter text";
            case "tap": return zh ? "点按" : "Tap";
            case "unidentified_tap_session": return zh ? "会话授权 · 未识别点按" : "Session · Unidentified taps";
            case "double_tap": return zh ? "双击" : "Double tap";
            case "long_press": return zh ? "长按" : "Long press";
            case "swipe": return zh ? "滑动" : "Swipe";
            case "read_scroll_feed": return zh ? "滚动阅读" : "Scroll and read";
            case "press_key": return zh ? "按键" : "Press key";
            case "handoff": return zh ? "移交应用" : "Hand off app";
            default: return zh ? "操作副屏" : "Display control";
        }
    }

    boolean appRequest() { return requestedActions != null; }

    // Only the validated package and fixed capability labels go to the
    // private notification. The client-supplied purpose stays in Manager.
    String appSummary(boolean zh) {
        StringBuilder text = new StringBuilder(chatPackage);
        text.append(zh ? "\n启动并查看" : "\nLaunch and view");
        if (requestedActions.contains("tap")) text.append(zh ? " · 点按" : " · Tap");
        if (requestedActions.contains("swipe")) text.append(zh ? " · 滑动" : " · Swipe");
        if (requestedActions.contains("text")) text.append(zh ? " · 输入" : " · Type");
        if (requestedActions.contains("key")) text.append(zh ? " · 按键" : " · Keys");
        if (requestedActions.contains("submit")) text.append(zh ? " · 提交" : " · Submit");
        if (requestedActions.contains("destroy")) text.append(zh ? " · 关闭副屏" : " · End display");
        return text.toString();
    }

    String source(boolean zh) {
        return viewer ? (zh ? "桌面投屏" : "Viewer") : "MCP";
    }

    String title(boolean zh) {
        if (appRequest()) return name + (zh ? " 申请临时访问应用" : " requests temporary app access");
        String action;
        switch (kind) {
            case HELP:
                if (mainInput) return (zh ? "请在主屏输入" : "Type on the main screen") + appSuffix(zh);
                if ("login".equals(detail)) return zh ? "请在手机上登录" : "Sign-in needed on your phone";
                if ("verification".equals(detail)) return zh ? "请在手机上完成验证" : "Verify on your phone";
                return zh ? "请在手机上手动输入" : "Type on your phone";
            case ASSISTING:
                if (onPhone) return (zh ? "正在主屏操作" : "You have control on your phone") + appSuffix(zh);
                if (mainInput) {
                    String app = chatApp(zh);
                    if (app == null) app = zh ? "原应用" : "the app";
                    return zh ? "请在主屏打开" + app : "Open " + app + " on the main screen";
                }
                String held = zh ? "你已接手副屏 " + displayId : "You control display " + displayId;
                return viewOnly ? held + (zh ? " · 电脑可观看" : " · Desktop viewing on") : held;
            case SESSION:
                String scope = chatPackage == null ? "" : (zh ? "应用会话 · " : "App session · ");
                return scope + summary(zh) + appSuffix(zh);
            case SEND: action = zh ? "发送消息" : "Send message"; break;
            case REPLY: action = zh ? "回复消息" : "Reply to message"; break;
            case SUBMIT: action = zh ? "输入并提交" : "Type and submit"; break;
            case REPLACE_AND_SUBMIT: action = zh ? "替换文字并提交" : "Replace text and submit"; break;
            default: return summary(zh) + appSuffix(zh) + (zh ? " · 请在棱镜管理中确认" : " · Review in Prism Manager");
        }
        return chatApp(zh) + " · " + action;
    }

    private String appSuffix(boolean zh) {
        String app = chatApp(zh);
        return app == null ? "" : " · " + app;
    }

    String handbackHint(boolean zh) {
        if (onPhone || mainInput) {
            return zh ? "完成后回桌面，再交还给 " + name + " 继续操作"
                    : "Go Home when done. Hand back to let " + name + " continue.";
        }
        return zh ? "交还后，" + name + " 可查看和操作副屏"
                : "Hand back to let " + name + " see and control this display";
    }

    String allowAction() {
        switch (kind) {
            case SESSION: return ApprovalReceiver.ALLOW;
            case SEND:
            case REPLY:
            case SUBMIT:
            case REPLACE_AND_SUBMIT: return ApprovalReceiver.ALLOW_ONCE;
            default: return null;
        }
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
            Map<String, Object> op = MiniJson.getMap(row, "operation");
            String kind = MiniJson.getString(op, "kind");
            int seconds = MiniJson.getInt(row, "seconds", 0);
            if ("app_access".equals(kind)) {
                String pkg = MiniJson.getString(op,"package");
                List<Object> actions = MiniJson.getList(op,"actions");
                if (pkg==null || pkg.length()>255 || !pkg.matches("[a-zA-Z][a-zA-Z0-9_]*(\\.[a-zA-Z][a-zA-Z0-9_]*)+")
                        || actions==null || !actions.contains("launch")) continue;
            }
            boolean help = "help".equals(kind), privateDisplay = "assisting".equals(kind);
            if (help || privateDisplay) {
                String reason = MiniJson.getString(op, "reason");
                if (MiniJson.getInt(op, "display_id", 0) <= 0 || !("login".equals(reason)
                        || "verification".equals(reason) || "manual_input".equals(reason)
                        || "main_screen_input".equals(reason))) continue;
                if (op.containsKey("on_phone") && !(op.get("on_phone") instanceof Boolean)) continue;
                if (help && Boolean.TRUE.equals(op.get("on_phone"))) continue;
            }
            if (request == null || !request.matches("[0-9a-f]{64}") ||
                    pin == null || !pin.matches("[0-9a-f]{96}") ||
                    name == null || name.isEmpty() || (!privateDisplay && (seconds < 1 || seconds > 56)) ||
                    !(help || privateDisplay || "app_access".equals(kind) || "once".equals(kind) || "session".equals(kind) || "viewer".equals(kind) ||
                      "unidentified_tap_session".equals(kind) || "tap".equals(kind) || "double_tap".equals(kind) ||
                      "swipe".equals(kind) || "input".equals(kind))) continue;
            List<Object> choices = MiniJson.getList(row, "duration_options");
            ApprovalPrompt prompt = new ApprovalPrompt(request, pin, name, seconds, op,
                    Boolean.TRUE.equals(row.get("allow_once")), choices != null && choices.size() > 1);
            result.put(request, prompt);
        }
        return result;
    }

    /** A stale click can never approve the current card by position or agent name. */
    static String decision(Map<String, ApprovalPrompt> current, String key, String action) {
        ApprovalPrompt prompt = current.get(key);
        if (prompt == null || action == null) return null;
        Map<String, Object> reply = new LinkedHashMap<>();
        reply.put("request", prompt.request);
        reply.put("sha384", prompt.pin);
        if (prompt.kind == Kind.ASSISTING) {
            if (!ApprovalReceiver.HAND_BACK.equals(action)) return null;
            reply.put("help_action", "return");
            return MiniJson.stringify(reply);
        }
        if (prompt.kind == Kind.HELP) {
            if (ApprovalReceiver.WATCH.equals(action) && prompt.viewerCheck != null) {
                reply.put("help_action", "take_with_viewer");
                reply.put("viewer_check", prompt.viewerCheck);
                return MiniJson.stringify(reply);
            }
            if (!ApprovalReceiver.TAKE.equals(action) && !ApprovalReceiver.DENY.equals(action)) return null;
            reply.put("help_action", ApprovalReceiver.TAKE.equals(action) ? "take" : "decline");
            return MiniJson.stringify(reply);
        }
        boolean allow = action.equals(prompt.allowAction());
        if (!allow && !ApprovalReceiver.DENY.equals(action)) return null;
        reply.put("allow", allow);
        reply.put("source", "notification");
        if (ApprovalReceiver.ALLOW_ONCE.equals(action)) reply.put("notification_once", true);
        return MiniJson.stringify(reply);
    }
}
