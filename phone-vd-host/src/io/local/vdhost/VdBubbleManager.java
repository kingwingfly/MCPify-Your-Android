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
import android.graphics.drawable.Icon;
import android.net.Uri;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.service.notification.StatusBarNotification;
import android.util.Log;

import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;

/**
 * Manages 1-App = 1-Bubble native Android 17 Bubbles with real target-app adaptive icons
 * and 100% Bubble dismiss / Disable_Bubble automatic cleanup (zero Prism dependency).
 *
 * Verified Android 17 (SDK 37) invariants:
 * 1. Zero-Launcher-Icon: DummyMainActivity declares ACTION_MAIN only (no CATEGORY_LAUNCHER),
 *    passed explicitly to ShortcutInfo.Builder.setActivity(...) -> 100% invisible in Launcher3.
 * 2. Real Target-App Icons (zero W/Notification warnings): served via non-exported IconProvider
 *    with Icon.createWithAdaptiveBitmapContentUri(uri) + FLAG_GRANT_READ_URI_PERMISSION to
 *    "com.android.systemui" and "android".
 * 3. Simultaneous Multi-Bubble: per-VD shortcutId="vd_<id>", notifId=3000+<id>,
 *    Intent.setData("vd://<id>"), PendingIntent(requestCode=id, FLAG_MUTABLE | FLAG_UPDATE_CURRENT).
 * 4. 4-Case Bubble Dismiss / Disable_Bubble Matrix (100% public SDK APIs, zero hidden APIs):
 *    - Swipe-to-X & Manage->Dismiss bubble: BubbleMetadata.deleteIntent -> cancels notif + destroys VD.
 *    - Manage->Don't bubble conversation: Notification.deleteIntent -> deletes orphaned child channel + destroys VD.
 *    - App-wide Disable_Bubble: active-VD-only 1.5s watchdog catches areBubblesAllowed() true->false
 *      or FLAG_BUBBLE (0x1000) stripped -> cleans up + destroys VD with remove_task=true.
 */
public final class VdBubbleManager {
    private static final String TAG = "VdHostBubbleMgr";
    public static final String CHANNEL_ID = "vdhost_app_bubbles";
    public static final int NOTIF_ID_BASE = 3000;
    public static final int RES_MIPMAP_IC_LAUNCHER = 0x7F010000;
    private static final int RES_MIPMAP_IC_NOTIFICATION = 0x7F010005;

    private static boolean isChinese() {
        return "zh".equals(Locale.getDefault().getLanguage());
    }

    static String displayName(int id) {
        String name = isChinese() ? "副屏" : "Display";
        return id > 0 ? name + " #" + id : name;
    }

    private static final int REQ_BUBBLE_DEL_BASE = 10000;
    private static final int REQ_NOTIF_DEL_BASE = 20000;
    private static final long WATCHDOG_INTERVAL_MS = 1500L;
    private static final long PROGRAMMATIC_CANCEL_GRACE_MS = 3000L;

    public static final class VdSummary {
        public final int displayId;
        public final String name;
        public final String foregroundPkg;
        public final String appLabel;
        public final String iconSha256;
        public final String layoutId;
        public final int width;
        public final int height;
        public final boolean humanLocked;
        public final long humanYieldRemainingMs;
        public final boolean appExited;

        public VdSummary(int displayId, String name, String foregroundPkg, String appLabel,
                         String iconSha256, String layoutId, int width, int height, boolean humanLocked,
                         long humanYieldRemainingMs, boolean appExited) {
            this.displayId = displayId;
            this.name = (name != null && !name.isEmpty()) ? name : "default";
            this.foregroundPkg = foregroundPkg != null ? foregroundPkg : "";
            this.appLabel = appLabel != null ? appLabel : "";
            this.iconSha256 = iconSha256 != null ? iconSha256 : "";
            this.layoutId = layoutId;
            this.width = width > 0 ? width : 720;
            this.height = height > 0 ? height : 1560;
            this.humanLocked = humanLocked;
            this.humanYieldRemainingMs = Math.max(0L, humanYieldRemainingMs);
            this.appExited = appExited;
        }

        public String displayLabel() {
            if (!appLabel.isEmpty()) return appLabel;
            if (!foregroundPkg.isEmpty()) {
                int dot = foregroundPkg.lastIndexOf('.');
                return (dot >= 0 && dot + 1 < foregroundPkg.length())
                        ? foregroundPkg.substring(dot + 1)
                        : foregroundPkg;
            }
            return displayName(displayId);
        }
    }

