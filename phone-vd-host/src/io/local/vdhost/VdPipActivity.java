package io.local.vdhost;

import android.app.Activity;
import android.app.PictureInPictureParams;
import android.app.RemoteAction;
import android.content.Context;
import android.content.Intent;
import android.content.res.Configuration;
import android.graphics.SurfaceTexture;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.util.Rational;
import android.view.Gravity;
import android.view.Surface;
import android.view.TextureView;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.widget.FrameLayout;
import android.widget.TextView;

import java.util.Collections;
import java.util.List;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.RejectedExecutionException;

/**
 * The virtual display renders at its confirmed resolution. The window can change
 * size independently during PiP entry, resizing, rotation and expansion.
 */
public final class VdPipActivity extends Activity implements TextureView.SurfaceTextureListener {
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
    private volatile String mLabel = VdBubbleManager.displayName(-1);
    // Display dimensions and view transforms are owned by the UI thread.
    private int mVdWidth = 720;
    private int mVdHeight = 1560;

    private SurfaceTexture mLiveTexture = null;
    private Surface mLiveSurface = null;
    private Surface mLastAttachedSurface = null;
    private int mLastAttachedDisplayId = -1;
    private long mAttachToken = 0L;

    private TextureView mTextureView;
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

    /** Returns true when the existing PiP window handled the request. */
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
            i.putExtra("label", label != null ? label : VdBubbleManager.displayName(displayId));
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
                mDisplayId = newDisplayId;
                mLabel = (newLabel != null && !newLabel.isEmpty()) ? newLabel : VdBubbleManager.displayName(newDisplayId);
                syncDimsFromManager(newDisplayId);
                updatePipParamsQuietly();
                // A Bubble may have reclaimed even the same display since our last attach.
                attachCurrentSurfaceAsync(true);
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
                if (sInstance != cur || cur.mClosingOrHandled || cur.isDestroyed()) return;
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
                        changed |= cur.setDisplaySize(d.width, d.height);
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

