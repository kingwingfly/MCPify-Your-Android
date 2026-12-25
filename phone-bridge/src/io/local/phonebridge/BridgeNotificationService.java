package io.local.phonebridge;

import android.app.Notification;
import android.app.Person;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.os.Bundle;
import android.os.Parcelable;
import android.service.notification.NotificationListenerService;
import android.service.notification.StatusBarNotification;
import android.util.Log;

import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * Route A NotificationListenerService:
 * - Drops HardDenyList packages & VISIBILITY_SECRET in-process BEFORE parsing/serialization.
 * - Extracts Notification.MessagingStyle (EXTRA_MESSAGES, Person, conversationTitle, isGroupConversation)
 *   plus standard title/text/bigText fallbacks.
 * - Executes cancelNotification(key) when phone-mcpd returns action == "capture_and_dismiss".
 */
public final class BridgeNotificationService extends NotificationListenerService {
    private static final String TAG = "LocalBridgeNotif";

    private static volatile BridgeNotificationService sInstance;
    private static volatile boolean sConnected = false;

    private final ExecutorService mWorker = Executors.newSingleThreadExecutor();
    private final ConcurrentHashMap<String, String> mAppLabelCache = new ConcurrentHashMap<String, String>();

    public static boolean isConnected() {
        return sConnected && sInstance != null;
    }

    public static void triggerSyncActive() {
        final BridgeNotificationService inst = sInstance;
        if (inst != null && sConnected) {
            inst.mWorker.execute(new Runnable() {
                @Override
                public void run() {
                    inst.syncActiveInternal();
                }
            });
        }
    }

    @Override
    public void onCreate() {
        super.onCreate();
        sInstance = this;
        BridgeIpcServer ipc = BridgeApp.ensureIpc(this);
        ipc.setDecisionHandler(new BridgeIpcServer.DecisionHandler() {
            @Override
            public void onNotifDecision(String key, String action) {
                if ("capture_and_dismiss".equals(action) && key != null) {
                    safeCancel(key);
                }
            }
        });
    }

    @Override
    public void onDestroy() {
        sConnected = false;
        if (sInstance == this) {
            sInstance = null;
        }
        mWorker.shutdown();
        super.onDestroy();
    }

    @Override
    public void onListenerConnected() {
        sConnected = true;
        Log.i(TAG, "NotificationListener connected");
        triggerSyncActive();
    }

    @Override
    public void onListenerDisconnected() {
        sConnected = false;
        Log.i(TAG, "NotificationListener disconnected");
    }

    @Override
    public void onNotificationPosted(final StatusBarNotification sbn) {
        if (sbn == null) return;
        final String pkg = sbn.getPackageName();
        // Layer 1 in-process drop BEFORE any extra extraction or IPC
        if (HardDenyList.isBlocked(pkg)) {
            return;
        }
        final Notification n = sbn.getNotification();
        if (n == null) return;
        if (n.visibility == Notification.VISIBILITY_SECRET) {
            return;
        }
        if (sbn.isOngoing()
                || (n.flags & Notification.FLAG_ONGOING_EVENT) != 0
                || (n.flags & Notification.FLAG_GROUP_SUMMARY) != 0) {
            return;
        }

        final Map<String, Object> payload = extractPayload(sbn, pkg, n);
        if (payload == null) return;

        mWorker.execute(new Runnable() {
            @Override
            public void run() {
                forwardNotification(payload);
            }
        });
    }

    private void syncActiveInternal() {
        try {
            StatusBarNotification[] active = getActiveNotifications();
            if (active == null) return;
            for (int i = 0; i < active.length; i++) {
                StatusBarNotification sbn = active[i];
                if (sbn == null) continue;
                String pkg = sbn.getPackageName();
                if (HardDenyList.isBlocked(pkg)) continue;
                Notification n = sbn.getNotification();
                if (n == null || n.visibility == Notification.VISIBILITY_SECRET) continue;
                if (sbn.isOngoing()
                        || (n.flags & Notification.FLAG_ONGOING_EVENT) != 0
                        || (n.flags & Notification.FLAG_GROUP_SUMMARY) != 0) {
                    continue;
                }
                Map<String, Object> payload = extractPayload(sbn, pkg, n);
                if (payload != null) {
                    forwardNotification(payload);
                }
            }
        } catch (Throwable t) {
            Log.w(TAG, "syncActiveNotifications error: " + t.getMessage());
        }
    }

    private void forwardNotification(Map<String, Object> payload) {
        BridgeIpcServer ipc = BridgeApp.ensureIpc(this);
        if (!ipc.isConnected()) return;
        payload.put("req_id", ipc.nextReqId("n"));
        Map<String, Object> resp = ipc.sendNotifPosted(payload, 3000L);
        if (resp != null && "notif_decision".equals(MiniJson.getString(resp, "type"))) {
            String action = MiniJson.getString(resp, "action");
            String key = MiniJson.getString(resp, "key");
            if (key == null) key = MiniJson.getString(payload, "key");
            if ("capture_and_dismiss".equals(action) && key != null) {
                safeCancel(key);
            }
        }
    }

