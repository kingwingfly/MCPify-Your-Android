package io.local.phonebridge;

import android.app.KeyguardManager;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.SharedPreferences;
import java.lang.reflect.Field;
import java.lang.reflect.Proxy;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.TimeUnit;

// Stand-ins for the two Android endpoints of the real notification controller.
final class MainActivity {}
final class BridgeApp {
    static BridgeIpcServer ensureIpc(Context context) { throw new AssertionError("Unexpected IPC startup"); }
}
final class BridgeIpcServer {
    ApprovalNotifications approvals;
    int decisions;
    String result = "{\"ok\":true}";
    Map<String, Object> last;
    String callUiRpc(String method, String payload) {
        if (!"decide_operation".equals(method)) throw new AssertionError(method);
        last = MiniJson.parseObject(payload);
        decisions++;
        return result;
    }
}

public final class ApprovalNotificationsTest extends Context {
    boolean permission = true, channel = true;
    int active, blockedChecks, deviceChecks;
    final CountDownLatch waiting = new CountDownLatch(1);
    final java.util.Set<Integer> ids = new java.util.HashSet<>();
    private final KeyguardManager lock = new KeyguardManager() {
        @Override public boolean isKeyguardLocked() {
            if (blockedChecks == 0) return false;
            if (blockedChecks < 0) waiting.countDown();
            else blockedChecks--;
            return true;
        }
        @Override public boolean isDeviceLocked() {
            if (deviceChecks == 0) return false;
            deviceChecks--;
            return true;
        }
    };
    Notification lastAlert;
    private final NotificationManager manager = new NotificationManager() {
        @Override public boolean areNotificationsEnabled() { return permission; }
        @Override public NotificationChannel getNotificationChannel(String id) {
            return channel ? null : new NotificationChannel(id, "", 0);
        }
        @Override public void notify(int id, Notification notification) {
            lastAlert = notification;
            if (ids.add(id)) active++;
        }
        @Override public void cancel(int id) { if (ids.remove(id)) active--; }
    };

    @Override public Object getSystemService(String name) {
        return KEYGUARD_SERVICE.equals(name) ? lock : manager;
    }
    @Override public SharedPreferences getSharedPreferences(String name, int mode) {
        return (SharedPreferences) Proxy.newProxyInstance(getClass().getClassLoader(),
                new Class<?>[]{SharedPreferences.class}, (o, method, args) -> "system");
    }

    private static void drain(ExecutorService worker) throws Exception {
        worker.submit(() -> {}).get(3, TimeUnit.SECONDS);
    }

    private void pairing(ApprovalNotifications alerts, ExecutorService worker) throws Exception {
        alerts.update(List.of(), true);
        drain(worker);
        Notification pairing = lastAlert;
        if (active != 1 || !ids.contains(0) || pairing.actions != null
                || pairing.visibility != Notification.VISIBILITY_PRIVATE
                || pairing.publicVersion == null || pairing.publicVersion.actions != null)
            throw new AssertionError("Pairing must be a private review-only card");
        alerts.update(List.of(), true);
        drain(worker);
        if (lastAlert != pairing) throw new AssertionError("Duplicate pairing alert");
        List<Object> operations = List.of(ApprovalPromptTest.row(Map.of("kind", "session")));
        alerts.update(operations, true);
        drain(worker);
        Notification session = lastAlert;
        if (active != 2 || session == pairing) throw new AssertionError("Missing operation");
        alerts.update(operations, false);
        drain(worker);
        if (active != 1 || ids.contains(0) || lastAlert != session)
            throw new AssertionError("Clearing pairing changed the operation");
        alerts.update(List.of(), true);
        drain(worker);
        alerts.update(null);
        drain(worker);
        if (active != 0) throw new AssertionError("Pairing alert survived disconnect");
        channel = false;
        alerts.update(List.of(), true);
        drain(worker);
        if (active != 0) throw new AssertionError("Pairing bypassed muted alerts");
        channel = true;
        alerts.update(List.of());
        drain(worker);
    }