        mTextureView = new FrameTexture();
        mTextureView.setSurfaceTextureListener(this);
        root.addView(mTextureView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT, Gravity.CENTER));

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
        parseIntent(intent);
        syncDimsFromManager(mDisplayId);
        attachCurrentSurfaceAsync(true);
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
            setDisplaySize(d.width, d.height);
            String lbl = d.displayLabel();
            if (!lbl.isEmpty()) mLabel = lbl;
        }
    }

    // TextureView can reset the producer buffer to its measured size on relayout.
    // A PiP-sized buffer can capture just the top-left of the virtual display.
    // Keep the child at source resolution and scale its layer about the center.
    private final class FrameTexture extends TextureView {
        FrameTexture() {
            super(VdPipActivity.this);
        }

        @Override protected void onMeasure(int widthSpec, int heightSpec) {
            int width = MeasureSpec.getSize(widthSpec);
            int height = MeasureSpec.getSize(heightSpec);
            setMeasuredDimension(mVdWidth, mVdHeight);
            float fit = Math.min((float) width / mVdWidth, (float) height / mVdHeight);
            setScaleX(fit);
            setScaleY(fit);
        }
    }

    private boolean setDisplaySize(int width, int height) {
        if (width <= 0 || height <= 0 || (width == mVdWidth && height == mVdHeight)) return false;
        mVdWidth = width;
        mVdHeight = height;
        synchronized (mSurfaceLock) {
            if (mLiveTexture != null) mLiveTexture.setDefaultBufferSize(width, height);
        }
        if (mTextureView != null) mTextureView.requestLayout();
        return true;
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
                        Log.i(TAG, "enterPictureInPictureMode ok=" + ok + " displayId=" + mDisplayId
                                + " vdDims=" + mVdWidth + "x" + mVdHeight);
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
        detachSurfaceSync(false);
        super.onStop();
    }

    @Override
    protected void onDestroy() {
        mStarted = false;
        VdSurfaceProvider.removeReadyListener(mBinderReadyListener);
        mMain.removeCallbacksAndMessages(null);
        detachSurfaceSync(true);
        if (mTextureView != null) {
            mTextureView.setSurfaceTextureListener(null);
        }
        mSurfaceExec.shutdownNow();
        if (sInstance == this) sInstance = null;
        super.onDestroy();
    }

    @Override
    public void onSurfaceTextureAvailable(SurfaceTexture surfaceTexture, int width, int height) {
        if (surfaceTexture == null) return;
        detachSurfaceSync(true);
        synchronized (mSurfaceLock) {
            mLiveTexture = surfaceTexture;
            surfaceTexture.setDefaultBufferSize(mVdWidth, mVdHeight);
            mLiveSurface = new Surface(surfaceTexture);
        }
        attachCurrentSurfaceAsync();
    }

    @Override
    public void onSurfaceTextureSizeChanged(SurfaceTexture texture, int width, int height) {
        // A Bubble may already own the display. Resizing must never reclaim its surface.
        if (texture == mLiveTexture && (width != mVdWidth || height != mVdHeight)) {
            texture.setDefaultBufferSize(mVdWidth, mVdHeight);
        }
    }

    @Override
    public boolean onSurfaceTextureDestroyed(SurfaceTexture texture) {
        if (texture == mLiveTexture) detachSurfaceSync(true);
        return true;
    }

    @Override
    public void onSurfaceTextureUpdated(SurfaceTexture texture) {}

    private void detachLocked() {
        // A pending swap can already have changed mDisplayId. Detach the actual owner.
        if (mLastAttachedDisplayId > 0 && mAttachToken > 0L) {
            VdSurfaceProvider.detachSurface(mLastAttachedDisplayId, mAttachToken);
        }
        mAttachToken = 0L;
        mLastAttachedSurface = null;
        mLastAttachedDisplayId = -1;
    }

    private void detachSurfaceSync(boolean release) {
        synchronized (mSurfaceLock) {
            detachLocked();
            if (release) {
                if (mLiveSurface != null) mLiveSurface.release();
                mLiveSurface = null;
                mLiveTexture = null;
            }
        }
    }

    private void attachCurrentSurfaceAsync() {
        attachCurrentSurfaceAsync(false);
    }

    private void attachCurrentSurfaceAsync(boolean force) {
        if (!mStarted || mClosingOrHandled || mDisplayId <= 0 || mSurfaceExec.isShutdown()) return;
        final int targetId = mDisplayId;
        try {
            mSurfaceExec.execute(() -> {
                synchronized (mSurfaceLock) {
                    if (!mStarted || mClosingOrHandled || mDisplayId != targetId) return;
                    if (mLiveSurface == null || !mLiveSurface.isValid()) return;
                    if (!force && mAttachToken > 0L && mLastAttachedSurface == mLiveSurface
                            && mLastAttachedDisplayId == targetId) return;
                    if (!VdSurfaceProvider.isBinderReady()) return;
                    if (mLastAttachedDisplayId != targetId) detachLocked();

                    final long token = VdSurfaceProvider.nextAttachToken();
                    final int[] actual = VdSurfaceProvider.attachSurface(targetId, token, mLiveSurface);
                    if (actual == null) return;
                    mAttachToken = token;
                    mLastAttachedSurface = mLiveSurface;
                    mLastAttachedDisplayId = targetId;
                    mMain.post(() -> {
                        synchronized (mSurfaceLock) {
                            if (!mStarted || mClosingOrHandled || mDisplayId != targetId
                                    || mAttachToken != token || mLastAttachedSurface != mLiveSurface) return;
                        }
                        if (setDisplaySize(actual[0], actual[1])) updatePipParamsQuietly();
                        mStatusText.setVisibility(View.GONE);
                    });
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
        return new PictureInPictureParams.Builder()
                .setAspectRatio(clampPipAspectRatio(mVdWidth, mVdHeight))
                .setActions(Collections.<RemoteAction>emptyList())
                .setTitle(mLabel)
                .build();
    }
}
