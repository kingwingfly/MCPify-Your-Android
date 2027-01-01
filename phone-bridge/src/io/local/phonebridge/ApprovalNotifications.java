package io.local.phonebridge;

import android.app.KeyguardManager;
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
    private static final int PAIRING_ID = 0;
    private static final int ICON = 0x7f010005; // mipmap/ic_notification
    private final Context context;
    private final NotificationManager manager;
    private final ExecutorService worker = Executors.newSingleThreadExecutor();
    private final SecureRandom random = new SecureRandom();
    private final Map<String, Integer> shown = new HashMap<>();
    private volatile Map<String, ApprovalPrompt> current;
    private boolean pairingPending, pairingShown;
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

    void update(List<Object> operations) {
        update(operations, false);
    }

    synchronized void update(List<Object> operations, boolean pairingPending) {
        current = operations == null ? null : ApprovalPrompt.parse(operations);
        this.pairingPending = operations != null && pairingPending;
        notifyAll();
        worker.execute(() -> refresh(null));
    }

    private synchronized void awaitSnapshot(long until) throws InterruptedException {
        while (current == null) {
            long left = until - System.nanoTime();
            if (left <= 0) return;
            TimeUnit.NANOSECONDS.timedWait(this, left);
        }
    }

    // SystemUI can consume the one-shot action while Keyguard is still leaving
    // the screen. Wait on the worker, then submit once. The daemon independently
    // checks Keyguard, the current request, and the deadline under its own rules.
    private boolean deliver(BridgeIpcServer ipc, String request, String action, String reply, long until)
            throws InterruptedException {
        KeyguardManager lock = (KeyguardManager) context.getSystemService(Context.KEYGUARD_SERVICE);
        if (lock == null) return false;
        int unlocked = 0;
        while (System.nanoTime() < until) {
            Map<String, ApprovalPrompt> snapshot = current;
            ApprovalPrompt prompt = snapshot == null ? null : snapshot.get(request);
            if (prompt == null || prompt.remainingMillis() == 0
                    || !reply.equals(ApprovalPrompt.decision(snapshot, request, action))) return false;
            unlocked = lock.isKeyguardLocked() || lock.isDeviceLocked() ? 0 : unlocked + 1;
            if (unlocked >= 3) {
                if (!enabled()) return false;
                String result = ipc.callUiRpc("decide_operation", reply);
                return Boolean.TRUE.equals(MiniJson.parseObject(result).get("ok"));
            }
            Thread.sleep(60);
        }
        return false;
    }

    void handle(BridgeIpcServer ipc, String action, String request, BroadcastReceiver.PendingResult pending) {
        long until = System.nanoTime() + TimeUnit.SECONDS.toNanos(3);
        worker.execute(() -> {
            String rearm = null;
            try {
                // A cold launch must wait for a signed peer to send the current queue.
                awaitSnapshot(until);
                Map<String, ApprovalPrompt> snapshot = current;
                if (snapshot != null && !ApprovalReceiver.WAKE.equals(action) && request != null && enabled()) {
                    ApprovalPrompt prompt = snapshot.get(request);
                    if (prompt == null || prompt.remainingMillis() == 0) return;
                    String reply = ApprovalPrompt.decision(snapshot, request, action);
                    if (reply != null) {
                        rearm = request;
                        if (deliver(ipc, request, action, reply, until)) rearm = null;
                    }
                }
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            } catch (RuntimeException unavailable) {
                // A missing response is ambiguous. Never retry the decision.
            } finally {
                refresh(rearm);
                pending.finish();
            }
        });
    }

    private void refresh(String rearm) {
        try {
            if (manager == null) return;
            if (!initialized) {
                // Manager owns only approval notifications. Drop remnants of a killed process.
                manager.cancelAll();
                initialized = true;
            }
            Map<String, ApprovalPrompt> snapshot;
            boolean pairing;
            synchronized (this) {
                snapshot = current;
                pairing = pairingPending;
            }
            if (snapshot == null || !enabled()) {
                snapshot = Collections.emptyMap();
                pairing = false;
            }
            if (pairingShown && !pairing) {
                manager.cancel(PAIRING_ID);
                pairingShown = false;
            }
            for (String key : new java.util.ArrayList<>(shown.keySet())) {
                if (!snapshot.containsKey(key)) manager.cancel(shown.remove(key));
            }
            if (snapshot.isEmpty() && (!pairing || pairingShown)) return;
            String mode = context.getSharedPreferences("prism_ui_prefs", Context.MODE_PRIVATE)
                    .getString("lang_mode", "system");
            boolean zh = "zh".equals("system".equals(mode) ? Locale.getDefault().getLanguage() : mode);
            manager.createNotificationChannel(new NotificationChannel(CHANNEL,
                    zh ? "访问审批" : "Access requests", NotificationManager.IMPORTANCE_HIGH));
            if (pairing && !pairingShown) {
                // Navigation only. Review the current digest in Manager even if
                // the pending request changed after this alert appeared.
                manager.notify(PAIRING_ID, privateCard(zh, review())
                        .setContentTitle(zh ? "新配对申请" : "Pairing request")
                        .setContentText(zh ? "打开棱镜管理，核对电脑上的申请摘要" : "Open Manager to compare the request digest")
                        .build());
                pairingShown = true;
            }
            for (ApprovalPrompt prompt : snapshot.values()) {
                Integer id = shown.get(prompt.request);
                if (id != null && !prompt.request.equals(rearm)) continue;
                long remaining = prompt.remainingMillis();
                if (remaining == 0) continue;
                // Keep the notification ID and its original expiry, but replace
                // the spent PendingIntents if this exact request is still live.
                if (id == null) {
                    do { id = random.nextInt(); } while (id == PAIRING_ID || shown.containsValue(id));
                }
                manager.notify(id, build(prompt, zh, id, remaining));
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

    private PendingIntent review() {
        Intent open = new Intent(context, MainActivity.class).setAction("android.intent.action.MAIN")
                .putExtra("io.local.phonebridge.REVIEW", true);
        return PendingIntent.getActivity(context, 0, open, PendingIntent.FLAG_IMMUTABLE);
    }

    private Notification.Builder privateCard(boolean zh, PendingIntent review) {
        // Android chooses the detailed card or the redacted lock-screen
        // variant according to the owner's settings. The latter only opens
        // Manager and has no approval PendingIntent or request metadata.
        Notification redacted = new Notification.Builder(context, CHANNEL)
                .setSmallIcon(ICON)
                .setContentTitle(zh ? "有待确认的访问请求" : "Access request")
                .setContentText(zh ? "解锁后查看并处理" : "Unlock to review")
                .setContentIntent(review)
                .setAllowSystemGeneratedContextualActions(false)
                .build();
        return new Notification.Builder(context, CHANNEL)
                .setSmallIcon(ICON)
                .setContentIntent(review)
                .setOnlyAlertOnce(true)
                .setAllowSystemGeneratedContextualActions(false)
                .setVisibility(Notification.VISIBILITY_PRIVATE)
                .setPublicVersion(redacted);
    }

    private Notification build(ApprovalPrompt prompt, boolean zh, int id, long remaining) {
        PendingIntent review = review();
        Notification.Builder notification = privateCard(zh, review)
                .setContentTitle(prompt.title(zh))
                .setContentText(prompt.name + " · " + prompt.source(zh) + " · " + prompt.pin.substring(0, 12));
        if (prompt.appRequest()) {
            String text = prompt.appSummary(zh);
            notification.setContentText(text).setStyle(new Notification.BigTextStyle().bigText(
                    text + "\nMCP · " + prompt.pin.substring(0, 12)));
        }
        if (prompt.kind == ApprovalPrompt.Kind.ASSISTING) {
            // Opening or dismissing the card never restores remote access.
            return notification.setOngoing(true)
                    .setContentText(prompt.handbackHint(zh))
                    .addAction(action(zh ? "查看" : "Review", review))
                    .addAction(action(zh ? "交还副屏" : "Hand back", button(prompt, ApprovalReceiver.HAND_BACK, id)))
                    .build();
        }
        notification.setTimeoutAfter(remaining)
                .addAction(action(zh ? "拒绝" : "Deny", button(prompt, ApprovalReceiver.DENY, id)));
        if (prompt.kind == ApprovalPrompt.Kind.HELP) {
            if (prompt.viewerCheck != null) {
                notification.setContentText((zh ? "核对电脑上的 " : "Match desktop ") + prompt.viewerCheck + " · " + prompt.name);
                return notification
                        .addAction(action(zh ? "私密接手" : "Private", button(prompt, ApprovalReceiver.TAKE, id)))
                        .addAction(action(zh ? "接手并保持投屏" : "Keep casting", button(prompt, ApprovalReceiver.WATCH, id)))
                        .build();
            }
            return notification.addAction(action(zh ? "查看" : "Review", review))
                    .addAction(action(zh ? "接手" : "Take over", button(prompt, ApprovalReceiver.TAKE, id))).build();
        }
        if (prompt.kind != ApprovalPrompt.Kind.SESSION) {
            notification.addAction(action(zh ? "查看" : "Review", review));
        } else if (prompt.chooseDuration) {
            // Some SystemUI builds collapse the shade after every action. Open
            // exactly this card in one step. Navigation never grants access.
            Intent picker = new Intent(context, MainActivity.class).setAction("android.intent.action.MAIN")
                    .putExtra("io.local.phonebridge.REVIEW", true)
                    .putExtra("io.local.phonebridge.DURATION_REQUEST", prompt.request);
            PendingIntent choose = PendingIntent.getActivity(context, id, picker,
                    PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_CANCEL_CURRENT);
            String label = prompt.appRequest() ? (zh ? "调整" : "Review") : (zh ? "选时长" : "Duration");
            notification.addAction(action(label, choose));
        }
        String allow = prompt.allowAction();
        if (allow != null) {
            String label = prompt.kind == ApprovalPrompt.Kind.SESSION
                    ? (zh ? "允许 10 分钟" : "Allow 10 min")
                    : (zh ? "允许一次" : "Allow once");
            notification.addAction(action(label, button(prompt, allow, id)));
        }
        return notification.build();
    }
}
