package io.local.vdhost;

import android.app.Activity;
import android.app.PendingIntent;
import android.app.PictureInPictureParams;
import android.app.RemoteAction;
import android.content.Context;
import android.content.Intent;
import android.content.res.Configuration;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.util.Rational;
import android.view.Gravity;
import android.view.Surface;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.widget.FrameLayout;
import android.widget.TextView;

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.RejectedExecutionException;

/**
 * Native 60 FPS Zero-Copy GPU SurfaceView Picture-in-Picture Activity.
 *
 * Phase 3D architecture:
 * - Zero JPEG polling, zero ImageView, zero Bitmap decode: attaches SurfaceView Surface via
 *   1-hop Binder (IVdSurface) with width=0, height=0, dpi=0 so VD logical resolution is preserved.
 * - Dynamic PiP aspect ratio matches actual VD width/height clamped to Android's [0.42..2.39] bounds.
 * - Seamless in-place channel switching (`openOrSwap` / `swapDisplayInPlace`) detaches old VD
 *   and attaches new VD directly to the live SurfaceView with zero flicker.
 * - Fixes the multi-VD hijack bug: when `mDisplayId` disappears from `notifyDisplaysUpdated()`,
 *   PiP closes cleanly immediately instead of hijacking another active VD!
 */
public final class VdPipActivity extends Activity implements SurfaceHolder.Callback {
    private static final String TAG = "VdHostPip";
    private static final int OBSIDIAN_BG = 0xFF090D16;

    private static volatile VdPipActivity sInstance;

    private final Handler mMain = new Handler(Looper.getMainLooper());
    private final ExecutorService mSurfaceExec = Executors.newSingleThreadExecutor();
    private final Object mSurfaceLock = new Object();

    private volatile boolean mStarted = false;
    private volatile boolean mWantPip = true;
    private volatile boolean mClosingOrHandled = false;
    private boolean mPendingExpandFromPip = false;
    private volatile int mDisplayId = -1;
    private volatile String mLabel = "后台副屏";
    private volatile int mVdWidth = 9;
    private volatile int mVdHeight = 19;

    private Surface mLiveSurface = null;
    private Surface mLastAttachedSurface = null;
    private int mLastAttachedDisplayId = -1;
    private long mAttachToken = 0L;

    private SurfaceView mSurfaceView;
    private TextView mStatusText;

    private final Runnable mBinderReadyListener = new Runnable() {
        @Override
        public void run() {
            synchronized (mSurfaceLock) {
                mLastAttachedSurface = null;
                mLastAttachedDisplayId = -1;
                mAttachToken = 0L;
            }
            attachCurrentSurfaceAsync();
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
                final int oldDisplayId = mDisplayId;
                Log.i(TAG, "swapDisplayInPlace old=" + oldDisplayId + " -> new=" + newDisplayId + " label=" + newLabel);
                mDisplayId = newDisplayId;
                mLabel = (newLabel != null && !newLabel.isEmpty()) ? newLabel : ("副屏 #" + newDisplayId);
                syncDimsFromManager(newDisplayId);
                updatePipParamsQuietly();
                rebindSurfaceForSwapAsync(oldDisplayId, newDisplayId);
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
                        boolean changed = false;
                        String lbl = d.displayLabel();
                        if (!lbl.equals(cur.mLabel)) {
                            cur.mLabel = lbl;
                            changed = true;
                        }
                        if (d.width > 0 && d.height > 0 && (d.width != cur.mVdWidth || d.height != cur.mVdHeight)) {
                            cur.mVdWidth = d.width;
                            cur.mVdHeight = d.height;
                            changed = true;
                        }
                        if (changed) {
                            cur.updatePipParamsQuietly();
                        }
                        return;
                    }
                }
                // Current displayed VD was destroyed or handed off: close PiP immediately, NEVER hijack another VD!
                Log.i(TAG, "Current PiP displayId=#" + cur.mDisplayId + " no longer active -> closing PiP");
                cur.mClosingOrHandled = true;
                cur.mPendingExpandFromPip = false;
                try { cur.finishAndRemoveTask(); } catch (Throwable ignored) {}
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
        syncDimsFromManager(mDisplayId);