    private void durations(ApprovalNotifications alerts, ExecutorService worker) throws Exception {
        BridgeIpcServer ipc = new BridgeIpcServer();
        String id = ApprovalPromptTest.ID;
        Map<String, Object> card = new java.util.HashMap<>(ApprovalPromptTest.row(Map.of("kind", "session")));
        card.put("duration_options", List.of(Map.of("minutes", 10), Map.of("minutes", 30),
                Map.of("minutes", 60), "until_disconnect"));
        alerts.update(List.of(card));
        drain(worker);
        Notification.Action[] buttons = lastAlert.actions;
        if (buttons.length != 3 || !buttons[1].isAuthenticationRequired() || !buttons[2].isAuthenticationRequired()
                || !buttons[2].title.toString().contains("10")) throw new AssertionError("Duration buttons missing");
        // The chooser is navigation only. A stale change-duration broadcast
        // must be ignored, and the quick approval always keeps the default.
        alerts.handle(ipc, "io.local.phonebridge.CHANGE_DURATION", id, new BroadcastReceiver.PendingResult());
        drain(worker);
        if (ipc.decisions != 0 || active != 1) throw new AssertionError("Picker changed access");
        alerts.handle(ipc, ApprovalReceiver.ALLOW, id, new BroadcastReceiver.PendingResult());
        drain(worker);
        if (ipc.decisions != 1 || ipc.last.containsKey("duration") || !"notification".equals(ipc.last.get("source")))
            throw new AssertionError("Notification must keep the ten-minute default");
        alerts.update(List.of());
        drain(worker);
    }

    private void handBack(ApprovalNotifications alerts, ExecutorService worker) throws Exception {
        BridgeIpcServer ipc = new BridgeIpcServer();
        String id = "89".repeat(32);
        alerts.update(List.of(Map.of("name", "demo", "request", id, "sha384", ApprovalPromptTest.PIN,
                "operation", Map.of("kind", "assisting", "display_id", 7, "reason", "verification"))));
        drain(worker);
        Notification held = lastAlert;
        if (active != 1 || held.timeoutAfter != 0 || (held.flags & Notification.FLAG_ONGOING_EVENT) == 0
                || held.visibility != Notification.VISIBILITY_PRIVATE || held.publicVersion.actions != null
                || held.actions.length != 2 || !held.actions[1].isAuthenticationRequired()
                || !List.of("Hand back", "交还副屏").contains(held.actions[1].title))
            throw new AssertionError("Missing private, authenticated handback action");
        // An uncertain response must leave a usable button without sending a second decision.
        blockedChecks = 2;
        deviceChecks = 2;
        ipc.result = "{\"ok\":false,\"error\":\"rpc_timeout\"}";
        alerts.handle(ipc, ApprovalReceiver.HAND_BACK, id, new BroadcastReceiver.PendingResult());
        drain(worker);
        if (blockedChecks != 0 || deviceChecks != 0 || ipc.decisions != 1 || lastAlert == held
                || lastAlert.timeoutAfter != 0 || active != 1 || !ipc.last.equals(Map.of("request", id,
                        "sha384", ApprovalPromptTest.PIN, "help_action", "return")))
            throw new AssertionError("Handback did not wait for unlock or rearm safely");
        ipc.result = "{\"ok\":true}";
        alerts.handle(ipc, ApprovalReceiver.HAND_BACK, id, new BroadcastReceiver.PendingResult());
        drain(worker);
        if (ipc.decisions != 2) throw new AssertionError("Explicit handback failed");
        alerts.update(List.of());
        alerts.handle(ipc, ApprovalReceiver.HAND_BACK, id, new BroadcastReceiver.PendingResult());
        drain(worker);
        if (ipc.decisions != 2 || active != 0) throw new AssertionError("Retired handback action");
    }

