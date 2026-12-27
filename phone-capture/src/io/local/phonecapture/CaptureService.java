package io.local.phonecapture;

import io.local.phonebridge.MiniJson;
import io.local.phonebridge.HardDenyList;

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
import java.util.regex.Pattern;

/**
 * Route A NotificationListenerService:
 * - Drops HardDenyList packages & VISIBILITY_SECRET in-process BEFORE parsing/serialization.
 * - Normalizes QQ/WeChat unread-count title suffixes and leading [N条] prefixes before conv_key.
 * - Extracts Notification.MessagingStyle (EXTRA_MESSAGES), InboxStyle (android.textLines burst net),
 *   and single-line "<speaker>: <body>" group messages cleanly.
 * - Executes cancelNotification(key) when phone-mcpd returns action == "capture_and_dismiss".
 */
public final class CaptureService extends NotificationListenerService {
    private static final String TAG = "PhoneCapture";
    private static final Pattern UNREAD_TITLE_SUFFIX = Pattern.compile(
            "(?:\\s*[(\\[（【]\\s*\\d+\\s*(?:条(?:新?消息)?|个?未读|(?:new\\s+)?messages?|unread)\\s*[)\\]）】])+$",
            Pattern.CASE_INSENSITIVE);
    private static final Pattern LEADING_COUNT_PREFIX = Pattern.compile(
            "^\\s*[\\[【]\\s*\\d+\\s*条\\s*[\\]】]\\s*");

    private static volatile CaptureService sInstance;
    private static volatile boolean sConnected = false;

    private final ExecutorService mWorker = Executors.newSingleThreadExecutor();
    private final ConcurrentHashMap<String, String> mAppLabelCache = new ConcurrentHashMap<String, String>();

    public static boolean isConnected() {
        return sConnected && sInstance != null;
    }

    public static void triggerSyncActive() {
        final CaptureService inst = sInstance;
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
        CaptureApp.ensureIpc(this);
    }

    @Override
    public void onDestroy() {
        sConnected = false;
        if (sInstance == this) {
            sInstance = null;
        }
        CaptureApp.ensureIpc(this).statusChanged();
        mWorker.shutdown();
        super.onDestroy();
    }

    @Override
    public void onListenerConnected() {
        sConnected = true;
        CaptureApp.ensureIpc(this).statusChanged();
        Log.i(TAG, "NotificationListener connected");
        triggerSyncActive();
    }

    @Override
    public void onListenerDisconnected() {
        sConnected = false;
        CaptureApp.ensureIpc(this).statusChanged();
        Log.i(TAG, "NotificationListener disconnected");
    }

