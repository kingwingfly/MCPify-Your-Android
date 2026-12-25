package io.local.phonebridge;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Person;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ShortcutInfo;
import android.content.pm.ShortcutManager;
import android.graphics.Bitmap;
import android.graphics.drawable.Icon;
import android.util.Log;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Map;

/**
 * Coordinates Android 17 native Bubbles and Bubble <-> PiP collaboration console
 * driven by daemon-pushed `vd_state_event` IPC messages (zero SYSTEM_ALERT_WINDOW).
 *
 * Enforces all 4 empirically verified Android 17 (SDK 37) BubbleExtractor invariants:
 * 1. Package has MAIN/LAUNCHER activity for ShortcutManager.pushDynamicShortcut().
 * 2. MessagingStyle uses distinct `me` and `peer` Person instances with setBot(false).
 * 3. BubbleMetadata uses PendingIntent.FLAG_MUTABLE | FLAG_UPDATE_CURRENT + Icon.createWithResource().
 * 4. BubbleActivity declares allowEmbedded=true, resizeableActivity=true, documentLaunchMode=always(2).
 */
public final class BubbleManager {
    private static final String TAG = "LocalBridgeBubble";
    public static final String CHANNEL_ID = "prism_vd_console";
    public static final String SHORTCUT_ID = "prism_vd_console_shortcut";
    public static final int NOTIF_ID = 3001;
    public static final int RES_MIPMAP_IC_LAUNCHER = 0x7F010000;

    public static final class VdSummary {
        public final int displayId;
        public final String name;
        public final String foregroundPkg;
        public final int width;
        public final int height;

        public VdSummary(int displayId, String name, String foregroundPkg, int width, int height) {
            this.displayId = displayId;
            this.name = name != null && !name.isEmpty() ? name : "default";
            this.foregroundPkg = foregroundPkg != null ? foregroundPkg : "";
            this.width = width;
            this.height = height;
        }
    }

    private static volatile BubbleManager sInstance;

    private final Context mContext;
    private final Object mLock = new Object();
    private List<VdSummary> mActiveDisplays = Collections.emptyList();
    private boolean mVdBubbleEnabled = true;
    private boolean mActPaused = false;
    private boolean mSessionMuted = false;
    private boolean mHadActiveDisplays = false;
    private volatile int mPreferredDisplayId = -1;

    private BubbleManager(Context appContext) {
        mContext = appContext;
    }

    public static BubbleManager get(Context ctx) {
        BubbleManager cur = sInstance;
        if (cur != null) return cur;
        synchronized (BubbleManager.class) {
            if (sInstance == null) {
                Context app = ctx.getApplicationContext();
                sInstance = new BubbleManager(app != null ? app : ctx);
            }
            return sInstance;
        }
    }

    public List<VdSummary> getActiveDisplays() {
        synchronized (mLock) {
            return new ArrayList<VdSummary>(mActiveDisplays);
        }
    }

    public int getPreferredDisplayId() {
        return mPreferredDisplayId;
    }

    public void setPreferredDisplayId(int displayId) {
        mPreferredDisplayId = displayId;
    }

    public boolean areBubblesAllowed() {
        try {
            NotificationManager nm = (NotificationManager) mContext.getSystemService(Context.NOTIFICATION_SERVICE);
            return nm != null && nm.areBubblesAllowed();
        } catch (Throwable t) {
            return false;
        }
    }