    private void safeCancel(String key) {
        try {
            cancelNotification(key);
            Log.i(TAG, "Silently dismissed notification key=" + key);
        } catch (Throwable t) {
            Log.w(TAG, "cancelNotification failed: " + t.getMessage());
        }
    }

    private Map<String, Object> extractPayload(StatusBarNotification sbn, String pkg, Notification n) {
        Bundle extras = n.extras;
        String key = sbn.getKey();
        long postTime = sbn.getPostTime();

        String title = "";
        String text = "";
        String sender = "";
        String convTitle = "";
        boolean isGroup = false;
        List<Map<String, Object>> subMsgs = new ArrayList<Map<String, Object>>();

        if (extras != null) {
            title = cs(extras.getCharSequence("android.title"));
            String bigText = cs(extras.getCharSequence("android.bigText"));
            String plainText = cs(extras.getCharSequence("android.text"));
            text = !bigText.isEmpty() ? bigText : plainText;
            convTitle = cs(extras.getCharSequence("android.conversationTitle"));
            isGroup = extras.getBoolean("android.isGroupConversation", false);

            // Extract Notification.MessagingStyle messages array
            Parcelable[] rawMsgs = extras.getParcelableArray("android.messages");
            if (rawMsgs != null && rawMsgs.length > 0) {
                for (int i = 0; i < rawMsgs.length; i++) {
                    if (!(rawMsgs[i] instanceof Bundle)) continue;
                    Bundle mb = (Bundle) rawMsgs[i];
                    String mText = cs(mb.getCharSequence("text"));
                    long mTime = mb.getLong("time", postTime);
                    String mSender = "";
                    try {
                        Parcelable pObj = mb.getParcelable("sender_person");
                        if (pObj instanceof Person) {
                            mSender = cs(((Person) pObj).getName());
                        }
                    } catch (Throwable ignored) {}
                    if (mSender.isEmpty()) {
                        mSender = cs(mb.getCharSequence("sender"));
                    }
                    if (!mText.isEmpty() || !mSender.isEmpty()) {
                        Map<String, Object> sm = new LinkedHashMap<String, Object>();
                        sm.put("sender", mSender.isEmpty() ? null : mSender);
                        sm.put("text", mText);
                        sm.put("timestamp_ms", Long.valueOf(mTime));
                        subMsgs.add(sm);
                    }
                }
                if (!subMsgs.isEmpty()) {
                    Map<String, Object> last = subMsgs.get(subMsgs.size() - 1);
                    String lastSender = MiniJson.getString(last, "sender");
                    String lastText = MiniJson.getString(last, "text");
                    if (lastSender != null && !lastSender.isEmpty()) sender = lastSender;
                    if (text.isEmpty() && lastText != null) text = lastText;
                }
            }
        }

        if (title.isEmpty() && !convTitle.isEmpty()) {
            title = convTitle;
        }
        if (sender.isEmpty()) {
            sender = title;
        }
        if (title.isEmpty() && text.isEmpty() && subMsgs.isEmpty()) {
            return null;
        }

        String shortcutId = null;
        try { shortcutId = n.getShortcutId(); } catch (Throwable ignored) {}
        String convBasis = (shortcutId != null && !shortcutId.isEmpty()) ? shortcutId
                : (!convTitle.isEmpty() ? convTitle
                : (!title.isEmpty() ? title
                : (sbn.getGroupKey() != null ? sbn.getGroupKey() : key)));
        String convKey = pkg + ":" + convBasis;

        Map<String, Object> msg = new LinkedHashMap<String, Object>();
        msg.put("type", "notif_posted");
        msg.put("req_id", "");
        msg.put("key", key);
        msg.put("package", pkg);
        msg.put("app_label", resolveAppLabel(pkg));
        msg.put("conv_key", convKey);
        msg.put("title", title);
        msg.put("sender", sender);
        msg.put("text", text);
        msg.put("category", (n.category != null && !n.category.isEmpty()) ? n.category : null);
        msg.put("is_group", Boolean.valueOf(isGroup));
        msg.put("posted_at_ms", Long.valueOf(postTime));
        msg.put("messages", subMsgs);
        return msg;
    }

    private String resolveAppLabel(String pkg) {
        String cached = mAppLabelCache.get(pkg);
        if (cached != null) return cached;
        String label = pkg;
        try {
            PackageManager pm = getPackageManager();
            if (pm != null) {
                ApplicationInfo ai = pm.getApplicationInfo(pkg, 0);
                CharSequence csLabel = pm.getApplicationLabel(ai);
                if (csLabel != null && csLabel.length() > 0) {
                    label = csLabel.toString();
                }
            }
        } catch (Throwable ignored) {}
        mAppLabelCache.put(pkg, label);
        return label;
    }

    private static String cs(CharSequence c) {
        return c == null ? "" : c.toString();
    }
}
