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
                    "sha384", ApprovalPromptTest.PIN, "allow", true, "notification_once", true))) throw new AssertionError("Chat decision");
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
            if (ipc.decisions != 6 || app.active != 1) throw new AssertionError("Notification handed back a display");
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
            System.out.println("Notification permissions, unlock, callback, stale actions and recovery passed");
        } finally {
            worker.shutdownNow();
        }
    }
}