    public int getBubblePreference() {
        try {
            NotificationManager nm = (NotificationManager) mContext.getSystemService(Context.NOTIFICATION_SERVICE);
            return nm != null ? nm.getBubblePreference() : 0;
        } catch (Throwable t) {
            return 0;
        }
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
                        MiniJson.getInt(m, "width", 1080),
                        MiniJson.getInt(m, "height", 2340)
                ));
            }
        }
        return out;
    }

    public void onVdStateEvent(Map<String, Object> msg) {
        List<VdSummary> parsed = parseDisplayList(MiniJson.getList(msg, "active_displays"));
        boolean bubbleEnabled = MiniJson.getBool(msg, "vd_bubble_enabled", true);
        boolean actPaused = MiniJson.getBool(msg, "act_paused", false);

        boolean shouldPost = false;
        boolean shouldCancel = false;
        boolean shouldCloseConsoles = false;
        String summaryText = "";

        synchronized (mLock) {
            if (!parsed.isEmpty() && !mHadActiveDisplays) {
                // Fresh VirtualDisplay session resets previous silent-hide mute
                mSessionMuted = false;
            }
            mActiveDisplays = parsed;
            mVdBubbleEnabled = bubbleEnabled;
            mActPaused = actPaused;
            mHadActiveDisplays = !parsed.isEmpty();

            if (parsed.isEmpty() || actPaused || !bubbleEnabled) {
                shouldCancel = true;
                shouldCloseConsoles = true;
                if (parsed.isEmpty() || actPaused) {
                    mPreferredDisplayId = -1;
                }
            } else if (!mSessionMuted) {
                shouldPost = true;
                summaryText = buildSummary(parsed);
            }
        }

        if (shouldCancel) {
            cancelBubbleNotification();
        } else if (shouldPost) {
            postBubbleNotification(false, summaryText);
        }

        if (shouldCloseConsoles) {
            BubbleActivity.finishIfRunning();
            PipPreviewActivity.finishIfRunning();
        } else {
            BubbleActivity.notifyDisplaysUpdated(parsed);
            PipPreviewActivity.notifyDisplaysUpdated(parsed);
        }
    }

    public void onDaemonDisconnected() {
        synchronized (mLock) {
            mActiveDisplays = Collections.emptyList();
            mHadActiveDisplays = false;
            mSessionMuted = false;
            mPreferredDisplayId = -1;
        }
        cancelBubbleNotification();
        BubbleActivity.finishIfRunning();
        PipPreviewActivity.finishIfRunning();
    }

    /** Hides Bubble without destroying active VDs until the next fresh VD session. */
    public void muteCurrentSession() {
        synchronized (mLock) {
            mSessionMuted = true;
        }
        cancelBubbleNotification();
    }

    /** Called by PiP RemoteAction ("返回控制台") while PipPreviewActivity is visible. */
    public void expandBubbleFromPip(int displayId) {
        String summary;
        synchronized (mLock) {
            mSessionMuted = false;
            if (displayId > 0) mPreferredDisplayId = displayId;
            summary = buildSummary(mActiveDisplays);
        }
        if (areBubblesAllowed()) {
            postBubbleNotification(true, summary);
        } else {
            launchConsoleDirectly(displayId);
        }
        PipPreviewActivity.finishIfRunning();
    }

    /** Called by MainActivity Overview button while MainActivity is foreground. */
    public void openBubbleFromUi(int displayId) {
        String summary;
        synchronized (mLock) {
            mSessionMuted = false;
            if (displayId > 0) mPreferredDisplayId = displayId;
            summary = buildSummary(mActiveDisplays);
        }
        if (areBubblesAllowed()) {
            postBubbleNotification(true, summary);
        } else {
            launchConsoleDirectly(displayId);
        }
    }

    private void launchConsoleDirectly(int displayId) {
        try {
            Intent i = new Intent(mContext, BubbleActivity.class);
            i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            if (displayId > 0) i.putExtra("display_id", displayId);
            mContext.startActivity(i);
        } catch (Throwable t) {
            Log.w(TAG, "Failed launching BubbleActivity directly: " + t.getMessage());
        }
    }

    private static String buildSummary(List<VdSummary> displays) {
        if (displays == null || displays.isEmpty()) {
            return "后台副屏待命中";
        }
        if (displays.size() == 1) {
            VdSummary d = displays.get(0);
            String app = d.foregroundPkg.isEmpty() ? d.name : d.foregroundPkg;
            return "后台副屏 #" + d.displayId + " · " + app;
        }
        return displays.size() + " 个后台副屏运行中";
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

    private void postBubbleNotification(boolean autoExpand, String summaryText) {
        try {
            NotificationManager nm = (NotificationManager) mContext.getSystemService(Context.NOTIFICATION_SERVICE);
            ShortcutManager sm = (ShortcutManager) mContext.getSystemService(Context.SHORTCUT_SERVICE);
            if (nm == null || sm == null) return;

            NotificationChannel ch = new NotificationChannel(CHANNEL_ID, "棱镜后台副屏", NotificationManager.IMPORTANCE_HIGH);
            ch.setAllowBubbles(true);
            ch.setDescription("后台副屏实时监控与画中画控制气泡");
            nm.createNotificationChannel(ch);

            Icon bubbleIcon = Icon.createWithResource(mContext.getPackageName(), RES_MIPMAP_IC_LAUNCHER);
            Person mePerson = new Person.Builder()
                    .setName("我")
                    .build();
            Person peerPerson = new Person.Builder()
                    .setName("棱镜副屏")
                    .setIcon(bubbleIcon)
                    .setImportant(true)
                    .setBot(false)
                    .build();

            Intent bubbleIntent = new Intent(mContext, BubbleActivity.class);
            bubbleIntent.setAction(Intent.ACTION_VIEW);
            int prefId = mPreferredDisplayId;
            if (prefId > 0) {
                bubbleIntent.putExtra("display_id", prefId);
            }
            PendingIntent bubblePi = PendingIntent.getActivity(
                    mContext,
                    101,
                    bubbleIntent,
                    PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_MUTABLE
            );

            ShortcutInfo shortcut = new ShortcutInfo.Builder(mContext, SHORTCUT_ID)
                    .setShortLabel("棱镜副屏")
                    .setLongLived(true)
                    .setIcon(bubbleIcon)
                    .setPerson(peerPerson)
                    .setIntent(bubbleIntent)
                    .build();
            sm.pushDynamicShortcut(shortcut);

            Notification.BubbleMetadata meta = new Notification.BubbleMetadata.Builder(bubblePi, bubbleIcon)
                    .setDesiredHeight(600)
                    .setAutoExpandBubble(autoExpand)
                    .setSuppressNotification(false)
                    .build();

            Notification.MessagingStyle style = new Notification.MessagingStyle(mePerson)
                    .setConversationTitle("棱镜后台副屏")
                    .addMessage(summaryText, System.currentTimeMillis(), peerPerson);

            Notification notif = new Notification.Builder(mContext, CHANNEL_ID)
                    .setSmallIcon(RES_MIPMAP_IC_LAUNCHER)
                    .setCategory(Notification.CATEGORY_MESSAGE)
                    .setShortcutId(SHORTCUT_ID)
                    .addPerson(peerPerson)
                    .setStyle(style)
                    .setBubbleMetadata(meta)
                    .setContentIntent(bubblePi)
                    .setOnlyAlertOnce(!autoExpand)
                    .build();

            nm.notify(NOTIF_ID, notif);
            Log.i(TAG, "Posted VD bubble autoExpand=" + autoExpand + " allowed=" + nm.areBubblesAllowed());
        } catch (Throwable t) {
            Log.w(TAG, "postBubbleNotification failed: " + t.getClass().getSimpleName() + ": " + t.getMessage());
        }
    }

    public void cancelBubbleNotification() {
        try {
            NotificationManager nm = (NotificationManager) mContext.getSystemService(Context.NOTIFICATION_SERVICE);
            if (nm != null) {
                nm.cancel(NOTIF_ID);
            }
        } catch (Throwable ignored) {}
    }

    /**
     * Atomically pauses remote actuation (`act_paused=true`); daemon's partial-update
     * `SetKillSwitchPayload` preserves all omitted flags without extra RPCs or fallback clobber.
     */
    public static void pauseRemoteActuationPreserveFlags(Context ctx) {
        Context appCtx = ctx.getApplicationContext() != null ? ctx.getApplicationContext() : ctx;
        BridgeIpcServer ipc = BridgeApp.ensureIpc(appCtx);
        ipc.callUiRpc("set_kill_switch", "{\"act_paused\":true}");
    }
}