    private static volatile VdBubbleManager sInstance;

    private final Context mContext;
    private final Handler mMain = new Handler(Looper.getMainLooper());
    private final Object mLock = new Object();
    private final LinkedHashMap<Integer, VdSummary> mActiveDisplays = new LinkedHashMap<Integer, VdSummary>();
    private final HashMap<Integer, String> mPostedSignature = new HashMap<Integer, String>();
    private final HashSet<Integer> mSawBubbleFlag = new HashSet<Integer>();
    private final HashSet<Integer> mPostedWhileBubblesAllowed = new HashSet<Integer>();
    private final HashMap<Integer, Long> mProgrammaticCancelUntilMs = new HashMap<Integer, Long>();
    private boolean mVdBubbleEnabled = true;
    private boolean mActPaused = false;
    private boolean mWatchdogScheduled = false;

    private final Runnable mWatchdogTick = new Runnable() {
        @Override
        public void run() {
            synchronized (mLock) {
                mWatchdogScheduled = false;
            }
            runBubbleWatchdogTick();
        }
    };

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

    private void syncWatchdogLocked() {
        if (!mPostedWhileBubblesAllowed.isEmpty()) {
            if (!mWatchdogScheduled) {
                mWatchdogScheduled = true;
                mMain.postDelayed(mWatchdogTick, WATCHDOG_INTERVAL_MS);
            }
        } else {
            if (mWatchdogScheduled) {
                mWatchdogScheduled = false;
                mMain.removeCallbacks(mWatchdogTick);
            }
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
        long now = SystemClock.uptimeMillis();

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
                for (Integer oldId : mPostedSignature.keySet()) {
                    toCancel.add(oldId);
                    mProgrammaticCancelUntilMs.put(oldId, Long.valueOf(now + PROGRAMMATIC_CANCEL_GRACE_MS));
                }
                mPostedSignature.clear();
                mSawBubbleFlag.clear();
                mPostedWhileBubblesAllowed.clear();
                closeAllConsoles = true;
            } else {
                for (Integer oldId : new ArrayList<Integer>(mPostedSignature.keySet())) {
                    if (!nextIds.contains(oldId)) {
                        toCancel.add(oldId);
                        mPostedSignature.remove(oldId);
                        mSawBubbleFlag.remove(oldId);
                        mPostedWhileBubblesAllowed.remove(oldId);
                        mProgrammaticCancelUntilMs.put(oldId, Long.valueOf(now + PROGRAMMATIC_CANCEL_GRACE_MS));
                    }
                }
                for (int i = 0; i < parsed.size(); i++) {
                    VdSummary d = parsed.get(i);
                    Integer key = Integer.valueOf(d.displayId);
                    String sig = d.displayLabel() + "|" + d.iconSha256 + "|" + d.foregroundPkg;
                    String prev = mPostedSignature.get(key);
                    if (!sig.equals(prev)) {
                        mPostedSignature.put(key, sig);
                        mProgrammaticCancelUntilMs.remove(key);
                        toPost.add(d);
                    }
                }
            }
            syncWatchdogLocked();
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
        long now = SystemClock.uptimeMillis();
        synchronized (mLock) {
            ids = new ArrayList<Integer>(mPostedSignature.keySet());
            for (int i = 0; i < ids.size(); i++) {
                mProgrammaticCancelUntilMs.put(ids.get(i), Long.valueOf(now + PROGRAMMATIC_CANCEL_GRACE_MS));
            }
            mPostedSignature.clear();
            mSawBubbleFlag.clear();
            mPostedWhileBubblesAllowed.clear();
            mActiveDisplays.clear();
            syncWatchdogLocked();
        }
        for (int i = 0; i < ids.size(); i++) {
            cancelBubbleForDisplay(ids.get(i).intValue());
        }
        VdBubbleActivity.finishAll();
        VdPipActivity.finishQuietly();
    }

