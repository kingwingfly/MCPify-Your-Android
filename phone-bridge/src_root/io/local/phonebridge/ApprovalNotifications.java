package io.local.phonebridge;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;

import java.security.SecureRandom;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;

/** Notifications are disposable views of the daemon queue, never an approval store. */
final class ApprovalNotifications {
    private static final String CHANNEL = "prism_approvals_v1";
    private static final int ICON = 0x7f010005; // mipmap/ic_notification
    private final Context context;
    private final NotificationManager manager;
    private final ExecutorService worker = Executors.newSingleThreadExecutor();
    private final SecureRandom random = new SecureRandom();
    private final Map<String, Integer> shown = new HashMap<>();
    private volatile Map<String, ApprovalPrompt> current;
    private boolean initialized;

    ApprovalNotifications(Context context) {
        this.context = context;
        manager = (NotificationManager) context.getSystemService(Context.NOTIFICATION_SERVICE);
    }

    boolean enabled() {
        if (manager == null || !manager.areNotificationsEnabled()) return false;
        NotificationChannel channel = manager.getNotificationChannel(CHANNEL);
        return channel == null || channel.getImportance() != 0;
    }

    synchronized void update(List<Object> operations) {
        current = operations == null ? null : ApprovalPrompt.parse(operations);
        notifyAll();
        worker.execute(this::refresh);
    }

    private synchronized void awaitSnapshot() throws InterruptedException {
        long until = System.nanoTime() + TimeUnit.SECONDS.toNanos(3);
        while (current == null) {
            long left = until - System.nanoTime();
            if (left <= 0) return;
            TimeUnit.NANOSECONDS.timedWait(this, left);
        }
    }

    void handle(BridgeIpcServer ipc, String action, String request, BroadcastReceiver.PendingResult pending) {
        worker.execute(() -> {
            try {
                // A cold launch must wait for a signed peer to send the current queue.
                awaitSnapshot();
                Map<String, ApprovalPrompt> snapshot = current;
                if (snapshot != null && !ApprovalReceiver.WAKE.equals(action) && request != null && enabled()) {
                    String reply = ApprovalPrompt.decision(snapshot, request, action);
                    if (reply != null) ipc.callUiRpc("decide_operation", reply);
                }
                refresh();
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            } finally {
                pending.finish();
            }
        });
    }

    private void refresh() {
        try {
            if (manager == null) return;
            if (!initialized) {
                // Manager owns only approval notifications. Drop remnants of a killed process.
                manager.cancelAll();
                initialized = true;
            }
            Map<String, ApprovalPrompt> snapshot = current;
            if (snapshot == null || !enabled()) snapshot = Collections.emptyMap();
            for (String key : new java.util.ArrayList<>(shown.keySet())) {
                if (!snapshot.containsKey(key)) manager.cancel(shown.remove(key));
            }
            if (snapshot.isEmpty()) return;
            String mode = context.getSharedPreferences("prism_ui_prefs", Context.MODE_PRIVATE)
                    .getString("lang_mode", "system");
            boolean zh = "zh".equals("system".equals(mode) ? Locale.getDefault().getLanguage() : mode);
            manager.createNotificationChannel(new NotificationChannel(CHANNEL,
                    zh ? "Agent 授权" : "Agent approvals", NotificationManager.IMPORTANCE_HIGH));
            for (ApprovalPrompt prompt : snapshot.values()) {
                if (shown.containsKey(prompt.request)) continue;
                int id;
                do { id = random.nextInt(); } while (shown.containsValue(id));
                manager.notify(id, build(prompt, zh, id));
                shown.put(prompt.request, id);
            }
        } catch (RuntimeException unavailable) {
            // Manager's pending list remains available if the OS blocks notifications.
        }
    }

    private PendingIntent button(ApprovalPrompt prompt, String action, int id) {
        Intent target = new Intent(context, ApprovalReceiver.class)
                .setAction(action).putExtra("request", prompt.request);
        // Extras do not distinguish PendingIntents. Cancel any collision, never update an old token.
        return PendingIntent.getBroadcast(context, id, target, PendingIntent.FLAG_ONE_SHOT
                | PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_CANCEL_CURRENT);
    }

    private Notification.Action action(String label, PendingIntent target) {
        return new Notification.Action.Builder(null, label, target)
                .setAuthenticationRequired(true).build();
    }

    private Notification build(ApprovalPrompt prompt, boolean zh, int id) {
        Intent open = new Intent(context, MainActivity.class).setAction("android.intent.action.MAIN")
                .putExtra("io.local.phonebridge.REVIEW", true);
        PendingIntent review = PendingIntent.getActivity(context, 0, open, PendingIntent.FLAG_IMMUTABLE);
        // Android chooses the detailed card or the redacted lock-screen
        // variant according to the owner's settings. The latter only opens
        // Manager and has no approval PendingIntent or request metadata.
        Notification redacted = new Notification.Builder(context, CHANNEL)
                .setSmallIcon(ICON)
                .setContentTitle(zh ? "有待确认的 Agent 请求" : "Agent approval requested")
                .setContentText(zh ? "解锁后查看并处理" : "Unlock to review")
                .setContentIntent(review)
                .setAllowSystemGeneratedContextualActions(false)
                .build();
        Notification.Builder notification = new Notification.Builder(context, CHANNEL)
                .setSmallIcon(ICON)
                .setContentTitle(prompt.title(zh))
                .setContentText(prompt.name + " · " + prompt.pin.substring(0, 12))
                .setContentIntent(review)
                .setOnlyAlertOnce(true)
                .setAllowSystemGeneratedContextualActions(false)
                .setVisibility(Notification.VISIBILITY_PRIVATE)
                .setPublicVersion(redacted);
        if (prompt.kind == ApprovalPrompt.Kind.ASSISTING) {
            return notification.addAction(action(zh ? "查看" : "Review", review)).build();
        }
        notification.setTimeoutAfter(prompt.seconds * 1000L)
                .addAction(action(zh ? "拒绝" : "Deny", button(prompt, ApprovalReceiver.DENY, id)));
        if (prompt.kind == ApprovalPrompt.Kind.HELP) {
            return notification.addAction(action(zh ? "查看" : "Review", review))
                    .addAction(action(zh ? "接手" : "Take over", button(prompt, ApprovalReceiver.TAKE, id))).build();
        }
        if (prompt.kind != ApprovalPrompt.Kind.SESSION) {
            notification.addAction(action(zh ? "查看" : "Review", review));
        }
        String allow = prompt.allowAction();
        if (allow != null) {
            String label = prompt.kind == ApprovalPrompt.Kind.SESSION
                    ? (zh ? "允许 10 分钟" : "Allow 10 min") : (zh ? "允许一次" : "Allow once");
            notification.addAction(action(label, button(prompt, allow, id)));
        }
        return notification.build();
    }
}
