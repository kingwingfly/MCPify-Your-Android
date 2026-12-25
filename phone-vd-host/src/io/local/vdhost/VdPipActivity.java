package io.local.vdhost;

import android.app.Activity;
import android.app.PendingIntent;
import android.app.PictureInPictureParams;
import android.app.RemoteAction;
import android.content.Context;
import android.content.Intent;
import android.content.res.Configuration;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Base64;
import android.util.Log;
import android.util.Rational;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.TextView;

import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * Seamless In-Place Channel-Switching 9:19 Portrait Picture-in-Picture Activity.
 *
 * Fixes the multi-VD PiP swap bug: when app1 is already live in PiP and the user taps "PiP"
 * inside app2's Bubble, `openOrSwap()` swaps `mDisplayId` / `mLabel` / `setPictureInPictureParams()`
 * directly IN-PROCESS with ZERO Activity relaunch, ZERO flicker, and ZERO accidental PiP close!
 */
public final class VdPipActivity extends Activity {
    private static final String TAG = "VdHostPip";
    private static final int OBSIDIAN_BG = 0xFF090D16;
    private static final long POLL_INTERVAL_MS = 200L; // 5 FPS

    private static volatile VdPipActivity sInstance;

    private final Handler mMain = new Handler(Looper.getMainLooper());
    private final ExecutorService mExec = Executors.newSingleThreadExecutor();
    private final AtomicBoolean mPollInFlight = new AtomicBoolean(false);

    private volatile boolean mStarted = false;
    private volatile boolean mWantPip = true;
    private volatile boolean mClosingOrHandled = false;
    private boolean mPendingExpandFromPip = false;
    private volatile int mDisplayId = -1;
    private volatile String mLabel = "后台副屏";
    private volatile String mLastFrameHash = null;
    private Bitmap mCurrentBitmap;

    private ImageView mImageView;
    private TextView mStatusText;

    private final Runnable mPollTick = new Runnable() {
        @Override
        public void run() {
            if (!mStarted) return;
            requestNextFrame();
            mMain.postDelayed(this, POLL_INTERVAL_MS);
        }
    };

    /**
     * Opens PiP if not running, or swaps displayed VD in-place with zero flicker if already in PiP.
     * Returns true if swapped in-place (existing PiP kept alive), false if launched fresh.
     */
    public static boolean openOrSwap(Context ctx, int displayId, String label) {
        final VdPipActivity cur = sInstance;
        if (cur != null && cur.mStarted && !cur.mClosingOrHandled && !cur.isFinishing() && !cur.isDestroyed()) {
            try {
                if (cur.isInPictureInPictureMode()) {
                    cur.swapDisplayInPlace(displayId, label);
                    return true;
                }
            } catch (Throwable ignored) {}
        }
        try {
            Intent i = new Intent(ctx, VdPipActivity.class);
            i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            i.putExtra("display_id", displayId);
            i.putExtra("label", label != null ? label : ("副屏 #" + displayId));
            i.putExtra("enter_pip", true);
            ctx.startActivity(i);
        } catch (Throwable t) {
            Log.w(TAG, "Failed launching VdPipActivity: " + t.getMessage());
        }
        return false;
    }