    /**
     * Handles all user-initiated Bubble dismiss & Disable_Bubble signals:
     * 1. Swipe Bubble to bottom X (BubbleMetadata.deleteIntent -> "bubble_deleted")
     * 2. Manage -> Dismiss bubble (BubbleMetadata.deleteIntent -> "bubble_deleted")
     * 3. Manage -> Don't bubble conversation (Notification.deleteIntent -> "notif_deleted" or watchdog)
     * 4. App-wide Disable_Bubble / FLAG_BUBBLE stripped (watchdog)
     *
     * Cancels overflow notification, removes dynamic shortcut, deletes any disabled conversation
     * child channel, closes Bubble & matching PiP UI, and destroys ONLY that VD with remove_task=true.
     */
    public void onUserBubbleDismissed(int displayId, String reason) {
        if (displayId <= 0) return;
        Integer key = Integer.valueOf(displayId);
        long now = SystemClock.uptimeMillis();
        boolean shouldDestroyDaemonVd = false;

        synchronized (mLock) {
            Long ignoreUntil = mProgrammaticCancelUntilMs.get(key);
            if (ignoreUntil != null && now < ignoreUntil.longValue()) {
                Log.i(TAG, "Ignoring dismiss for programmatic cancel vd=#" + displayId + " reason=" + reason);
                return;
            }
            boolean wasTracked = mActiveDisplays.remove(key) != null || mPostedSignature.remove(key) != null;
            mSawBubbleFlag.remove(key);
            mPostedWhileBubblesAllowed.remove(key);
            if (wasTracked) {
                mProgrammaticCancelUntilMs.put(key, Long.valueOf(now + PROGRAMMATIC_CANCEL_GRACE_MS));
                shouldDestroyDaemonVd = true;
            }
            syncWatchdogLocked();
        }

        // Always cancel notification & purge any orphaned disabled child channel so future VDs bubble cleanly
        cancelBubbleForDisplay(displayId);
        VdBubbleActivity.finishForDisplay(displayId);
        if (VdPipActivity.getActiveDisplayId() == displayId) {
            VdPipActivity.finishQuietly();
        }

        if (shouldDestroyDaemonVd) {
            Log.i(TAG, "User dismissed/disabled Bubble vd=#" + displayId + " reason=" + reason + " -> destroy_vd(remove_task=true)");
            VdHostApp.ensureIpc(mContext).destroyVdAsync(displayId, true);
        }
    }

