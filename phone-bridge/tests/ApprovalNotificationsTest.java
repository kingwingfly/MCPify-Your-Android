package io.local.phonebridge;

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
import java.util.concurrent.ExecutorService;
import java.util.concurrent.TimeUnit;

// Stand-ins for the two Android endpoints of the real notification controller.
final class MainActivity {}
final class ApprovalReceiver {
    static final String WAKE = "wake", ALLOW = "allow", DENY = "deny";
}
final class BridgeIpcServer {
    int decisions;
    String callUiRpc(String method, String payload) {
        if (!"decide_operation".equals(method)) throw new AssertionError(method);
        decisions++;
        return "";
    }
}

public final class ApprovalNotificationsTest extends Context {
    boolean permission = true, channel = true;
    int active;
    private final NotificationManager manager = new NotificationManager() {
        @Override public boolean areNotificationsEnabled() { return permission; }
        @Override public NotificationChannel getNotificationChannel(String id) {
            return channel ? null : new NotificationChannel(id, "", 0);
        }
        @Override public void notify(int id, Notification notification) { active++; }
        @Override public void cancel(int id) { active--; }
    };

    @Override public Object getSystemService(String name) { return manager; }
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
        String id = "ab".repeat(32);
        List<Object> rows = List.of(Map.of("request", id, "sha384", "cd".repeat(48), "name", "demo",
                "seconds", 45, "operation", Map.of("kind", "session")));
        try {
            for (String mode : List.of("enabled", "disabled", "enabled", "muted", "enabled")) {
                app.permission = !mode.equals("disabled");
                app.channel = !mode.equals("muted");
                int allowed = mode.equals("enabled") ? 1 : 0;
                alerts.update(rows);
                drain(worker);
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
            System.out.println("Notification permission, channel, stale action and recovery passed");
        } finally {
            worker.shutdownNow();
        }
    }
}