    public void swapDisplayInPlace(final int newDisplayId, final String newLabel) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (mClosingOrHandled || isFinishing() || isDestroyed()) return;
                Log.i(TAG, "swapDisplayInPlace old=" + mDisplayId + " -> new=" + newDisplayId + " label=" + newLabel);
                mDisplayId = newDisplayId;
                mLabel = (newLabel != null && !newLabel.isEmpty()) ? newLabel : ("副屏 #" + newDisplayId);
                mLastFrameHash = null;
                try {
                    setPictureInPictureParams(buildPipParams());
                } catch (Throwable t) {
                    Log.w(TAG, "setPictureInPictureParams on swap failed: " + t.getMessage());
                }
                requestNextFrame();
            }
        });
    }

    public static void finishQuietly() {
        final VdPipActivity cur = sInstance;
        if (cur != null) {
            cur.mClosingOrHandled = true;
            cur.runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    cur.mPendingExpandFromPip = false;
                    try { cur.finishAndRemoveTask(); } catch (Throwable ignored) {}
                }
            });
        }
    }

    public static void notifyDisplaysUpdated(final List<VdBubbleManager.VdSummary> displays) {
        final VdPipActivity cur = sInstance;
        if (cur == null) return;
        cur.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (displays == null || displays.isEmpty()) {
                    cur.mClosingOrHandled = true;
                    cur.mPendingExpandFromPip = false;
                    try { cur.finishAndRemoveTask(); } catch (Throwable ignored) {}
                    return;
                }
                for (int i = 0; i < displays.size(); i++) {
                    VdBubbleManager.VdSummary d = displays.get(i);
                    if (d.displayId == cur.mDisplayId) {
                        String lbl = d.displayLabel();
                        if (!lbl.equals(cur.mLabel)) {
                            cur.mLabel = lbl;
                            try { cur.setPictureInPictureParams(cur.buildPipParams()); } catch (Throwable ignored) {}
                        }
                        return;
                    }
                }
                // Current displayed VD was destroyed; switch cleanly to first remaining active VD
                VdBubbleManager.VdSummary next = displays.get(0);
                cur.swapDisplayInPlace(next.displayId, next.displayLabel());
            }
        });
    }

    public static int getActiveDisplayId() {
        VdPipActivity cur = sInstance;
        return cur != null ? cur.mDisplayId : -1;
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        sInstance = this;
        VdHostApp.ensureIpc(this);

        try {
            Window w = getWindow();
            if (w != null) {
                w.setStatusBarColor(OBSIDIAN_BG);
                w.setNavigationBarColor(OBSIDIAN_BG);
                View d = w.getDecorView();
                if (d != null) d.setBackgroundColor(OBSIDIAN_BG);
            }
        } catch (Throwable ignored) {}

        parseIntent(getIntent());

        FrameLayout root = new FrameLayout(this);
        root.setBackgroundColor(OBSIDIAN_BG);

        mImageView = new ImageView(this);
        mImageView.setScaleType(ImageView.ScaleType.FIT_CENTER);
        root.addView(mImageView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        mStatusText = new TextView(this);
        mStatusText.setText(mLabel);
        mStatusText.setTextColor(0xFF94A3B8);
        mStatusText.setTextSize(12f);
        mStatusText.setGravity(Gravity.CENTER);
        mStatusText.setPadding(16, 16, 16, 16);
        root.addView(mStatusText, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT, Gravity.CENTER));

        setContentView(root);
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        int did = intent != null ? intent.getIntExtra("display_id", -1) : -1;
        String lbl = intent != null ? intent.getStringExtra("label") : null;
        if (did > 0 && isInPictureInPictureMode()) {
            swapDisplayInPlace(did, lbl);
            return;
        }
        parseIntent(intent);
    }

    private void parseIntent(Intent intent) {
        if (intent != null) {
            mWantPip = intent.getBooleanExtra("enter_pip", true);
            int did = intent.getIntExtra("display_id", -1);
            if (did > 0) mDisplayId = did;
            String lbl = intent.getStringExtra("label");
            if (lbl != null && !lbl.isEmpty()) mLabel = lbl;
        }
        mLastFrameHash = null;
    }

    @Override
    protected void onStart() {
        super.onStart();
        sInstance = this;
        mStarted = true;
        mMain.removeCallbacks(mPollTick);
        mMain.post(mPollTick);
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (mPendingExpandFromPip) {
            mPendingExpandFromPip = false;
            if (!mClosingOrHandled && !isFinishing() && !isDestroyed()) {
                mClosingOrHandled = true;
                VdBubbleManager.get(this).expandBubble(mDisplayId);
                try { finishAndRemoveTask(); } catch (Throwable ignored) {}
            }
            return;
        }
        if (mWantPip && !mClosingOrHandled && !isInPictureInPictureMode()) {
            mWantPip = false;
            mMain.postDelayed(new Runnable() {
                @Override
                public void run() {
                    if (!mStarted || mClosingOrHandled || isFinishing() || isInPictureInPictureMode()) return;
                    try {
                        boolean ok = enterPictureInPictureMode(buildPipParams());
                        Log.i(TAG, "enterPictureInPictureMode ok=" + ok + " displayId=" + mDisplayId);
                    } catch (Throwable t) {
                        Log.w(TAG, "enterPictureInPictureMode failed: " + t.getMessage());
                    }
                }
            }, 120L);
        }
    }

    @Override
    public void onPictureInPictureModeChanged(boolean isInPip, Configuration newConfig) {
        Log.i(TAG, "onPictureInPictureModeChanged isInPip=" + isInPip + " closing=" + mClosingOrHandled);
        if (!isInPip && !mClosingOrHandled && !isFinishing() && !isDestroyed()) {
            // Defer expand to onResume(): drag-to-X dismiss goes straight to onStop() without onResume()
            mPendingExpandFromPip = true;
        }
    }

    @Override
    protected void onStop() {
        mStarted = false;
        mPendingExpandFromPip = false;
        mMain.removeCallbacks(mPollTick);
        super.onStop();
    }

    @Override
    protected void onDestroy() {
        mStarted = false;
        mMain.removeCallbacksAndMessages(null);
        mExec.shutdownNow();
        if (sInstance == this) sInstance = null;
        if (mImageView != null) mImageView.setImageBitmap(null);
        if (mCurrentBitmap != null && !mCurrentBitmap.isRecycled()) {
            mCurrentBitmap.recycle();
            mCurrentBitmap = null;
        }
        super.onDestroy();
    }

    private PictureInPictureParams buildPipParams() {
        int did = mDisplayId;
        Intent expandIntent = new Intent(this, VdPipActionReceiver.class)
                .setAction(VdPipActionReceiver.ACTION_EXPAND_BUBBLE)
                .putExtra("display_id", did);
        PendingIntent expandPi = PendingIntent.getBroadcast(
                this, 401, expandIntent, PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);

        Intent destroyIntent = new Intent(this, VdPipActionReceiver.class)
                .setAction(VdPipActionReceiver.ACTION_DESTROY_VD)
                .putExtra("display_id", did);
        PendingIntent destroyPi = PendingIntent.getBroadcast(
                this, 402, destroyIntent, PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);

        List<RemoteAction> actions = new ArrayList<RemoteAction>();
        actions.add(new RemoteAction(
                VdBubbleManager.makeAccentActionIcon(0xFF38BDF8),
                "返回控制",
                "展开当前副屏气泡",
                expandPi));
        actions.add(new RemoteAction(
                VdBubbleManager.makeAccentActionIcon(0xFFF87171),
                "关闭此副屏",
                "销毁当前虚拟副屏",
                destroyPi));

        return new PictureInPictureParams.Builder()
                .setAspectRatio(new Rational(9, 19))
                .setActions(actions)
                .setTitle(mLabel)
                .build();
    }

    private void requestNextFrame() {
        if (!mStarted || mDisplayId <= 0 || mExec.isShutdown() || !mPollInFlight.compareAndSet(false, true)) return;
        final int targetId = mDisplayId;
        final String lastHash = mLastFrameHash;
        try {
            mExec.execute(new Runnable() {
                @Override
                public void run() {
                    try {
                        VdIpcServer ipc = VdHostApp.ensureIpc(VdPipActivity.this);
                        if (!ipc.isConnected()) {
                            finishQuietly();
                            return;
                        }
                        Map<String, Object> req = new LinkedHashMap<String, Object>();
                        req.put("display_id", Integer.valueOf(targetId));
                        req.put("max_width", Integer.valueOf(360));
                        req.put("quality", Integer.valueOf(58));
                        if (lastHash != null && !lastHash.isEmpty()) {
                            req.put("if_none_match_hash", lastHash);
                        }
                        String respJson = ipc.callUiRpc("get_vd_frame", MiniJson.stringify(req), 2500L);
                        Map<String, Object> resp = MiniJson.parseObject(respJson);
                        if (!MiniJson.getBool(resp, "ok", false)) return;

                        Map<String, Object> data = MiniJson.getMap(resp, "data");
                        if (data == null || !MiniJson.getBool(data, "active", false)) {
                            if (mDisplayId == targetId) {
                                finishQuietly();
                            }
                            return;
                        }
                        if (mDisplayId != targetId) return;

                        final boolean blocked = MiniJson.getBool(data, "blocked", false);
                        if (blocked) {
                            runOnUiThread(new Runnable() {
                                @Override
                                public void run() {
                                    if (!mStarted || mDisplayId != targetId) return;
                                    mLastFrameHash = null;
                                    mImageView.setImageBitmap(null);
                                    if (mCurrentBitmap != null && !mCurrentBitmap.isRecycled()) {
                                        mCurrentBitmap.recycle();
                                        mCurrentBitmap = null;
                                    }
                                    mStatusText.setText("敏感界面已保护");
                                    mStatusText.setVisibility(View.VISIBLE);
                                }
                            });
                            return;
                        }

                        final String newHash = MiniJson.getString(data, "frame_hash");
                        if (MiniJson.getBool(data, "unchanged", false)) {
                            if (newHash != null && !newHash.isEmpty()) {
                                runOnUiThread(new Runnable() {
                                    @Override
                                    public void run() {
                                        if (mStarted && mDisplayId == targetId) {
                                            mLastFrameHash = newHash;
                                        }
                                    }
                                });
                            }
                            return;
                        }

                        String jpegB64 = MiniJson.getString(data, "jpeg_base64");
                        if (jpegB64 == null || jpegB64.isEmpty()) return;
                        byte[] bytes = Base64.decode(jpegB64, Base64.DEFAULT);
                        final Bitmap decoded = BitmapFactory.decodeByteArray(bytes, 0, bytes.length);
                        if (decoded == null) return;

                        runOnUiThread(new Runnable() {
                            @Override
                            public void run() {
                                if (!mStarted || mDisplayId != targetId) {
                                    if (!decoded.isRecycled()) decoded.recycle();
                                    return;
                                }
                                // Mutate mLastFrameHash strictly on UI thread after targetId check so
                                // swapDisplayInPlace() never gets its reset hash clobbered by a stale frame
                                if (newHash != null && !newHash.isEmpty()) {
                                    mLastFrameHash = newHash;
                                }
                                Bitmap prev = mCurrentBitmap;
                                mCurrentBitmap = decoded;
                                mImageView.setImageBitmap(decoded);
                                mStatusText.setVisibility(View.GONE);
                                if (prev != null && prev != decoded && !prev.isRecycled()) {
                                    prev.recycle();
                                }
                            }
                        });
                    } catch (Throwable t) {
                        Log.w(TAG, "PiP poll error: " + t.getMessage());
                    } finally {
                        mPollInFlight.set(false);
                    }
                }
            });
        } catch (RejectedExecutionException ignored) {
            mPollInFlight.set(false);
        }
    }
}