    private void runBubbleWatchdogTick() {
        List<Integer> postedIds;
        Set<Integer> sawFlagCopy;
        Set<Integer> allowedOnPostCopy;
        synchronized (mLock) {
            if (mPostedWhileBubblesAllowed.isEmpty()) {
                return;
            }
            postedIds = new ArrayList<Integer>(mPostedWhileBubblesAllowed);
            sawFlagCopy = new HashSet<Integer>(mSawBubbleFlag);
            allowedOnPostCopy = new HashSet<Integer>(mPostedWhileBubblesAllowed);
        }

        List<Integer> dismissIds = new ArrayList<Integer>();
        List<String> dismissReasons = new ArrayList<String>();
        List<Integer> newlySawFlag = new ArrayList<Integer>();

        try {
            NotificationManager nm = (NotificationManager) mContext.getSystemService(Context.NOTIFICATION_SERVICE);
            if (nm != null) {
                boolean enabledNow = nm.areNotificationsEnabled();
                boolean allowedNow = nm.areBubblesAllowed();
                HashMap<Integer, Integer> activeNotifFlags = new HashMap<Integer, Integer>();
                try {
                    StatusBarNotification[] active = nm.getActiveNotifications();
                    if (active != null) {
                        for (int i = 0; i < active.length; i++) {
                            StatusBarNotification sbn = active[i];
                            if (sbn != null && sbn.getNotification() != null) {
                                activeNotifFlags.put(
                                        Integer.valueOf(sbn.getId()),
                                        Integer.valueOf(sbn.getNotification().flags)
                                );
                            }
                        }
                    }
                } catch (Throwable ignored) {}

                for (int i = 0; i < postedIds.size(); i++) {
                    Integer key = postedIds.get(i);
                    int did = key.intValue();
                    boolean wasAllowedAtPost = allowedOnPostCopy.contains(key);

                    // Case 4: App-wide notifications or bubbles disabled (true -> false transition while Bubble active)
                    if (wasAllowedAtPost && (!enabledNow || !allowedNow)) {
                        dismissIds.add(key);
                        dismissReasons.add(!enabledNow ? "notifications_disabled_global" : "bubbles_disabled_global");
                        continue;
                    }

                    // Case 3 safety net: per-conversation child channel disabled (public API only)
                    try {
                        NotificationChannel convCh = nm.getNotificationChannel(CHANNEL_ID, "vd_" + did);
                        if (convCh != null && !CHANNEL_ID.equals(convCh.getId()) && !convCh.canBubble()) {
                            dismissIds.add(key);
                            dismissReasons.add("conv_bubble_disabled");
                            continue;
                        }
                    } catch (Throwable ignored) {}

                    Integer flags = activeNotifFlags.get(Integer.valueOf(NOTIF_ID_BASE + did));
                    if (flags != null && (flags.intValue() & Notification.FLAG_BUBBLE) != 0) {
                        if (!sawFlagCopy.contains(key)) {
                            newlySawFlag.add(key);
                        }
                        continue;
                    }

                    // Only treat missing notification or stripped FLAG_BUBBLE as user dismissal AFTER
                    // FLAG_BUBBLE was actually observed live (prevents false-kills under DND / lockscreen).
                    if (sawFlagCopy.contains(key)) {
                        dismissIds.add(key);
                        dismissReasons.add(flags == null ? "notif_missing" : "bubble_flag_stripped");
                    }
                }
            }
        } catch (Throwable t) {
            Log.w(TAG, "Bubble watchdog check failed: " + t.getMessage());
        }

        if (!newlySawFlag.isEmpty()) {
            synchronized (mLock) {
                for (int i = 0; i < newlySawFlag.size(); i++) {
                    Integer k = newlySawFlag.get(i);
                    if (mPostedSignature.containsKey(k)) {
                        mSawBubbleFlag.add(k);
                    }
                }
            }
        }

        for (int i = 0; i < dismissIds.size(); i++) {
            onUserBubbleDismissed(dismissIds.get(i).intValue(), dismissReasons.get(i));
        }

        synchronized (mLock) {
            syncWatchdogLocked();
        }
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

    private void deleteOrphanedConversationChannelQuietly(NotificationManager nm, int displayId) {
        if (nm == null) return;
        try {
            NotificationChannel convCh = nm.getNotificationChannel(CHANNEL_ID, "vd_" + displayId);
            if (convCh != null && convCh.getId() != null && !CHANNEL_ID.equals(convCh.getId())) {
                nm.deleteNotificationChannel(convCh.getId());
                Log.i(TAG, "Deleted orphaned conversation child channel=" + convCh.getId() + " for vd=#" + displayId);
            }
        } catch (Throwable ignored) {}
    }

    private void postBubbleForDisplay(VdSummary d, boolean autoExpand) {
        try {
            NotificationManager nm = (NotificationManager) mContext.getSystemService(Context.NOTIFICATION_SERVICE);
            ShortcutManager sm = (ShortcutManager) mContext.getSystemService(Context.SHORTCUT_SERVICE);
            if (nm == null || sm == null) return;

            boolean notifEnabled = nm.areNotificationsEnabled();
            if (!notifEnabled) {
                Integer key = Integer.valueOf(d.displayId);
                synchronized (mLock) {
                    mPostedSignature.remove(key);
                    mPostedWhileBubblesAllowed.remove(key);
                    mSawBubbleFlag.remove(key);
                    syncWatchdogLocked();
                }
                Log.i(TAG, "Skipping Bubble post vd=#" + d.displayId + " (notifications disabled; keeping headless VD alive)");
                return;
            }

            boolean zh = isChinese();
            NotificationChannel ch = new NotificationChannel(CHANNEL_ID,
                    zh ? "副屏气泡" : "Display bubbles", NotificationManager.IMPORTANCE_HIGH);
            ch.setAllowBubbles(true);
            ch.setDescription(zh ? "在气泡或画中画中查看和操作副屏"
                    : "View and control virtual displays in bubbles or picture-in-picture");
            nm.createNotificationChannel(ch);

            // Clear any leftover disabled conversation child channel before re-posting this displayId
            try {
                NotificationChannel existingConv = nm.getNotificationChannel(CHANNEL_ID, "vd_" + d.displayId);
                if (existingConv != null && !CHANNEL_ID.equals(existingConv.getId()) && !existingConv.canBubble()) {
                    nm.deleteNotificationChannel(existingConv.getId());
                }
            } catch (Throwable ignored) {}

            String shortcutId = "vd_" + d.displayId;
            int notifId = NOTIF_ID_BASE + d.displayId;
            String label = d.displayLabel();

            Uri iconUri = IconProvider.cachedIconUri(mContext, d.iconSha256);
            Icon bubbleIcon = iconUri == null
                    ? Icon.createWithResource(mContext.getPackageName(), RES_MIPMAP_IC_LAUNCHER)
                    : Icon.createWithAdaptiveBitmapContentUri(iconUri);

            Intent bubbleIntent = buildBubbleIntent(d.displayId, label);
            PendingIntent bubblePi = PendingIntent.getActivity(
                    mContext,
                    d.displayId,
                    bubbleIntent,
                    PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_MUTABLE
            );

            Intent bubbleDelIntent = new Intent(mContext, VdBubbleDismissReceiver.class)
                    .setAction(VdBubbleDismissReceiver.ACTION_BUBBLE_DELETED)
                    .setData(Uri.parse("vd-bubble-del://" + d.displayId))
                    .putExtra("display_id", d.displayId);
            PendingIntent bubbleDelPi = PendingIntent.getBroadcast(
                    mContext,
                    REQ_BUBBLE_DEL_BASE + d.displayId,
                    bubbleDelIntent,
                    PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE
            );

            Intent notifDelIntent = new Intent(mContext, VdBubbleDismissReceiver.class)
                    .setAction(VdBubbleDismissReceiver.ACTION_NOTIF_DELETED)
                    .setData(Uri.parse("vd-notif-del://" + d.displayId))
                    .putExtra("display_id", d.displayId);
            PendingIntent notifDelPi = PendingIntent.getBroadcast(
                    mContext,
                    REQ_NOTIF_DEL_BASE + d.displayId,
                    notifDelIntent,
                    PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE
            );

            Person mePerson = new Person.Builder()
                    .setName(zh ? "我" : "Me")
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
                    .setDeleteIntent(bubbleDelPi)
                    .build();

            String sub = displayName(d.displayId) + " · " + (d.foregroundPkg.isEmpty() ? d.name : d.foregroundPkg);
            Notification.MessagingStyle style = new Notification.MessagingStyle(mePerson)
                    .setConversationTitle(label)
                    .addMessage(sub, System.currentTimeMillis(), peerPerson);

            Notification notif = new Notification.Builder(mContext, CHANNEL_ID)
                    .setSmallIcon(RES_MIPMAP_IC_NOTIFICATION)
                    .setCategory(Notification.CATEGORY_MESSAGE)
                    .setShortcutId(shortcutId)
                    .addPerson(peerPerson)
                    .setStyle(style)
                    .setBubbleMetadata(meta)
                    .setContentIntent(bubblePi)
                    .setDeleteIntent(notifDelPi)
                    .setOnlyAlertOnce(!autoExpand)
                    .build();

            boolean canBubble = nm.areNotificationsEnabled() && nm.areBubblesAllowed();
            Integer key = Integer.valueOf(d.displayId);
            synchronized (mLock) {
                mProgrammaticCancelUntilMs.remove(key);
                if (canBubble) {
                    mPostedWhileBubblesAllowed.add(key);
                } else {
                    mPostedWhileBubblesAllowed.remove(key);
                    mSawBubbleFlag.remove(key);
                }
                syncWatchdogLocked();
            }

            nm.notify(notifId, notif);
            Log.i(TAG, "Posted Bubble vd=#" + d.displayId + " label=" + label
                    + " sha=" + (d.iconSha256.length() > 8 ? d.iconSha256.substring(0, 8) : "default")
                    + " autoExpand=" + autoExpand + " canBubble=" + canBubble);
        } catch (Throwable t) {
            Log.w(TAG, "postBubbleForDisplay(#" + d.displayId + ") failed: " + t.getClass().getSimpleName() + ": " + t.getMessage());
        }
    }

    private void cancelBubbleForDisplay(int displayId) {
        try {
            NotificationManager nm = (NotificationManager) mContext.getSystemService(Context.NOTIFICATION_SERVICE);
            if (nm != null) {
                nm.cancel(NOTIF_ID_BASE + displayId);
                deleteOrphanedConversationChannelQuietly(nm, displayId);
            }
        } catch (Throwable ignored) {}
        try {
            ShortcutManager sm = (ShortcutManager) mContext.getSystemService(Context.SHORTCUT_SERVICE);
            if (sm != null) {
                sm.removeDynamicShortcuts(Collections.singletonList("vd_" + displayId));
            }
        } catch (Throwable ignored) {}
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
                        MiniJson.getString(m, "layout_id"),
                        MiniJson.getInt(m, "width", 720),
                        MiniJson.getInt(m, "height", 1560),
                        MiniJson.getBool(m, "human_locked", false),
                        MiniJson.getLong(m, "human_yield_remaining_ms", 0L),
                        MiniJson.getBool(m, "app_exited", false)
                ));
            }
        }
        return out;
    }
}