        FrameLayout root = new FrameLayout(this);
        root.setBackgroundColor(OBSIDIAN_BG);

        mSurfaceView = new SurfaceView(this);
        mSurfaceView.getHolder().addCallback(this);
        root.addView(mSurfaceView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        mStatusText = new TextView(this);
        mStatusText.setBackgroundColor(OBSIDIAN_BG);
        mStatusText.setText(mLabel);
        mStatusText.setTextColor(0xFF94A3B8);
        mStatusText.setTextSize(12f);
        mStatusText.setGravity(Gravity.CENTER);
        mStatusText.setPadding(16, 16, 16, 16);
        root.addView(mStatusText, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT, Gravity.CENTER));

        setContentView(root);
        VdSurfaceProvider.addReadyListener(mBinderReadyListener);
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
        int oldId = mDisplayId;
        parseIntent(intent);
        syncDimsFromManager(mDisplayId);
        if (oldId > 0 && oldId != mDisplayId) {
            rebindSurfaceForSwapAsync(oldId, mDisplayId);
        }
    }

    private void parseIntent(Intent intent) {
        if (intent != null) {
            mWantPip = intent.getBooleanExtra("enter_pip", true);
            int did = intent.getIntExtra("display_id", -1);
            if (did > 0) mDisplayId = did;
            String lbl = intent.getStringExtra("label");
            if (lbl != null && !lbl.isEmpty()) mLabel = lbl;
        }
    }

    private void syncDimsFromManager(int displayId) {
        if (displayId <= 0) return;
        VdBubbleManager.VdSummary d = VdBubbleManager.get(this).getDisplay(displayId);
        if (d != null) {
            if (d.width > 0 && d.height > 0) {
                mVdWidth = d.width;
                mVdHeight = d.height;
            }
            String lbl = d.displayLabel();
            if (!lbl.isEmpty()) mLabel = lbl;
        }
    }

    @Override
    protected void onStart() {
        super.onStart();
        sInstance = this;
        mStarted = true;
        attachCurrentSurfaceAsync();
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
        detachSurfaceSync(mDisplayId);
        super.onStop();
    }

    @Override
    protected void onDestroy() {
        mStarted = false;
        VdSurfaceProvider.removeReadyListener(mBinderReadyListener);
        mMain.removeCallbacksAndMessages(null);
        detachSurfaceSync(mDisplayId);
        if (mSurfaceView != null && mSurfaceView.getHolder() != null) {
            mSurfaceView.getHolder().removeCallback(this);
        }
        mSurfaceExec.shutdownNow();
        if (sInstance == this) sInstance = null;
        super.onDestroy();
    }

    @Override
    public void surfaceCreated(SurfaceHolder holder) {
        if (holder == null) return;
        synchronized (mSurfaceLock) {
            mLiveSurface = holder.getSurface();
        }
        attachCurrentSurfaceAsync();
    }

    @Override
    public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
        if (holder == null) return;
        synchronized (mSurfaceLock) {
            mLiveSurface = holder.getSurface();
        }
        attachCurrentSurfaceAsync();
    }

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {
        synchronized (mSurfaceLock) {
            mLiveSurface = null;
            mLastAttachedSurface = null;
            mLastAttachedDisplayId = -1;
            if (mDisplayId > 0 && mAttachToken > 0L) {
                VdSurfaceProvider.detachSurface(mDisplayId, mAttachToken);
                mAttachToken = 0L;
            }
        }
    }

    private void detachSurfaceSync(int displayId) {
        synchronized (mSurfaceLock) {
            mLastAttachedSurface = null;
            mLastAttachedDisplayId = -1;
            if (displayId > 0 && mAttachToken > 0L) {
                VdSurfaceProvider.detachSurface(displayId, mAttachToken);
                mAttachToken = 0L;
            }
        }
    }

    private void attachCurrentSurfaceAsync() {
        if (!mStarted || mClosingOrHandled || mDisplayId <= 0 || mSurfaceExec.isShutdown()) return;
        final int targetId = mDisplayId;
        try {
            mSurfaceExec.execute(new Runnable() {
                @Override
                public void run() {
                    synchronized (mSurfaceLock) {
                        if (!mStarted || mClosingOrHandled || mDisplayId != targetId) return;
                        if (mLiveSurface == null || !mLiveSurface.isValid()) return;
                        if (mAttachToken > 0L && mLastAttachedSurface == mLiveSurface && mLastAttachedDisplayId == targetId) {
                            return;
                        }
                        if (!VdSurfaceProvider.isBinderReady()) return;

                        long tok = VdSurfaceProvider.nextAttachToken();
                        // width=0, height=0, dpi=0: preserve VD logical resolution (NO resize on PiP!)
                        int[] actual = VdSurfaceProvider.attachSurface(targetId, 0, 0, 0, tok, mLiveSurface);
                        if (actual != null) {
                            mAttachToken = tok;
                            mLastAttachedSurface = mLiveSurface;
                            mLastAttachedDisplayId = targetId;
                            boolean dimsChanged = (actual[0] > 0 && actual[1] > 0
                                    && (actual[0] != mVdWidth || actual[1] != mVdHeight));
                            if (dimsChanged) {
                                mVdWidth = actual[0];
                                mVdHeight = actual[1];
                            }
                            final boolean needParamsRefresh = dimsChanged;
                            runOnUiThread(new Runnable() {
                                @Override
                                public void run() {
                                    if (mStatusText != null) mStatusText.setVisibility(View.GONE);
                                    if (needParamsRefresh) updatePipParamsQuietly();
                                }
                            });
                        }
                    }
                }
            });
        } catch (RejectedExecutionException ignored) {}
    }

    private void rebindSurfaceForSwapAsync(final int oldDisplayId, final int newDisplayId) {
        if (mSurfaceExec.isShutdown()) return;
        try {
            mSurfaceExec.execute(new Runnable() {
                @Override
                public void run() {
                    synchronized (mSurfaceLock) {
                        if (oldDisplayId > 0 && oldDisplayId != newDisplayId && mAttachToken > 0L) {
                            VdSurfaceProvider.detachSurface(oldDisplayId, mAttachToken);
                            mAttachToken = 0L;
                        }
                        mLastAttachedSurface = null;
                        mLastAttachedDisplayId = -1;
                        if (!mStarted || mClosingOrHandled || mDisplayId != newDisplayId) return;
                        if (mLiveSurface == null || !mLiveSurface.isValid()) return;
                        if (!VdSurfaceProvider.isBinderReady()) return;

                        long tok = VdSurfaceProvider.nextAttachToken();
                        int[] actual = VdSurfaceProvider.attachSurface(newDisplayId, 0, 0, 0, tok, mLiveSurface);
                        if (actual != null) {
                            mAttachToken = tok;
                            mLastAttachedSurface = mLiveSurface;
                            mLastAttachedDisplayId = newDisplayId;
                            boolean dimsChanged = (actual[0] > 0 && actual[1] > 0
                                    && (actual[0] != mVdWidth || actual[1] != mVdHeight));
                            if (dimsChanged) {
                                mVdWidth = actual[0];
                                mVdHeight = actual[1];
                            }
                            final boolean needParamsRefresh = dimsChanged;
                            runOnUiThread(new Runnable() {
                                @Override
                                public void run() {
                                    if (mStatusText != null) mStatusText.setVisibility(View.GONE);
                                    if (needParamsRefresh) updatePipParamsQuietly();
                                }
                            });
                        }
                    }
                }
            });
        } catch (RejectedExecutionException ignored) {}
    }

    private void updatePipParamsQuietly() {
        if (mClosingOrHandled || isFinishing() || isDestroyed()) return;
        try {
            setPictureInPictureParams(buildPipParams());
        } catch (Throwable t) {
            Log.w(TAG, "setPictureInPictureParams failed: " + t.getMessage());
        }
    }

    private static Rational clampPipAspectRatio(int w, int h) {
        if (w <= 0 || h <= 0) return new Rational(9, 19);
        double ratio = (double) w / (double) h;
        if (ratio < 0.42) return new Rational(42, 100);
        if (ratio > 2.39) return new Rational(239, 100);
        return new Rational(w, h);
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
                .setAspectRatio(clampPipAspectRatio(mVdWidth, mVdHeight))
                .setActions(actions)
                .setTitle(mLabel)
                .build();
    }
}
