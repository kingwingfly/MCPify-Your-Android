package io.local.vdhost;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Person;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ShortcutInfo;
import android.content.pm.ShortcutManager;
import android.graphics.Bitmap;
import android.graphics.drawable.Icon;
import android.net.Uri;
import android.util.Log;

import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;

/**
 * Manages 1-App = 1-Bubble native Android 17 Bubbles with real target-app adaptive icons.
 *
 * Verified Android 17 (SDK 37) invariants (#140):
 * 1. Zero-Launcher-Icon: DummyMainActivity declares ACTION_MAIN only (no CATEGORY_LAUNCHER),
 *    passed explicitly to ShortcutInfo.Builder.setActivity(...) -> 100% invisible in Launcher3.
 * 2. Real Target-App Icons (zero W/Notification warnings): served via non-exported IconProvider
 *    with Icon.createWithAdaptiveBitmapContentUri(uri) + FLAG_GRANT_READ_URI_PERMISSION to
 *    "com.android.systemui" and "android".
 * 3. Simultaneous Multi-Bubble: per-VD shortcutId="vd_<id>", notifId=3000+<id>,
 *    Intent.setData("vd://<id>"), PendingIntent(requestCode=id, FLAG_MUTABLE | FLAG_UPDATE_CURRENT).
 */
public final class VdBubbleManager {
    private static final String TAG = "VdHostBubbleMgr";
    public static final String CHANNEL_ID = "vdhost_app_bubbles";
    public static final int NOTIF_ID_BASE = 3000;
    public static final int RES_MIPMAP_IC_LAUNCHER = 0x7F010000;

    public static final class VdSummary {
        public final int displayId;
        public final String name;
        public final String foregroundPkg;
        public final String appLabel;
        public final String iconSha256;
        public final int width;
        public final int height;
        public final boolean humanLocked;
        public final long humanYieldRemainingMs;

        public VdSummary(int displayId, String name, String foregroundPkg, String appLabel,
                         String iconSha256, int width, int height, boolean humanLocked,
                         long humanYieldRemainingMs) {
            this.displayId = displayId;
            this.name = (name != null && !name.isEmpty()) ? name : "default";
            this.foregroundPkg = foregroundPkg != null ? foregroundPkg : "";
            this.appLabel = appLabel != null ? appLabel : "";
            this.iconSha256 = iconSha256 != null ? iconSha256 : "";
            this.width = width > 0 ? width : 720;
            this.height = height > 0 ? height : 1560;
            this.humanLocked = humanLocked;
            this.humanYieldRemainingMs = Math.max(0L, humanYieldRemainingMs);
        }

        public String displayLabel() {
            if (!appLabel.isEmpty()) return appLabel;
            if (!foregroundPkg.isEmpty()) {
                int dot = foregroundPkg.lastIndexOf('.');
                return (dot >= 0 && dot + 1 < foregroundPkg.length())
                        ? foregroundPkg.substring(dot + 1)
                        : foregroundPkg;
            }
            return "副屏 #" + displayId;
        }
    }

    private static volatile VdBubbleManager sInstance;

    private final Context mContext;
    private final Object mLock = new Object();
    private final LinkedHashMap<Integer, VdSummary> mActiveDisplays = new LinkedHashMap<Integer, VdSummary>();
    private final HashMap<Integer, String> mPostedSignature = new HashMap<Integer, String>();
    private boolean mVdBubbleEnabled = true;
    private boolean mActPaused = false;

    private VdBubbleManager(Context appContext) {
        mContext = appContext;
    }

    public static VdBubbleManager get(Context ctx) {
        VdBubbleManager cur = sInstance;
        if (cur != null) return cur;
        synchronized (VdBubbleManager.class) {
            if (sInstance == null) {
                Context app = ctx.getApplicationContext();
                sInstance = new VdBubbleManager(app != null ? app : ctx);
            }
            return sInstance;
        }
    }

    public List<VdSummary> getActiveDisplays() {
        synchronized (mLock) {
            return new ArrayList<VdSummary>(mActiveDisplays.values());
        }
    }

    public VdSummary getDisplay(int displayId) {
        synchronized (mLock) {
            return mActiveDisplays.get(Integer.valueOf(displayId));
        }
    }

    public boolean areBubblesAllowed() {
        try {
            NotificationManager nm = (NotificationManager) mContext.getSystemService(Context.NOTIFICATION_SERVICE);
            return nm != null && nm.areBubblesAllowed();
        } catch (Throwable t) {
            return false;
        }
    }