    private void moveToPhone(ApprovalNotifications alerts, ExecutorService worker) throws Exception {
        BridgeIpcServer ipc = new BridgeIpcServer();
        String old = "ac".repeat(32), moved = "ba".repeat(32);
        for (String request : List.of(old, moved)) {
            alerts.update(List.of(Map.of("name", "demo", "request", request, "sha384", ApprovalPromptTest.PIN,
                    "operation", Map.of("kind", "assisting", "display_id", 7, "reason", "main_screen_input",
                            "on_phone", moved.equals(request)))));
            drain(worker);
            if (active != 1 || lastAlert.actions.length != 2 || lastAlert.publicVersion.actions != null
                    || !lastAlert.actions[1].isAuthenticationRequired() || lastAlert.timeoutAfter != 0)
                throw new AssertionError("Main-screen takeover notification lost privacy or handback");
        }
        alerts.handle(ipc, ApprovalReceiver.HAND_BACK, old, new BroadcastReceiver.PendingResult());
        drain(worker);
        if (ipc.decisions != 0) throw new AssertionError("Stale handback after move");
        Notification first = lastAlert;
        ipc.result = "{\"ok\":false,\"error\":\"FOREGROUND_CONFLICT\"}";
        alerts.handle(ipc, ApprovalReceiver.HAND_BACK, moved, new BroadcastReceiver.PendingResult());
        drain(worker);
        if (ipc.decisions != 1 || lastAlert == first || active != 1)
            throw new AssertionError("Failed handback must rearm, never replay");
        ipc.result = "{\"ok\":true}";
        alerts.handle(ipc, ApprovalReceiver.HAND_BACK, moved, new BroadcastReceiver.PendingResult());
        drain(worker);
        if (ipc.decisions != 2 || !ipc.last.equals(Map.of("request", moved, "sha384",
                ApprovalPromptTest.PIN, "help_action", "return"))) throw new AssertionError("Wrong handback");
        alerts.update(List.of());
        drain(worker);
    }