    @Override
    public void onNotificationPosted(final StatusBarNotification sbn) {
        if (sbn == null || !isConnected() || !CaptureApp.ensureIpc(this).isConnected()) return;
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
            if (!isConnected() || !CaptureApp.ensureIpc(this).isConnected()) return;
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
            Log.w(TAG, "syncActiveNotifications error: " + t.getClass().getSimpleName());
        }
    }

    private void forwardNotification(Map<String, Object> payload) {
        CaptureIpc ipc = CaptureApp.ensureIpc(this);
        if (!isConnected() || !ipc.isConnected()) return;
        payload.put("req_id", ipc.nextReqId("n"));
        Map<String, Object> resp = ipc.sendNotifPosted(payload, 3000L);
        if (resp != null && "notif_decision".equals(MiniJson.getString(resp, "type"))) {
            String action = MiniJson.getString(resp, "action");
            String key = MiniJson.getString(resp, "key");
            if ("capture_and_dismiss".equals(action) && key != null
                    && key.equals(MiniJson.getString(payload, "key"))) {
                // A replacement post can reuse the same key while the daemon is saving.
                Long when = (Long)payload.get("posted_at_ms");
                if (when != null) safeCancel(key, when.longValue());
            }
        }
    }

    private void safeCancel(String key, long postedAt) {
        try {
            if (!isConnected()) return;
            StatusBarNotification[] current = getActiveNotifications(new String[]{key});
            if (current != null && current.length == 1 && current[0] != null
                    && key.equals(current[0].getKey()) && current[0].getPostTime() == postedAt) {
                cancelNotification(key);
            }
        } catch (Throwable t) {
            Log.w(TAG, "Unable to dismiss the original notification");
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
            title = normalizeTitle(cs(extras.getCharSequence("android.title")));
            String bigText = stripLeadingCount(cs(extras.getCharSequence("android.bigText")));
            String plainText = stripLeadingCount(cs(extras.getCharSequence("android.text")));
            text = !bigText.isEmpty() ? bigText : plainText;
            convTitle = normalizeTitle(cs(extras.getCharSequence("android.conversationTitle")));
            isGroup = extras.getBoolean("android.isGroupConversation", false);

            // 1. Extract Notification.MessagingStyle messages array
            Parcelable[] rawMsgs = extras.getParcelableArray("android.messages");
            if (rawMsgs != null && rawMsgs.length > 0) {
                for (int i = 0; i < rawMsgs.length; i++) {
                    if (!(rawMsgs[i] instanceof Bundle)) continue;
                    Bundle mb = (Bundle) rawMsgs[i];
                    String mText = stripLeadingCount(cs(mb.getCharSequence("text")));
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
                    if (mSender.isEmpty() && !mText.isEmpty()) {
                        String[] pair = extractSpeakerAndBody(mText, !convTitle.isEmpty() ? convTitle : title);
                        if (pair != null) {
                            mSender = pair[0];
                            mText = pair[1];
                            isGroup = true;
                        }
                    }
                    if (!mText.isEmpty() || !mSender.isEmpty()) {
                        Map<String, Object> sm = new LinkedHashMap<String, Object>();
                        sm.put("sender", mSender.isEmpty() ? null : mSender);
                        sm.put("text", mText);
                        sm.put("timestamp_ms", Long.valueOf(mTime));
                        subMsgs.add(sm);
                    }
                }
            }

            // 2. Burst-safety net: InboxStyle android.textLines when MessagingStyle is absent
            if (subMsgs.isEmpty()) {
                CharSequence[] textLines = extras.getCharSequenceArray("android.textLines");
                if (textLines != null && textLines.length > 0) {
                    String cleanGroup = !convTitle.isEmpty() ? convTitle : title;
                    for (int i = 0; i < textLines.length; i++) {
                        String line = stripLeadingCount(cs(textLines[i])).trim();
                        if (line.isEmpty()) continue;
                        String mSender = "";
                        String mText = line;
                        String[] pair = extractSpeakerAndBody(line, cleanGroup);
                        if (pair != null) {
                            mSender = pair[0];
                            mText = pair[1];
                            isGroup = true;
                        }
                        Map<String, Object> sm = new LinkedHashMap<String, Object>();
                        sm.put("sender", mSender.isEmpty() ? null : mSender);
                        sm.put("text", mText);
                        sm.put("timestamp_ms", Long.valueOf(postTime));
                        subMsgs.add(sm);
                    }
                }
            }

            if (!subMsgs.isEmpty()) {
                Map<String, Object> last = subMsgs.get(subMsgs.size() - 1);
                String lastSender = MiniJson.getString(last, "sender");
                String lastText = MiniJson.getString(last, "text");
                if (lastSender != null && !lastSender.isEmpty()) sender = lastSender;
                if (lastText != null && !lastText.isEmpty()) text = lastText;
            }
        }

        if (title.isEmpty() && !convTitle.isEmpty()) {
            title = convTitle;
        }
        // 3. Single-message group speaker extraction ("<speaker>: <body>" or "<speaker>：<body>")
        if (subMsgs.isEmpty() && !text.isEmpty()) {
            String[] pair = extractSpeakerAndBody(text, !convTitle.isEmpty() ? convTitle : title);
            if (pair != null) {
                sender = pair[0];
                text = pair[1];
                isGroup = true;
            }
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

    private static String normalizeTitle(String raw) {
        if (raw == null) return "";
        String trimmed = raw.trim();
        if (trimmed.isEmpty()) return "";
        String cleaned = UNREAD_TITLE_SUFFIX.matcher(trimmed).replaceAll("").trim();
        return cleaned.isEmpty() ? trimmed : cleaned;
    }

    private static String stripLeadingCount(String raw) {
        if (raw == null) return "";
        String trimmed = raw.trim();
        if (trimmed.isEmpty()) return "";
        return LEADING_COUNT_PREFIX.matcher(trimmed).replaceFirst("").trim();
    }

    private static String[] extractSpeakerAndBody(String rawText, String cleanTitle) {
        if (rawText == null) return null;
        String t = rawText.trim();
        if (t.length() < 3) return null;
        int colonIdx = -1;
        int maxSearch = Math.min(t.length(), 52);
        for (int i = 1; i < maxSearch; i++) {
            char ch = t.charAt(i);
            if (ch == '\n' || ch == '\r') return null;
            if (ch == ':' || ch == '\uFF1A') {
                colonIdx = i;
                break;
            }
        }
        if (colonIdx <= 0) return null;
        String cand = t.substring(0, colonIdx).trim();
        if (cand.isEmpty() || cand.length() > 48) return null;
        if (cand.equalsIgnoreCase("http") || cand.equalsIgnoreCase("https")
                || cand.equalsIgnoreCase("ftp") || cand.equalsIgnoreCase("mailto")) {
            return null;
        }
        if (cleanTitle != null && !cleanTitle.isEmpty() && cand.equals(cleanTitle)) {
            return null;
        }
        boolean allDigits = true;
        for (int i = 0; i < cand.length(); i++) {
            char c = cand.charAt(i);
            if (c < '0' || c > '9') {
                allDigits = false;
                break;
            }
        }
        if (allDigits) return null;
        String body = t.substring(colonIdx + 1).trim();
        if (body.isEmpty()) return null;
        return new String[] { cand, body };
    }

    private static String cs(CharSequence c) {
        return c == null ? "" : c.toString();
    }
}