    public void onVdStateEvent(Map<String, Object> msg) {
        // 1. Cache any newly delivered PNG icons before updating bubbles
        Map<String, Object> iconsMap = MiniJson.getMap(msg, "icons");
        if (iconsMap != null) {
            for (Map.Entry<String, Object> e : iconsMap.entrySet()) {
                if (e.getValue() instanceof String) {
                    IconProvider.storeIconFromBase64(mContext, e.getKey(), (String) e.getValue());
                }
            }
        }

        List<VdSummary> parsed = parseDisplayList(MiniJson.getList(msg, "active_displays"));
        boolean bubbleEnabled = MiniJson.getBool(msg, "vd_bubble_enabled", true);
        boolean actPaused = MiniJson.getBool(msg, "act_paused", false);

        List<Integer> toCancel = new ArrayList<Integer>();
        List<VdSummary> toPost = new ArrayList<VdSummary>();
        boolean closeAllConsoles = false;

        synchronized (mLock) {
            mVdBubbleEnabled = bubbleEnabled;
            mActPaused = actPaused;

            Set<Integer> nextIds = new HashSet<Integer>();
            mActiveDisplays.clear();
            for (int i = 0; i < parsed.size(); i++) {
                VdSummary d = parsed.get(i);
                Integer key = Integer.valueOf(d.displayId);
                mActiveDisplays.put(key, d);
                nextIds.add(key);
            }

            if (parsed.isEmpty() || actPaused || !bubbleEnabled) {
                toCancel.addAll(mPostedSignature.keySet());
                mPostedSignature.clear();
                closeAllConsoles = true;
            } else {
                for (Integer oldId : new ArrayList<Integer>(mPostedSignature.keySet())) {
                    if (!nextIds.contains(oldId)) {
                        toCancel.add(oldId);
                        mPostedSignature.remove(oldId);
                    }
                }
                for (int i = 0; i < parsed.size(); i++) {
                    VdSummary d = parsed.get(i);
                    String sig = d.displayLabel() + "|" + d.iconSha256 + "|" + d.foregroundPkg;
                    String prev = mPostedSignature.get(Integer.valueOf(d.displayId));
                    if (!sig.equals(prev)) {
                        mPostedSignature.put(Integer.valueOf(d.displayId), sig);
                        toPost.add(d);
                    }
                }
            }
        }

        for (int i = 0; i < toCancel.size(); i++) {
            int oldId = toCancel.get(i).intValue();
            cancelBubbleForDisplay(oldId);
            VdBubbleActivity.finishForDisplay(oldId);
        }

        if (closeAllConsoles) {
            VdBubbleActivity.finishAll();
            VdPipActivity.finishQuietly();
            return;
        }

        for (int i = 0; i < toPost.size(); i++) {
            postBubbleForDisplay(toPost.get(i), false);
        }

        VdBubbleActivity.notifyDisplaysUpdated(parsed);
        VdPipActivity.notifyDisplaysUpdated(parsed);
    }

    public void onDaemonDisconnected() {
        List<Integer> ids;
        synchronized (mLock) {
            ids = new ArrayList<Integer>(mPostedSignature.keySet());
            mPostedSignature.clear();
            mActiveDisplays.clear();
        }
        for (int i = 0; i < ids.size(); i++) {
            cancelBubbleForDisplay(ids.get(i).intValue());
        }
        VdBubbleActivity.finishAll();
        VdPipActivity.finishQuietly();
    }

    /** Expands the exact per-VD Bubble (used by PiP RemoteAction "返回控制"). */
    public void expandBubble(int displayId) {
        VdSummary summary = getDisplay(displayId);
        if (summary == null) {
            List<VdSummary> all = getActiveDisplays();
            if (all.isEmpty()) return;
            summary = all.get(0);
        }
        if (areBubblesAllowed()) {
            postBubbleForDisplay(summary, true);
        } else {
            try {
                Intent i = buildBubbleIntent(summary.displayId, summary.displayLabel());
                i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                mContext.startActivity(i);
            } catch (Throwable t) {
                Log.w(TAG, "Direct fallback VdBubbleActivity launch failed: " + t.getMessage());
            }
        }
    }

    private Intent buildBubbleIntent(int displayId, String label) {
        Intent i = new Intent(mContext, VdBubbleActivity.class);
        i.setAction(Intent.ACTION_VIEW);
        i.setData(Uri.parse("vd://" + displayId));
        i.putExtra("display_id", displayId);
        i.putExtra("label", label);
        return i;
    }