    public static void main(String[] args) throws Exception {
        ApprovalNotificationsTest app = new ApprovalNotificationsTest();
        ApprovalNotifications alerts = new ApprovalNotifications(app);
        Field field = ApprovalNotifications.class.getDeclaredField("worker");
        field.setAccessible(true);
        ExecutorService worker = (ExecutorService) field.get(alerts);
        BridgeIpcServer ipc = new BridgeIpcServer();
        String id = ApprovalPromptTest.ID;
        List<Object> rows = List.of(ApprovalPromptTest.row(Map.of("kind", "session")));
        try {
            for (String mode : List.of("enabled", "disabled", "enabled", "muted", "enabled")) {
                app.permission = !mode.equals("disabled");
                app.channel = !mode.equals("muted");
                int allowed = mode.equals("enabled") ? 1 : 0;
                alerts.update(rows);
                drain(worker);
                if (allowed == 1 && (app.lastAlert == null ||
                        app.lastAlert.visibility != Notification.VISIBILITY_PRIVATE ||
                        app.lastAlert.publicVersion == null || app.lastAlert.publicVersion == app.lastAlert))
                    throw new AssertionError("Missing private notification and redacted lock-screen card");
                int before = ipc.decisions;
                alerts.handle(ipc, ApprovalReceiver.ALLOW, id, new BroadcastReceiver.PendingResult());
                drain(worker);
                if (ipc.decisions != before + allowed || app.active != allowed)
                    throw new AssertionError("Notification state mismatch in " + mode);
            }
            alerts.update(List.of());
            alerts.handle(ipc, ApprovalReceiver.ALLOW, id, new BroadcastReceiver.PendingResult());
            drain(worker);
            if (app.active != 0 || ipc.decisions != 3) throw new AssertionError("Stale action");
            alerts.update(List.of(ApprovalPromptTest.row(Map.of("kind", "tap", "package", "com.tencent.mobileqq",
                    "display_id", 2, "keyword", "发送"))));
            alerts.handle(ipc, ApprovalReceiver.ALLOW, id, new BroadcastReceiver.PendingResult());
            alerts.handle(ipc, ApprovalReceiver.ALLOW_ONCE, id, new BroadcastReceiver.PendingResult());
            drain(worker);
            if (app.active != 1 || ipc.decisions != 4 || !ipc.last.equals(Map.of("request", id,
                    "sha384", ApprovalPromptTest.PIN, "allow", true, "notification_once", true, "source", "notification"))) throw new AssertionError("Chat decision");
            alerts.update(List.of());
            alerts.handle(ipc, ApprovalReceiver.ALLOW_ONCE, id, new BroadcastReceiver.PendingResult());
            drain(worker);
            if (app.active != 0 || ipc.decisions != 4) throw new AssertionError("Stale allow once");
            alerts.update(List.of(ApprovalPromptTest.row(Map.of("kind", "help", "display_id", 3,
                    "reason", "manual_input"))));
            alerts.handle(ipc, ApprovalReceiver.ALLOW_ONCE, id, new BroadcastReceiver.PendingResult());
            alerts.handle(ipc, ApprovalReceiver.WATCH, id, new BroadcastReceiver.PendingResult());
            alerts.handle(ipc, ApprovalReceiver.TAKE, id, new BroadcastReceiver.PendingResult());
            drain(worker);
            if (app.active != 1 || ipc.decisions != 5 || !ipc.last.equals(Map.of("request", id,
                    "sha384", ApprovalPromptTest.PIN, "help_action", "take"))) throw new AssertionError("Take over");
            alerts.handle(ipc, ApprovalReceiver.DENY, id, new BroadcastReceiver.PendingResult());
            drain(worker);
            if (ipc.decisions != 6 || !"decline".equals(ipc.last.get("help_action")))
                throw new AssertionError("Decline help");
            String next = "67".repeat(32);
            alerts.update(List.of(Map.of("name", "demo", "request", next, "sha384", ApprovalPromptTest.PIN,
                    "operation", Map.of("kind", "assisting", "display_id", 3, "reason", "manual_input"))));
            alerts.handle(ipc, ApprovalReceiver.WATCH, id, new BroadcastReceiver.PendingResult());
            alerts.handle(ipc, ApprovalReceiver.TAKE, id, new BroadcastReceiver.PendingResult());
            for (String action : List.of(ApprovalReceiver.ALLOW, ApprovalReceiver.ALLOW_ONCE,
                    ApprovalReceiver.DENY, ApprovalReceiver.TAKE, ApprovalReceiver.WATCH)) {
                alerts.handle(ipc, action, next, new BroadcastReceiver.PendingResult());
            }
            drain(worker);
            if (ipc.decisions != 6 || app.active != 1) throw new AssertionError("Wrong action handed back a display");
            alerts.update(rows);
            drain(worker);
            Notification original = app.lastAlert;
            app.blockedChecks = 3;
            app.deviceChecks = 2;
            alerts.handle(ipc, ApprovalReceiver.ALLOW, id, new BroadcastReceiver.PendingResult());
            drain(worker);
            if (ipc.decisions != 7 || app.blockedChecks != 0 || app.deviceChecks != 0
                    || app.lastAlert != original) throw new AssertionError("Did not wait for unlock");
            for (String error : List.of("PHONE_LOCKED", "rpc_timeout")) {
                int before = ipc.decisions;
                ipc.result = "{\"ok\":false,\"error\":\"" + error + "\"}";
                alerts.handle(ipc, ApprovalReceiver.ALLOW, id, new BroadcastReceiver.PendingResult());
                drain(worker);
                if (ipc.decisions != before + 1 || app.active != 1 || app.lastAlert == original
                        || app.lastAlert.timeoutAfter >= original.timeoutAfter || app.lastAlert.timeoutAfter <= 0)
                    throw new AssertionError("Rearm changed the deadline or replayed a decision");
                original = app.lastAlert;
            }
            app.blockedChecks = -1;
            alerts.handle(ipc, ApprovalReceiver.ALLOW, id, new BroadcastReceiver.PendingResult());
            if (!app.waiting.await(1, TimeUnit.SECONDS)) throw new AssertionError("No unlock check");
            alerts.update(List.of());
            drain(worker);
            if (ipc.decisions != 9 || app.active != 0) throw new AssertionError("Request expired during unlock");
            app.handBack(alerts, worker);
            app.moveToPhone(alerts, worker);
            app.durations(alerts, worker);
            app.pairing(alerts, worker);
            System.out.println("Notification permissions, pairing, unlock, handback, stale actions and recovery passed");
        } finally {
            worker.shutdownNow();
        }
    }
}