    private void postBubbleForDisplay(VdSummary d, boolean autoExpand) {
        try {
            NotificationManager nm = (NotificationManager) mContext.getSystemService(Context.NOTIFICATION_SERVICE);
            ShortcutManager sm = (ShortcutManager) mContext.getSystemService(Context.SHORTCUT_SERVICE);
            if (nm == null || sm == null) return;

            NotificationChannel ch = new NotificationChannel(CHANNEL_ID, "后台副屏应用气泡", NotificationManager.IMPORTANCE_HIGH);
            ch.setAllowBubbles(true);
            ch.setDescription("独立虚拟副屏实时共操与画中画气泡");
            nm.createNotificationChannel(ch);

            String shortcutId = "vd_" + d.displayId;
            int notifId = NOTIF_ID_BASE + d.displayId;
            String label = d.displayLabel();

            Uri iconUri = IconProvider.ensureIconUri(mContext, d.iconSha256);
            Icon bubbleIcon = Icon.createWithAdaptiveBitmapContentUri(iconUri);

            Intent bubbleIntent = buildBubbleIntent(d.displayId, label);
            PendingIntent bubblePi = PendingIntent.getActivity(
                    mContext,
                    d.displayId,
                    bubbleIntent,
                    PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_MUTABLE
            );

            Person mePerson = new Person.Builder()
                    .setName("我")
                    .build();
            Person peerPerson = new Person.Builder()
                    .setName(label)
                    .setIcon(bubbleIcon)
                    .setImportant(true)
                    .setBot(false)
                    .build();

            ComponentName mainAnchor = new ComponentName(
                    mContext.getPackageName(),
                    mContext.getPackageName() + ".DummyMainActivity"
            );
            ShortcutInfo shortcut = new ShortcutInfo.Builder(mContext, shortcutId)
                    .setActivity(mainAnchor)
                    .setShortLabel(label)
                    .setLongLived(true)
                    .setIcon(bubbleIcon)
                    .setPerson(peerPerson)
                    .setIntent(bubbleIntent)
                    .build();
            sm.pushDynamicShortcut(shortcut);

            Notification.BubbleMetadata meta = new Notification.BubbleMetadata.Builder(bubblePi, bubbleIcon)
                    .setDesiredHeight(640)
                    .setAutoExpandBubble(autoExpand)
                    .setSuppressNotification(false)
                    .build();

            String sub = d.foregroundPkg.isEmpty()
                    ? ("后台副屏 #" + d.displayId + " · " + d.name)
                    : ("后台副屏 #" + d.displayId + " · " + d.foregroundPkg);
            Notification.MessagingStyle style = new Notification.MessagingStyle(mePerson)
                    .setConversationTitle(label)
                    .addMessage(sub, System.currentTimeMillis(), peerPerson);

            Notification notif = new Notification.Builder(mContext, CHANNEL_ID)
                    .setSmallIcon(RES_MIPMAP_IC_LAUNCHER)
                    .setCategory(Notification.CATEGORY_MESSAGE)
                    .setShortcutId(shortcutId)
                    .addPerson(peerPerson)
                    .setStyle(style)
                    .setBubbleMetadata(meta)
                    .setContentIntent(bubblePi)
                    .setOnlyAlertOnce(!autoExpand)
                    .build();

            nm.notify(notifId, notif);
            Log.i(TAG, "Posted Bubble vd=#" + d.displayId + " label=" + label
                    + " sha=" + (d.iconSha256.length() > 8 ? d.iconSha256.substring(0, 8) : "default")
                    + " autoExpand=" + autoExpand);
        } catch (Throwable t) {
            Log.w(TAG, "postBubbleForDisplay(#" + d.displayId + ") failed: " + t.getClass().getSimpleName() + ": " + t.getMessage());
        }
    }

    private void cancelBubbleForDisplay(int displayId) {
        try {
            NotificationManager nm = (NotificationManager) mContext.getSystemService(Context.NOTIFICATION_SERVICE);
            if (nm != null) {
                nm.cancel(NOTIF_ID_BASE + displayId);
            }
        } catch (Throwable ignored) {}
        try {
            ShortcutManager sm = (ShortcutManager) mContext.getSystemService(Context.SHORTCUT_SERVICE);
            if (sm != null) {
                sm.removeDynamicShortcuts(Collections.singletonList("vd_" + displayId));
            }
        } catch (Throwable ignored) {}
    }

    public static Icon makeAccentActionIcon(int accentColor) {
        Bitmap bmp = Bitmap.createBitmap(72, 72, Bitmap.Config.ARGB_8888);
        bmp.eraseColor(0xFF090D16);
        for (int y = 16; y < 56; y++) {
            int half = (y - 16) / 2;
            for (int x = 36 - half; x <= 36 + half; x++) {
                if (x >= 0 && x < 72) {
                    bmp.setPixel(x, y, accentColor);
                }
            }
        }
        return Icon.createWithAdaptiveBitmap(bmp);
    }

    public static List<VdSummary> parseDisplayList(List<Object> rawList) {
        List<VdSummary> out = new ArrayList<VdSummary>();
        if (rawList == null) return out;
        for (int i = 0; i < rawList.size(); i++) {
            Object item = rawList.get(i);
            if (!(item instanceof Map)) continue;
            @SuppressWarnings("unchecked")
            Map<String, Object> m = (Map<String, Object>) item;
            int did = MiniJson.getInt(m, "display_id", -1);
            boolean active = MiniJson.getBool(m, "active", true);
            if (did > 0 && active) {
                out.add(new VdSummary(
                        did,
                        MiniJson.getString(m, "name"),
                        MiniJson.getString(m, "foreground_pkg"),
                        MiniJson.getString(m, "app_label"),
                        MiniJson.getString(m, "icon_sha256"),
                        MiniJson.getInt(m, "width", 720),
                        MiniJson.getInt(m, "height", 1560),
                        MiniJson.getBool(m, "human_locked", false),
                        MiniJson.getLong(m, "human_yield_remaining_ms", 0L)
                ));
            }
        }
        return out;
    }
}
