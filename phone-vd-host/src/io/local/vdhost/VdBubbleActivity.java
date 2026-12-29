package io.local.vdhost;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.content.res.ColorStateList;
import android.content.res.Configuration;
import android.content.res.Resources;
import android.graphics.Canvas;
import android.graphics.ColorFilter;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.Rect;
import android.graphics.RectF;
import android.graphics.drawable.Drawable;
import android.graphics.drawable.GradientDrawable;
import android.graphics.drawable.RippleDrawable;
import android.net.Uri;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.text.Editable;
import android.text.InputType;
import android.util.DisplayMetrics;
import android.util.Log;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.Surface;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.TextView;
import android.window.OnBackInvokedCallback;
import android.window.OnBackInvokedDispatcher;

import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Pure fullscreen native 60 FPS GPU SurfaceView co-control Bubble viewport (1 instance per VD).
 *
 * Phase 5 Google Material 3 Expressive UI:
 * - Zero JPEG polling, zero ImageView frame copy: VirtualDisplay renders directly to this
 *   Activity's SurfaceView Surface via 1-hop Binder (IVdSurface).
 * - Adapts live to Android system Day/Night (`Configuration.UI_MODE_NIGHT_MASK`) and Locale (zh/en).
 * - Hidden double-tap top-44dp floating Google Material 3 pure-icon pill (ZERO text labels):
 *   42dp circular RippleDrawable touch targets with crisp antialiased Canvas vector icons
 *   for PiP, Desktop Cast, and Lock/Unlock.
 * - Minimal icon-first Material Lock chip + adaptive Day/Night Material 3 App-Exited recovery
 *   card with circular pure-icon Relaunch & Close buttons.
 */
public final class VdBubbleActivity extends Activity implements SurfaceHolder.Callback {
    private static final String TAG = "VdHostBubbleUi";
    private static final int LIGHT_BG = 0xFFF6F9FF;
    private static final int DARK_BG = 0xFF0E1422;

    private static final long BAR_AUTO_HIDE_MS = 6000L;
    private static final long DOUBLE_TAP_WINDOW_MS = 350L;
    private static final long MOVE_MIN_INTERVAL_MS = 16L; // <=60Hz coalescing
    private static final long EDITABLE_PROBE_DELAY_MS = 180L;
    private static final long EDITABLE_PROBE_RETRY_MS = 350L;
    private static final int ICON_PIP = 1;
    private static final int ICON_DESKTOP = 2;
    private static final int ICON_LOCK = 3;
    private static final int ICON_UNLOCK = 4;
    private static final int ICON_RELAUNCH = 5;
    private static final int ICON_CLOSE = 6;

    private static final ConcurrentHashMap<Integer, VdBubbleActivity> sInstances =
            new ConcurrentHashMap<Integer, VdBubbleActivity>();

    private final Handler mMain = new Handler(Looper.getMainLooper());
    private final ExecutorService mSurfaceExec = Executors.newSingleThreadExecutor();
    private final ExecutorService mInputExec = Executors.newSingleThreadExecutor();
    private final ExecutorService mProbeExec = Executors.newSingleThreadExecutor();
    private final Object mSurfaceLock = new Object();
    private final AtomicLong mProbeSeq = new AtomicLong(0L);

    private volatile boolean mVisible = false;
    private volatile int mDisplayId = -1;
    private volatile String mLabel = VdBubbleManager.displayName(-1);
    private volatile String mLayoutId;
    private volatile int mVdWidth = 720;
    private volatile int mVdHeight = 1560;
    private volatile boolean mHumanLocked = false;
    private volatile boolean mAppExited = false;
    private volatile boolean mImeVisible = false;
    private final BubbleInsets mInsets = new BubbleInsets();
    private long mInsetToken;
    private int mInsetBottom;
    private final Runnable mInsetChanged = this::requestInset;
    private volatile long mLastMoveSentMs = 0L;
    private boolean mIsDark = false;
    private boolean mIsZh = true;

    private Surface mLiveSurface = null;
    private int mSurfaceW = 0;
    private int mSurfaceH = 0;
    private int mLastAttachedW = 0;
    private int mLastAttachedH = 0;
    private Surface mLastAttachedSurface = null;
    private volatile long mAttachToken = 0L;

    // Top-edge double-tap & single-tap tracking (zero delay for single taps!)
    private float mDensity = 3.0f;
    private long mDownTimeMs = 0L;
    private float mDownX = 0f;
    private float mDownY = 0f;
    private boolean mDownInTopStrip = false;
    private boolean mSwallowGesture = false;
    private long mLastTopTapUpMs = 0L;
    private float mLastTopTapX = 0f;
    private float mLastTopTapY = 0f;

    private FrameLayout mRootView;
    private FrameLayout mSurfaceContainer;
    private SurfaceView mSurfaceView;
    private ImeProxyView mImeProxyView;
    private TextView mPlaceholderText;
    private LinearLayout mAppExitedOverlay;
    private LinearLayout mAppExitedCard;
    private TextView mExitedTitle;
    private TextView mExitedSub;
    private ImageView mBtnRelaunch;
    private ImageView mBtnCloseVd;
    private VectorIconDrawable mRelaunchDrawable;
    private VectorIconDrawable mCloseVdDrawable;
    private LinearLayout mControlBar;
    private ImageView mBtnPip;
    private ImageView mBtnDesktop;
    private ImageView mBtnLock;
    private VectorIconDrawable mPipDrawable;
    private VectorIconDrawable mDesktopDrawable;
    private VectorIconDrawable mLockDrawable;
    private LinearLayout mLockBadge;
    private VectorIconDrawable mLockBadgeIcon;
    private TextView mLockBadgeText;
    private OnBackInvokedCallback mBackCallback;

    // Updated on the UI thread. A queued resize can be superseded while local
    // input is still being delivered to the daemon.
    private volatile long mViewportGeneration;
    private final Runnable mViewportChanged = this::requestViewport;
    private final Runnable mAutoHideBar = new Runnable() {
        @Override
        public void run() {
            hideControlBar();
        }
    };

    private final Runnable mPendingEditableProbe = new Runnable() {
        @Override
        public void run() {
            runEditableProbeAsync(true);
        }
    };

    private final Runnable mPendingEditableRetry = new Runnable() {
        @Override
        public void run() {
            runEditableProbeAsync(false);
        }
    };

    private final Runnable mBinderReadyListener = new Runnable() {
        @Override
        public void run() {
            synchronized (mSurfaceLock) {
                mLastAttachedSurface = null;
                mLastAttachedW = 0;
                mLastAttachedH = 0;
                mAttachToken = 0L;
            }
            attachCurrentSurfaceAsync();
        }
    };

    public static void finishForDisplay(int displayId) {
        final VdBubbleActivity act = sInstances.remove(Integer.valueOf(displayId));
        if (act != null) {
            act.runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    try { act.finishAndRemoveTask(); } catch (Throwable ignored) {}
                }
            });
        }
    }

    public static void finishAll() {
        for (Integer key : sInstances.keySet()) {
            finishForDisplay(key.intValue());
        }
    }

    public static void notifyDisplaysUpdated(final List<VdBubbleManager.VdSummary> displays) {
        if (displays == null) return;
        for (int i = 0; i < displays.size(); i++) {
            final VdBubbleManager.VdSummary d = displays.get(i);
            final VdBubbleActivity act = sInstances.get(Integer.valueOf(d.displayId));
            if (act != null) {
                act.runOnUiThread(new Runnable() {
                    @Override
                    public void run() {
                        act.applySummary(d);
                    }
                });
            }
        }
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        detectSystemAppearanceAndLocale(null);
        configureAdaptiveWindow();
        VdHostApp.ensureIpc(this);

        try {
            DisplayMetrics dm = getResources().getDisplayMetrics();
            if (dm != null) {
                if (dm.density > 0f) mDensity = dm.density;
            }
        } catch (Throwable ignored) {
            mDensity = 3.0f;
        }

        parseIntent(getIntent());
        if (mDisplayId > 0) {
            sInstances.put(Integer.valueOf(mDisplayId), this);
        }

        setContentView(buildUi());
        applyThemeAndLocale();
        registerSystemBackInterceptor();
        VdSurfaceProvider.addReadyListener(mBinderReadyListener);

        VdBubbleManager.VdSummary cur = VdBubbleManager.get(this).getDisplay(mDisplayId);
        if (cur != null) {
            applySummary(cur);
        }
    }

    @Override
    public void onConfigurationChanged(Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        // Ignore a delayed keyboard decision for the previous viewport.
        cancelPendingEditableProbe();
        detectSystemAppearanceAndLocale(newConfig);
        configureAdaptiveWindow();
        mInsets.reset();
        mRootView.requestApplyInsets();
        scheduleInset();
        applyThemeAndLocale();
        scheduleViewport();
    }

    private void detectSystemAppearanceAndLocale(Configuration overrideCfg) {
        try {
            Configuration cfg = overrideCfg;
            if (cfg == null) {
                Resources res = getResources();
                if (res != null) cfg = res.getConfiguration();
            }
            if (cfg != null) {
                mIsDark = (cfg.uiMode & Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES;
            }
        } catch (Throwable ignored) {}
        try {
            Locale loc = Locale.getDefault();
            mIsZh = (loc == null || loc.getLanguage() == null
                    || loc.getLanguage().toLowerCase(Locale.US).startsWith("zh"));
        } catch (Throwable ignored) {
            mIsZh = true;
        }
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        int oldId = mDisplayId;
        parseIntent(intent);
        if (oldId > 0 && oldId != mDisplayId) {
            sInstances.remove(Integer.valueOf(oldId), this);
            mLayoutId = null;
            cancelViewport();
            clearInset(oldId);
            hideMainIme(true);
            detachSurfaceSync(oldId);
            sendHumanReleaseAsync(oldId);
        }
        if (mDisplayId > 0) {
            sInstances.put(Integer.valueOf(mDisplayId), this);
            mAppExited = false;
            refreshAppExitedUi();
            VdBubbleManager.VdSummary cur = VdBubbleManager.get(this).getDisplay(mDisplayId);
            if (cur != null) applySummary(cur);
            attachCurrentSurfaceAsync();
        }
    }

    private void parseIntent(Intent intent) {
        if (intent == null) return;
        int did = intent.getIntExtra("display_id", -1);
        if (did <= 0) {
            Uri data = intent.getData();
            if (data != null && "vd".equals(data.getScheme())) {
                String host = data.getHost();
                if (host != null && !host.isEmpty()) {
                    try { did = Integer.parseInt(host); } catch (NumberFormatException ignored) {}
                }
            }
        }
        if (did > 0) mDisplayId = did;
        String lbl = intent.getStringExtra("label");
        if (lbl != null && !lbl.isEmpty()) mLabel = lbl;
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (mDisplayId > 0) {
            sInstances.put(Integer.valueOf(mDisplayId), this);
        }
        mVisible = true;
        mRootView.requestApplyInsets();
        synchronized (mSurfaceLock) {
            mLastAttachedSurface = null;
            mLastAttachedW = 0;
            mLastAttachedH = 0;
        }
        attachCurrentSurfaceAsync();
    }

    @Override
    protected void onPause() {
        mVisible = false;
        cancelViewport();
        clearInset(mDisplayId);
        cancelPendingEditableProbe();
        mMain.removeCallbacks(mAutoHideBar);
        hideMainIme(true);
        if (mDisplayId > 0) {
            sendHumanReleaseAsync(mDisplayId);
        }
        super.onPause();
    }

    @Override
    protected void onStop() {
        mVisible = false;
        cancelViewport();
        clearInset(mDisplayId);
        cancelPendingEditableProbe();
        hideMainIme(true);
        if (mDisplayId > 0) {
            detachSurfaceSync(mDisplayId);
            sendHumanReleaseAsync(mDisplayId);
        }
        super.onStop();
    }

    @Override
    protected void onDestroy() {
        mVisible = false;
        cancelViewport();
        clearInset(mDisplayId);
        cancelPendingEditableProbe();
        unregisterSystemBackInterceptor();
        VdSurfaceProvider.removeReadyListener(mBinderReadyListener);
        mMain.removeCallbacksAndMessages(null);
        if (mDisplayId > 0) {
            detachSurfaceSync(mDisplayId);
            sInstances.remove(Integer.valueOf(mDisplayId), this);
        }
        if (mSurfaceView != null && mSurfaceView.getHolder() != null) {
            mSurfaceView.getHolder().removeCallback(this);
        }
        mSurfaceExec.shutdownNow();
        mInputExec.shutdown();
        mProbeExec.shutdownNow();
        super.onDestroy();
    }

    @Override
    public void surfaceCreated(SurfaceHolder holder) {
        if (holder == null) return;
        synchronized (mSurfaceLock) {
            mLiveSurface = holder.getSurface();
        }
    }

    @Override
    public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
        if (holder == null) return;
        synchronized (mSurfaceLock) {
            mLiveSurface = holder.getSurface();
            mSurfaceW = width;
            mSurfaceH = height;
        }
        attachCurrentSurfaceAsync();
    }

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {
        synchronized (mSurfaceLock) {
            mLiveSurface = null;
            mSurfaceW = 0;
            mSurfaceH = 0;
            mLastAttachedW = 0;
            mLastAttachedH = 0;
            mLastAttachedSurface = null;
            if (mDisplayId > 0 && mAttachToken > 0L) {
                VdSurfaceProvider.detachSurface(mDisplayId, mAttachToken);
                mAttachToken = 0L;
            }
        }
    }

    private void detachSurfaceSync(int displayId) {
        synchronized (mSurfaceLock) {
            mLastAttachedW = 0;
            mLastAttachedH = 0;
            mLastAttachedSurface = null;
            if (displayId > 0 && mAttachToken > 0L) {
                VdSurfaceProvider.detachSurface(displayId, mAttachToken);
                mAttachToken = 0L;
            }
        }
    }

    private void attachCurrentSurfaceAsync() {
        if (!mVisible || mDisplayId <= 0 || mSurfaceExec.isShutdown()) return;
        final int targetId = mDisplayId;
        try {
            mSurfaceExec.execute(new Runnable() {
                @Override
                public void run() {
                    synchronized (mSurfaceLock) {
                        if (!mVisible || mDisplayId != targetId) return;
                        if (mLiveSurface == null || !mLiveSurface.isValid() || mSurfaceW <= 0 || mSurfaceH <= 0) {
                            return;
                        }
                        if (mAttachToken > 0L && mLastAttachedSurface == mLiveSurface
                                && mLastAttachedW == mSurfaceW && mLastAttachedH == mSurfaceH) {
                            return;
                        }
                        if (!VdSurfaceProvider.isBinderReady()) {
                            showPlaceholder(mIsZh ? "正在等待底层直连通道..." : "Waiting for display channel...");
                            return;
                        }
                        long tok = VdSurfaceProvider.nextAttachToken();
                        int[] actual = VdSurfaceProvider.attachSurface(
                                targetId, tok, mLiveSurface);
                        if (actual != null) {
                            mAttachToken = tok;
                            mLastAttachedSurface = mLiveSurface;
                            mLastAttachedW = mSurfaceW;
                            mLastAttachedH = mSurfaceH;
                            runOnUiThread(() -> {
                                if (mVisible && mDisplayId == targetId && mAttachToken == tok && !isDestroyed()) {
                                    setDisplaySize(actual[0], actual[1]);
                                    scheduleViewport();
                                    if (mInsets.bottom() > 0) scheduleInset();
                                }
                            });
                            Log.i(TAG, "Attached SurfaceView vd=#" + targetId + " size=" + actual[0] + "x" + actual[1] + " dpi=" + actual[2]);
                            hidePlaceholder();
                        } else {
                            showPlaceholder((mIsZh ? "正在连接副屏 #" : "Connecting display #") + targetId + "...");
                        }
                    }
                }
            });
        } catch (RejectedExecutionException ignored) {}
    }

    private void configureAdaptiveWindow() {
        try {
            int bg = mIsDark ? DARK_BG : LIGHT_BG;
            Window w = getWindow();
            if (w != null) {
                w.setStatusBarColor(bg);
                w.setNavigationBarColor(bg);
                w.setSoftInputMode(
                        WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE
                                | WindowManager.LayoutParams.SOFT_INPUT_STATE_HIDDEN);
                View decor = w.getDecorView();
                if (decor != null) {
                    decor.setBackgroundColor(bg);
                    WindowInsetsController wic = decor.getWindowInsetsController();
                    if (wic != null) {
                        int mask = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS
                                | WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS;
                        wic.setSystemBarsAppearance(mIsDark ? 0 : mask, mask);
                    }
                }
            }
        } catch (Throwable ignored) {}
    }

    private int dp(int v) {
        return Math.round(v * mDensity);
    }

    private RippleDrawable createCircularRipple(int fillColor, int strokeColor, int rippleColor) {
        GradientDrawable content = new GradientDrawable();
        content.setShape(GradientDrawable.OVAL);
        content.setColor(fillColor);
        if (strokeColor != 0) {
            content.setStroke(dp(1), strokeColor);
        }
        GradientDrawable mask = new GradientDrawable();
        mask.setShape(GradientDrawable.OVAL);
        mask.setColor(0xFFFFFFFF);
        return new RippleDrawable(ColorStateList.valueOf(rippleColor), content, mask);
    }

    private ImageView createCircularIconButton(int sizeDp, int padDp, VectorIconDrawable icon,
                                               View.OnClickListener listener) {
        ImageView iv = new ImageView(this);
        iv.setScaleType(ImageView.ScaleType.FIT_CENTER);
        iv.setImageDrawable(icon);
        int pad = dp(padDp);
        iv.setPadding(pad, pad, pad, pad);
        iv.setClickable(true);
        iv.setOnClickListener(listener);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(dp(sizeDp), dp(sizeDp));
        lp.setMargins(dp(3), 0, dp(3), 0);
        iv.setLayoutParams(lp);
        return iv;
    }

    private View buildUi() {
        mRootView = new FrameLayout(this);
        mRootView.setBackgroundColor(mIsDark ? DARK_BG : LIGHT_BG);

        // 0. Invisible 1x1px focusable main-screen IME proxy (hosts Display 0 real keyboard cleanly)
        mImeProxyView = new ImeProxyView(this);
        mRootView.addView(mImeProxyView, new FrameLayout.LayoutParams(1, 1, Gravity.TOP));

        // Like a native Bubble task, keep the host bounds independent of the
        // keyboard. The keyboard can slide over the last confirmed frame.
        mSurfaceContainer = new FrameLayout(this) {
            @Override protected void onSizeChanged(int w, int h, int oldW, int oldH) {
                super.onSizeChanged(w, h, oldW, oldH);
                scheduleViewport();
                if (mInsets.bottom() > 0) scheduleInset();
            }
        };
        mSurfaceContainer.setBackgroundColor(mIsDark ? DARK_BG : LIGHT_BG);
        // Fit only against the full host. Applying IME padding here would zoom
        // out the entire app before the guest has a chance to lay out again.
        mSurfaceView = new SurfaceView(this) {
            @Override protected void onMeasure(int widthSpec, int heightSpec) {
                int w = MeasureSpec.getSize(widthSpec);
                int h = MeasureSpec.getSize(heightSpec);
                double scale = Math.min((double) w / mVdWidth, (double) h / mVdHeight);
                setMeasuredDimension((int) Math.round(mVdWidth * scale),
                        (int) Math.round(mVdHeight * scale));
            }
        };
        mSurfaceView.getHolder().setFixedSize(mVdWidth, mVdHeight);
        mSurfaceView.getHolder().addCallback(this);
        mSurfaceView.setOnTouchListener(new View.OnTouchListener() {
            @Override
            public boolean onTouch(View v, MotionEvent event) {
                return handleViewportTouch(v, event);
            }
        });
        mSurfaceContainer.addView(mSurfaceView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT,
                Gravity.TOP | Gravity.CENTER_HORIZONTAL));
        mRootView.addView(mSurfaceContainer, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        mRootView.setOnApplyWindowInsetsListener((v, insets) -> {
            boolean visible = insets.isVisible(WindowInsets.Type.ime());
            int bottom = visible ? insets.getInsets(WindowInsets.Type.ime()).bottom : 0;
            if (visible != mImeVisible) {
                mImeVisible = visible;
                registerSystemBackInterceptor();
            }
            int nav = 0;
            int bars = WindowInsets.Type.navigationBars();
            if (bottom > 0 && mInsets.bottom() == 0) {
                WindowManager wm = (WindowManager) getSystemService(WINDOW_SERVICE);
                WindowInsets screen = wm.getMaximumWindowMetrics().getWindowInsets();
                nav = screen.getInsetsIgnoringVisibility(bars).bottom;
            }
            if (mInsets.update(bottom, nav, insets.getInsetsIgnoringVisibility(bars).bottom)) {
                scheduleInset();
            }
            return insets;
        });

        mPlaceholderText = new TextView(this);
        mPlaceholderText.setText((mIsZh ? "正在连接副屏 #" : "Connecting display #") + mDisplayId + "...");
        mPlaceholderText.setTextSize(13f);
        mPlaceholderText.setGravity(Gravity.CENTER);
        mRootView.addView(mPlaceholderText, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT, Gravity.CENTER));

        // 1b. Adaptive Day/Night Material 3 Expressive App-Exited recovery card (circular pure-icon buttons!)
        mAppExitedOverlay = new LinearLayout(this);
        mAppExitedOverlay.setOrientation(LinearLayout.VERTICAL);
        mAppExitedOverlay.setGravity(Gravity.CENTER);
        mAppExitedOverlay.setClickable(true);
        mAppExitedOverlay.setPadding(dp(24), dp(24), dp(24), dp(24));
        mAppExitedOverlay.setVisibility(View.GONE);

        mAppExitedCard = new LinearLayout(this);
        mAppExitedCard.setOrientation(LinearLayout.VERTICAL);
        mAppExitedCard.setGravity(Gravity.CENTER_HORIZONTAL);
        mAppExitedCard.setPadding(dp(26), dp(24), dp(26), dp(24));
        mAppExitedCard.setElevation(dp(10));

        mExitedTitle = new TextView(this);
        mExitedTitle.setTextSize(16f);
        mExitedTitle.setGravity(Gravity.CENTER);
        mAppExitedCard.addView(mExitedTitle);

        mExitedSub = new TextView(this);
        mExitedSub.setTextSize(12.5f);
        mExitedSub.setGravity(Gravity.CENTER);
        LinearLayout.LayoutParams subLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        subLp.setMargins(0, dp(6), 0, dp(20));
        mAppExitedCard.addView(mExitedSub, subLp);

        LinearLayout exitedActions = new LinearLayout(this);
        exitedActions.setOrientation(LinearLayout.HORIZONTAL);
        exitedActions.setGravity(Gravity.CENTER);

        mRelaunchDrawable = new VectorIconDrawable(ICON_RELAUNCH, 0xFFFFFFFF);
        mBtnRelaunch = createCircularIconButton(52, 13, mRelaunchDrawable, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                VdHostApp.ensureIpc(VdBubbleActivity.this).relaunchVdAppAsync(mDisplayId);
            }
        });
        ((LinearLayout.LayoutParams) mBtnRelaunch.getLayoutParams()).setMargins(dp(8), 0, dp(8), 0);
        exitedActions.addView(mBtnRelaunch);

        mCloseVdDrawable = new VectorIconDrawable(ICON_CLOSE, 0xFF334155);
        mBtnCloseVd = createCircularIconButton(52, 14, mCloseVdDrawable, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                int did = mDisplayId;
                if (did > 0) {
                    VdHostApp.ensureIpc(VdBubbleActivity.this).destroyVdAsync(did, true);
                }
                try { finishAndRemoveTask(); } catch (Throwable ignored) {}
            }
        });
        ((LinearLayout.LayoutParams) mBtnCloseVd.getLayoutParams()).setMargins(dp(8), 0, dp(8), 0);
        exitedActions.addView(mBtnCloseVd);

        mAppExitedCard.addView(exitedActions, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        mAppExitedOverlay.addView(mAppExitedCard, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        mRootView.addView(mAppExitedOverlay, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        // 2. Minimal icon-first Material Lock chip (shown ONLY when human_locked == true & pill hidden)
        mLockBadge = new LinearLayout(this);
        mLockBadge.setOrientation(LinearLayout.HORIZONTAL);
        mLockBadge.setGravity(Gravity.CENTER_VERTICAL);
        mLockBadge.setPadding(dp(10), dp(5), dp(11), dp(5));
        mLockBadge.setElevation(dp(4));
        mLockBadge.setVisibility(View.GONE);
        mLockBadge.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                showControlBar();
            }
        });

        mLockBadgeIcon = new VectorIconDrawable(ICON_LOCK, 0xFFFBBF24);
        ImageView badgeIv = new ImageView(this);
        badgeIv.setScaleType(ImageView.ScaleType.FIT_CENTER);
        badgeIv.setImageDrawable(mLockBadgeIcon);
        LinearLayout.LayoutParams bIconLp = new LinearLayout.LayoutParams(dp(14), dp(14));
        bIconLp.setMargins(0, 0, dp(5), 0);
        mLockBadge.addView(badgeIv, bIconLp);

        mLockBadgeText = new TextView(this);
        mLockBadgeText.setTextSize(11f);
        mLockBadgeText.setSingleLine(true);
        mLockBadge.addView(mLockBadgeText);

        FrameLayout.LayoutParams badgeLp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.TOP | Gravity.CENTER_HORIZONTAL);
        badgeLp.setMargins(0, dp(10), 0, 0);
        mRootView.addView(mLockBadge, badgeLp);

        // 3. Google Material 3 Expressive floating PURE-ICON pill (ZERO text labels; double-tap top 44dp strip)
        mControlBar = new LinearLayout(this);
        mControlBar.setOrientation(LinearLayout.HORIZONTAL);
        mControlBar.setGravity(Gravity.CENTER_VERTICAL);
        mControlBar.setPadding(dp(6), dp(5), dp(6), dp(5));
        mControlBar.setElevation(dp(8));
        mControlBar.setVisibility(View.GONE);

        mPipDrawable = new VectorIconDrawable(ICON_PIP, 0xFF1E293B);
        mBtnPip = createCircularIconButton(42, 10, mPipDrawable, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                hideControlBar();
                hideMainIme(true);
                handoffToPip();
            }
        });
        mControlBar.addView(mBtnPip);

        mDesktopDrawable = new VectorIconDrawable(ICON_DESKTOP, 0xFF1E293B);
        mBtnDesktop = createCircularIconButton(42, 10, mDesktopDrawable, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                hideControlBar();
                VdHostApp.ensureIpc(VdBubbleActivity.this).openDesktopPreviewAsync(mDisplayId);
            }
        });
        mControlBar.addView(mBtnDesktop);

        mLockDrawable = new VectorIconDrawable(ICON_UNLOCK, 0xFF1E293B);
        mBtnLock = createCircularIconButton(42, 10, mLockDrawable, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                resetAutoHideBar();
                toggleHumanLock();
            }
        });
        mControlBar.addView(mBtnLock);

        FrameLayout.LayoutParams barLp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.TOP | Gravity.CENTER_HORIZONTAL);
        barLp.setMargins(dp(12), dp(10), dp(12), 0);
        mRootView.addView(mControlBar, barLp);

        return mRootView;
    }

    private void applyThemeAndLocale() {
        int bg = mIsDark ? DARK_BG : LIGHT_BG;
        int pillBg = mIsDark ? 0xEE182235 : 0xF5FFFFFF;
        int pillStroke = mIsDark ? 0x3894A3B8 : 0x261A73E8;
        int iconColor = mIsDark ? 0xFFF1F5F9 : 0xFF1E293B;
        int rippleColor = mIsDark ? 0x338AB4F8 : 0x241A73E8;
        int btnSubtleFill = mIsDark ? 0x1AFFFFFF : 0x0A0F172A;

        int overlayScrim = mIsDark ? 0xEB0E1422 : 0xEBF6F9FF;
        int cardBg = mIsDark ? 0xFF172033 : 0xFFFFFFFF;
        int cardStroke = mIsDark ? 0x3094A3B8 : 0x221A73E8;
        int textMain = mIsDark ? 0xFFF1F5F9 : 0xFF111827;
        int textMuted = mIsDark ? 0xFF94A3B8 : 0xFF5C6C84;
        int relaunchFill = mIsDark ? 0xFF8AB4F8 : 0xFF1A73E8;
        int relaunchIcon = mIsDark ? 0xFF071933 : 0xFFFFFFFF;
        int closeFill = mIsDark ? 0xFF253452 : 0xFFEDF2F7;
        int closeIcon = mIsDark ? 0xFFE2E8F0 : 0xFF334155;

        if (mRootView != null) mRootView.setBackgroundColor(bg);
        if (mSurfaceContainer != null) mSurfaceContainer.setBackgroundColor(bg);
        if (mPlaceholderText != null) {
            mPlaceholderText.setBackgroundColor(bg);
            mPlaceholderText.setTextColor(textMuted);
        }

        if (mControlBar != null) {
            GradientDrawable barBg = new GradientDrawable();
            barBg.setColor(pillBg);
            barBg.setCornerRadius(dp(28));
            barBg.setStroke(dp(1), pillStroke);
            mControlBar.setBackground(barBg);
        }
        if (mPipDrawable != null) mPipDrawable.setColor(iconColor);
        if (mDesktopDrawable != null) mDesktopDrawable.setColor(iconColor);
        if (mBtnPip != null) {
            mBtnPip.setBackground(createCircularRipple(btnSubtleFill, 0, rippleColor));
            mBtnPip.setContentDescription(mIsZh ? "画中画" : "Picture-in-Picture");
        }
        if (mBtnDesktop != null) {
            mBtnDesktop.setBackground(createCircularRipple(btnSubtleFill, 0, rippleColor));
            mBtnDesktop.setContentDescription(mIsZh ? "桌面投屏" : "Desktop Preview");
        }

        if (mAppExitedOverlay != null) {
            mAppExitedOverlay.setBackgroundColor(overlayScrim);
        }
        if (mAppExitedCard != null) {
            GradientDrawable cBg = new GradientDrawable();
            cBg.setColor(cardBg);
            cBg.setCornerRadius(dp(28));
            cBg.setStroke(dp(1), cardStroke);
            mAppExitedCard.setBackground(cBg);
        }
        if (mExitedTitle != null) {
            mExitedTitle.setTextColor(textMain);
            mExitedTitle.setText(mIsZh ? "应用已退出" : "App closed");
        }
        if (mExitedSub != null) {
            mExitedSub.setTextColor(textMuted);
            mExitedSub.setText(mIsZh ? "虚拟副屏无系统桌面" : "No launcher on virtual display");
        }
        if (mRelaunchDrawable != null) mRelaunchDrawable.setColor(relaunchIcon);
        if (mBtnRelaunch != null) {
            mBtnRelaunch.setBackground(createCircularRipple(relaunchFill, 0, 0x33FFFFFF));
            mBtnRelaunch.setContentDescription(mIsZh ? "重新打开" : "Relaunch");
        }
        if (mCloseVdDrawable != null) mCloseVdDrawable.setColor(closeIcon);
        if (mBtnCloseVd != null) {
            mBtnCloseVd.setBackground(createCircularRipple(closeFill, cardStroke, rippleColor));
            mBtnCloseVd.setContentDescription(mIsZh ? "关闭副屏" : "Close display");
        }

        refreshLockUi();
    }

    private void cancelViewport() {
        mViewportGeneration++;
        mMain.removeCallbacks(mViewportChanged);
    }

    private void scheduleViewport() {
        cancelViewport();
        if (mVisible) mMain.postDelayed(mViewportChanged, 180L);
    }

    // The physical keyboard occludes the host. Pass that overlap to the
    // guest task without resizing the Surface, display or desktop stream.
    private void scheduleInset() {
        mMain.removeCallbacks(mInsetChanged);
        if (mVisible) mMain.post(mInsetChanged);
    }

    private void requestInset() {
        if (!mVisible || isDestroyed()) return;
        int bottom = mInsets.bottomFor(mVdHeight, mSurfaceContainer.getHeight());
        long token = mAttachToken;
        if (token <= 0 || (token == mInsetToken && bottom == mInsetBottom)) return;
        if (bottom == 0 && token != mInsetToken) return;
        sendInset(mDisplayId, token, bottom);
    }

    private void clearInset(int did) {
        mMain.removeCallbacks(mInsetChanged);
        mInsets.reset();
        if (mInsetBottom != 0) sendInset(did, mInsetToken, 0);
    }

    private void sendInset(int did, long token, int bottom) {
        mInsetToken = token;
        mInsetBottom = bottom;
        int width = mVdWidth;
        int height = mVdHeight;
        submitInput(() -> {
            if (bottom > 0 && (!mVisible || did != mDisplayId || token != mAttachToken
                    || width != mVdWidth || height != mVdHeight)) return;
            String payload = "{\"display_id\":" + did + ",\"attach_token\":" + token
                    + ",\"width\":" + width + ",\"height\":" + height + ",\"ime_bottom\":" + bottom + "}";
            VdHostApp.ensureIpc(this).callUiRpc("vd_resize", payload, 2500L);
        });
    }

    private void requestViewport() {
        final int did = mDisplayId;
        if (!mVisible || did <= 0 || isDestroyed()) return;
        final long generation = mViewportGeneration;
        final int w = mSurfaceContainer.getWidth();
        final int h = mSurfaceContainer.getHeight();
        if (w < 240 || h < 240 || ((w & ~1) == mVdWidth && (h & ~1) == mVdHeight)) return;
        final long token;
        synchronized (mSurfaceLock) {
            if (mAttachToken <= 0L || mLiveSurface == null || !mLiveSurface.isValid()) return;
            token = mAttachToken;
        }
        // Keep local input ordered with this request, then let the daemon
        // arbitrate against the viewer, Agent and display lifecycle.
        submitInput(() -> {
            if (!mVisible || generation != mViewportGeneration
                    || did != mDisplayId || token != mAttachToken) return;
            String payload = "{\"display_id\":" + did + ",\"attach_token\":" + token
                    + ",\"width\":" + w + ",\"height\":" + h + "}";
            VdHostApp.ensureIpc(this).sendUiRpcFireAndForget("vd_resize", payload);
        });
    }

    private void setDisplaySize(int width, int height) {
        if (width <= 0 || height <= 0 || (width == mVdWidth && height == mVdHeight)) return;
        mSwallowGesture = true;
        mVdWidth = width;
        mVdHeight = height;
        mSurfaceView.getHolder().setFixedSize(width, height);
        mSurfaceView.requestLayout();
        mInsetToken = 0;
        if (mInsets.bottom() > 0) scheduleInset();
        scheduleViewport();
    }

    private void applySummary(VdBubbleManager.VdSummary d) {
        if (d == null || d.displayId != mDisplayId) return;
        mLabel = d.displayLabel();
        if (mLayoutId != null && !mLayoutId.equals(d.layoutId)) mSwallowGesture = true;
        mLayoutId = d.layoutId;
        setDisplaySize(d.width, d.height);
        mHumanLocked = d.humanLocked;
        mAppExited = d.appExited;
        refreshLockUi();
        refreshAppExitedUi();
    }

    private void refreshAppExitedUi() {
        if (mAppExitedOverlay != null) {
            if (mAppExited) {
                mAppExitedOverlay.setVisibility(View.VISIBLE);
                hideMainIme(true);
            } else {
                mAppExitedOverlay.setVisibility(View.GONE);
            }
        }
    }

    private void refreshLockUi() {
        int rippleColor = mIsDark ? 0x338AB4F8 : 0x241A73E8;
        int lockFill = mHumanLocked
                ? (mIsDark ? 0xFF451A03 : 0xFFFEF3C7)
                : (mIsDark ? 0x1AFFFFFF : 0x0A0F172A);
        int lockStroke = mHumanLocked ? (mIsDark ? 0x88FBBF24 : 0x66D97706) : 0;
        int lockIconColor = mHumanLocked
                ? (mIsDark ? 0xFFFBBF24 : 0xFFB45309)
                : (mIsDark ? 0xFFF1F5F9 : 0xFF1E293B);

        if (mLockDrawable != null) {
            mLockDrawable.setIconType(mHumanLocked ? ICON_LOCK : ICON_UNLOCK);
            mLockDrawable.setColor(lockIconColor);
        }
        if (mBtnLock != null) {
            mBtnLock.setBackground(createCircularRipple(lockFill, lockStroke, rippleColor));
            mBtnLock.setContentDescription(mHumanLocked
                    ? (mIsZh ? "解锁副屏" : "Unlock display")
                    : (mIsZh ? "锁定接管" : "Lock for manual control"));
        }

        if (mLockBadge != null) {
            int badgeBgCol = mIsDark ? 0xDD451A03 : 0xEEFFFBEB;
            int badgeStrokeCol = mIsDark ? 0x88FBBF24 : 0x88F59E0B;
            int badgeFgCol = mIsDark ? 0xFFFDE68A : 0xFF92400E;
            GradientDrawable badgeBg = new GradientDrawable();
            badgeBg.setColor(badgeBgCol);
            badgeBg.setCornerRadius(dp(18));
            badgeBg.setStroke(dp(1), badgeStrokeCol);
            mLockBadge.setBackground(badgeBg);
            if (mLockBadgeIcon != null) mLockBadgeIcon.setColor(badgeFgCol);
            if (mLockBadgeText != null) {
                mLockBadgeText.setTextColor(badgeFgCol);
                mLockBadgeText.setText(mIsZh ? "已锁定" : "Locked");
            }
            boolean show = mHumanLocked && (mControlBar == null || mControlBar.getVisibility() != View.VISIBLE);
            mLockBadge.setVisibility(show ? View.VISIBLE : View.GONE);
        }
    }

    private void showControlBar() {
        if (mControlBar != null) {
            mControlBar.setVisibility(View.VISIBLE);
        }
        if (mLockBadge != null) {
            mLockBadge.setVisibility(View.GONE);
        }
        resetAutoHideBar();
    }

    private void hideControlBar() {
        mMain.removeCallbacks(mAutoHideBar);
        if (mControlBar != null) {
            mControlBar.setVisibility(View.GONE);
        }
        refreshLockUi();
    }

    private void resetAutoHideBar() {
        mMain.removeCallbacks(mAutoHideBar);
        mMain.postDelayed(mAutoHideBar, BAR_AUTO_HIDE_MS);
    }

    private void showMainIme() {
        if (mImeProxyView == null || !mVisible) return;
        mImeProxyView.requestFocus();
        try {
            InputMethodManager imm = (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
            if (imm != null) {
                imm.showSoftInput(mImeProxyView, 0);
            }
        } catch (Throwable ignored) {}
    }

    private void hideMainIme(boolean discardComposing) {
        if (mImeProxyView == null) return;
        if (discardComposing) {
            mImeProxyView.discardComposing();
        }
        try {
            InputMethodManager imm = (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
            if (imm != null && mImeProxyView.getWindowToken() != null) {
                imm.hideSoftInputFromWindow(mImeProxyView.getWindowToken(), 0);
            }
        } catch (Throwable ignored) {}
    }

    private void cancelPendingEditableProbe() {
        mProbeSeq.incrementAndGet();
        mMain.removeCallbacks(mPendingEditableProbe);
        mMain.removeCallbacks(mPendingEditableRetry);
    }

    private void scheduleEditableProbe() {
        mProbeSeq.incrementAndGet();
        mMain.removeCallbacks(mPendingEditableProbe);
        mMain.removeCallbacks(mPendingEditableRetry);
        mMain.postDelayed(mPendingEditableProbe, EDITABLE_PROBE_DELAY_MS);
    }

    private void runEditableProbeAsync(final boolean allowRetry) {
        final int targetId = mDisplayId;
        final long seq = mProbeSeq.get();
        if (!mVisible || targetId <= 0 || mProbeExec.isShutdown()) return;
        try {
            mProbeExec.execute(new Runnable() {
                @Override
                public void run() {
                    if (!mVisible || mDisplayId != targetId || mProbeSeq.get() != seq) return;
                    final boolean editable = VdSurfaceProvider.isFocusedEditable(targetId);
                    if (!mVisible || mDisplayId != targetId || mProbeSeq.get() != seq) return;
                    runOnUiThread(new Runnable() {
                        @Override
                        public void run() {
                            if (!mVisible || mDisplayId != targetId || mProbeSeq.get() != seq) return;
                            if (editable) {
                                Log.i(TAG, "Auto-showing main-screen IME for editable focus on vd=#" + targetId);
                                showMainIme();
                            } else if (mImeVisible) {
                                Log.i(TAG, "Auto-hiding main-screen IME (non-editable focus on vd=#" + targetId + ")");
                                hideMainIme(true);
                            } else if (allowRetry) {
                                // One follow-up check catches Activity-launching search bars (e.g. Bilibili/Taobao)
                                mMain.postDelayed(mPendingEditableRetry, EDITABLE_PROBE_RETRY_MS);
                            }
                        }
                    });
                }
            });
        } catch (RejectedExecutionException ignored) {}
    }

    private boolean handleViewportTouch(View v, MotionEvent ev) {
        if (mDisplayId <= 0) return true;
        int action = ev.getActionMasked();
        float vx = ev.getX();
        float vy = ev.getY();
        int topStripPx = dp(44);
        float tapSlop = dp(24);
        float editableTapSlop = dp(12);
        long now = SystemClock.uptimeMillis();

        if (action == MotionEvent.ACTION_DOWN) {
            cancelPendingEditableProbe();
            if (mControlBar != null && mControlBar.getVisibility() == View.VISIBLE && vy > dp(64)) {
                hideControlBar();
            }
            mDownTimeMs = now;
            mDownX = vx;
            mDownY = vy;
            mDownInTopStrip = (vy <= topStripPx);
            mSwallowGesture = false;

            // Detect second tap in top 44dp strip within 350ms -> toggle slide-down pill cleanly!
            if (mDownInTopStrip && (now - mLastTopTapUpMs) <= DOUBLE_TAP_WINDOW_MS) {
                float dx = vx - mLastTopTapX;
                float dy = vy - mLastTopTapY;
                if ((dx * dx + dy * dy) <= (dp(48) * dp(48))) {
                    mSwallowGesture = true;
                    mLastTopTapUpMs = 0L;
                    if (mControlBar != null && mControlBar.getVisibility() == View.VISIBLE) {
                        hideControlBar();
                    } else {
                        showControlBar();
                    }
                    return true;
                }
            }

            float[] mapped = mapViewToVd(v, vx, vy);
            if (mapped == null) {
                mSwallowGesture = true;
                return true;
            }
            sendTouchAsync(MotionEvent.ACTION_DOWN, mapped[0], mapped[1]);
            return true;
        }

        if (mSwallowGesture) {
            if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
                mSwallowGesture = false;
            }
            return true;
        }

        if (action == MotionEvent.ACTION_MOVE) {
            if (now - mLastMoveSentMs >= MOVE_MIN_INTERVAL_MS) {
                mLastMoveSentMs = now;
                float[] mapped = mapViewToVd(v, vx, vy);
                if (mapped != null) {
                    sendTouchAsync(MotionEvent.ACTION_MOVE, mapped[0], mapped[1]);
                }
            }
            return true;
        }

        if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
            float dx = vx - mDownX;
            float dy = vy - mDownY;
            float distSq = dx * dx + dy * dy;
            long dur = now - mDownTimeMs;

            if (action == MotionEvent.ACTION_UP && mDownInTopStrip && dur < 300L && distSq <= (tapSlop * tapSlop)) {
                mLastTopTapUpMs = now;
                mLastTopTapX = vx;
                mLastTopTapY = vy;
            }
            float[] mapped = mapViewToVd(v, vx, vy);
            if (mapped != null) {
                sendTouchAsync(
                        action == MotionEvent.ACTION_UP ? MotionEvent.ACTION_UP : MotionEvent.ACTION_CANCEL,
                        mapped[0],
                        mapped[1]
                );
            }
            // Auto-detect focused EditText ONLY after short single taps (never on scroll/drag!)
            if (action == MotionEvent.ACTION_UP && dur < 350L && distSq <= (editableTapSlop * editableTapSlop)) {
                scheduleEditableProbe();
            }
            return true;
        }
        return true;
    }

    /** Only the fitted SurfaceView receives touches. Its margins are outside the input target. */
    private float[] mapViewToVd(View v, float vx, float vy) {
        int vw = v.getWidth();
        int vh = v.getHeight();
        int vdW = mVdWidth;
        int vdH = mVdHeight;
        if (vw <= 0 || vh <= 0 || vdW <= 0 || vdH <= 0) return null;

        float x = (vdW == vw) ? vx : (vx * vdW / (float) vw);
        float y = (vdH == vh) ? vy : (vy * vdH / (float) vh);
        if (x < 0f) x = 0f;
        if (y < 0f) y = 0f;
        if (x > vdW - 1f) x = vdW - 1f;
        if (y > vdH - 1f) y = vdH - 1f;
        return new float[] { x, y };
    }

    private void submitInput(Runnable task) {
        if (mInputExec.isShutdown()) return;
        try {
            mInputExec.execute(task);
        } catch (RejectedExecutionException ignored) {}
    }

    // Frame attachment remains Binder-only. Input goes through the same daemon
    // turn as desktop and Agent writes, before Android sees the first DOWN.
    private void sendInput(String event) {
        final int did = mDisplayId;
        if (did <= 0) return;
        final VdIpcServer peer = VdHostApp.ensureIpc(this);
        final String layout = mLayoutId;
        final String payload = "{\"display_id\":" + did
                + (layout == null ? "" : ",\"layout_id\":" + MiniJson.quote(layout))
                + ",\"event\":" + event + "}";
        submitInput(() -> peer.sendUiRpcFireAndForget("vd_input", payload));
    }

    private void sendTouchAsync(int action, float x, float y) {
        String phase;
        switch (action) {
            case MotionEvent.ACTION_DOWN: phase = "down"; break;
            case MotionEvent.ACTION_MOVE: phase = "move"; break;
            case MotionEvent.ACTION_UP: phase = "up"; break;
            case MotionEvent.ACTION_CANCEL: phase = "cancel"; break;
            default: return;
        }
        sendInput("{\"kind\":\"touch\",\"action\":\"" + phase + "\",\"x\":" + x + ",\"y\":" + y + "}");
    }

    private void sendKeyAsync(int keycode) {
        if (keycode > 0) sendInput("{\"kind\":\"key\",\"keycode\":" + keycode + "}");
    }

    private void sendCommitTextAsync(String text) {
        if (text != null && !text.isEmpty()) {
            sendInput("{\"kind\":\"text_paste\",\"text\":" + MiniJson.quote(text) + "}");
        }
    }

    private void sendHumanReleaseAsync(final int did) {
        if (did <= 0) return;
        final VdIpcServer peer = VdHostApp.ensureIpc(this);
        submitInput(() -> peer.sendUiRpcFireAndForget("vd_human_release", "{\"display_id\":" + did + "}"));
    }

    private void toggleHumanLock() {
        final int did = mDisplayId;
        if (did <= 0) return;
        final boolean targetLocked = !mHumanLocked;
        submitInput(new Runnable() {
            @Override
            public void run() {
                String payload = "{\"display_id\":" + did + ",\"locked\":" + targetLocked + "}";
                String respJson = VdHostApp.ensureIpc(VdBubbleActivity.this).callUiRpc("set_vd_human_lock", payload, 3000L);
                try {
                    Map<String, Object> resp = MiniJson.parseObject(respJson);
                    if (MiniJson.getBool(resp, "ok", false) && mDisplayId == did) {
                        mHumanLocked = targetLocked;
                        runOnUiThread(new Runnable() {
                            @Override
                            public void run() {
                                if (mDisplayId == did) refreshLockUi();
                            }
                        });
                    }
                } catch (Throwable ignored) {}
            }
        });
    }

    private void registerSystemBackInterceptor() {
        unregisterSystemBackInterceptor();
        try {
            OnBackInvokedDispatcher disp = getOnBackInvokedDispatcher();
            if (disp != null) {
                mBackCallback = new OnBackInvokedCallback() {
                    @Override
                    public void onBackInvoked() {
                        handleSystemBack();
                    }
                };
                disp.registerOnBackInvokedCallback(mImeVisible
                        ? OnBackInvokedDispatcher.PRIORITY_OVERLAY
                        : OnBackInvokedDispatcher.PRIORITY_DEFAULT, mBackCallback);
            }
        } catch (Throwable ignored) {}
    }

    private void unregisterSystemBackInterceptor() {
        try {
            if (mBackCallback != null) {
                OnBackInvokedDispatcher disp = getOnBackInvokedDispatcher();
                if (disp != null) {
                    disp.unregisterOnBackInvokedCallback(mBackCallback);
                }
                mBackCallback = null;
            }
        } catch (Throwable ignored) {}
    }

    @Override
    public void onBackPressed() {
        handleSystemBack();
    }

    private void handleSystemBack() {
        if (mImeVisible) {
            hideMainIme(true);
            return;
        }
        if (mControlBar != null && mControlBar.getVisibility() == View.VISIBLE) {
            hideControlBar();
            return;
        }
        if (mDisplayId > 0) {
            Log.i(TAG, "System Back intercepted -> daemon KEYCODE_BACK to vd=#" + mDisplayId);
            sendKeyAsync(KeyEvent.KEYCODE_BACK);
        }
    }

    private void handoffToPip() {
        final int did = mDisplayId;
        if (did <= 0) return;
        sendHumanReleaseAsync(did);
        // Never call finishAndRemoveTask() here: finishing an embedded Bubble TaskView activity
        // removes the Bubble from SystemUI's stack. VdPipActivity attaches with a newer monotonic
        // attachToken so our subsequent surfaceDestroyed/onStop detach is ignored cleanly.
        VdPipActivity.openOrSwap(this, did, mLabel);
    }

    private void hidePlaceholder() {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (mPlaceholderText != null) {
                    mPlaceholderText.setVisibility(View.GONE);
                }
            }
        });
    }

    private void showPlaceholder(final String msg) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (mPlaceholderText != null) {
                    mPlaceholderText.setText(msg);
                    mPlaceholderText.setVisibility(View.VISIBLE);
                }
            }
        });
    }

    /**
     * Invisible 1x1px focusable View that hosts Display 0's real native IME (Gboard / Chinese
     * Pinyin / Sogou / WeChat IME) and streams committed text & control keys to the VirtualDisplay
     * via the daemon without moving focus to the physical display.
     */
    private final class ImeProxyView extends View {
        private ProxyInputConnection mConnection;

        ImeProxyView(Context context) {
            super(context);
            setFocusable(true);
            setFocusableInTouchMode(true);
        }

        @Override
        public boolean onCheckIsTextEditor() {
            return true;
        }

        @Override
        public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
            outAttrs.inputType = InputType.TYPE_CLASS_TEXT;
            outAttrs.imeOptions = EditorInfo.IME_ACTION_SEARCH
                    | EditorInfo.IME_FLAG_NO_EXTRACT_UI
                    | EditorInfo.IME_FLAG_NO_FULLSCREEN;
            if (mConnection == null) {
                mConnection = new ProxyInputConnection(this);
            }
            return mConnection;
        }

        void discardComposing() {
            if (mConnection != null) {
                mConnection.discardComposing();
            }
        }
    }

    private final class ProxyInputConnection extends BaseInputConnection {
        private boolean mInCommitText = false;
        private boolean mDiscardingComposing = false;
        private boolean mInDeleteCodePoints = false;

        ProxyInputConnection(View targetView) {
            super(targetView, true);
        }

        private boolean hasComposingSpan() {
            Editable ed = getEditable();
            if (ed == null) return false;
            int cs = getComposingSpanStart(ed);
            int ce = getComposingSpanEnd(ed);
            return cs >= 0 && ce > cs && ce <= ed.length();
        }

        private void trimLocalBufferIfIdle() {
            Editable ed = getEditable();
            if (ed == null || hasComposingSpan()) return;
            int len = ed.length();
            if (len > 64) {
                ed.delete(0, len - 32);
            }
        }

        void discardComposing() {
            mDiscardingComposing = true;
            try {
                Editable ed = getEditable();
                if (ed != null) {
                    removeComposingSpans(ed);
                    ed.clear();
                }
            } finally {
                mDiscardingComposing = false;
            }
        }

        @Override
        public boolean setComposingText(CharSequence text, int newCursorPosition) {
            // Keep Pinyin / English composing strictly local in Display 0 IME candidate bar
            return super.setComposingText(text, newCursorPosition);
        }

        @Override
        public boolean commitText(CharSequence text, int newCursorPosition) {
            mInCommitText = true;
            try {
                boolean ok = super.commitText(text, newCursorPosition);
                if (text != null && text.length() > 0) {
                    sendCommitTextAsync(text.toString());
                }
                trimLocalBufferIfIdle();
                return ok;
            } finally {
                mInCommitText = false;
            }
        }

        @Override
        public boolean finishComposingText() {
            String pending = null;
            if (!mInCommitText && !mDiscardingComposing) {
                Editable ed = getEditable();
                if (ed != null) {
                    int cs = getComposingSpanStart(ed);
                    int ce = getComposingSpanEnd(ed);
                    if (cs >= 0 && ce > cs && ce <= ed.length()) {
                        pending = ed.subSequence(cs, ce).toString();
                    }
                }
            }
            boolean ok = super.finishComposingText();
            if (pending != null && !pending.isEmpty()) {
                sendCommitTextAsync(pending);
            }
            trimLocalBufferIfIdle();
            return ok;
        }

        @Override
        public boolean deleteSurroundingText(int beforeLength, int afterLength) {
            if (mInDeleteCodePoints) {
                return super.deleteSurroundingText(beforeLength, afterLength);
            }
            boolean hadComposing = hasComposingSpan();
            boolean ok = super.deleteSurroundingText(beforeLength, afterLength);
            if (!hadComposing && beforeLength > 0) {
                int count = Math.min(beforeLength, 16);
                for (int i = 0; i < count; i++) {
                    sendKeyAsync(KeyEvent.KEYCODE_DEL);
                }
            }
            return ok;
        }

        @Override
        public boolean deleteSurroundingTextInCodePoints(int beforeLength, int afterLength) {
            boolean hadComposing = hasComposingSpan();
            mInDeleteCodePoints = true;
            boolean ok;
            try {
                ok = super.deleteSurroundingTextInCodePoints(beforeLength, afterLength);
            } finally {
                mInDeleteCodePoints = false;
            }
            if (!hadComposing && beforeLength > 0) {
                int count = Math.min(beforeLength, 16);
                for (int i = 0; i < count; i++) {
                    sendKeyAsync(KeyEvent.KEYCODE_DEL);
                }
            }
            return ok;
        }

        @Override
        public boolean sendKeyEvent(KeyEvent event) {
            if (event != null) {
                int action = event.getAction();
                int kc = event.getKeyCode();
                if (action == KeyEvent.ACTION_DOWN) {
                    if (kc == KeyEvent.KEYCODE_DEL) {
                        if (hasComposingSpan()) {
                            return super.sendKeyEvent(event);
                        }
                        Editable ed = getEditable();
                        if (ed != null && ed.length() > 0) {
                            ed.delete(ed.length() - 1, ed.length());
                        }
                        sendKeyAsync(KeyEvent.KEYCODE_DEL);
                        return true;
                    }
                    if (kc == KeyEvent.KEYCODE_FORWARD_DEL) {
                        sendKeyAsync(KeyEvent.KEYCODE_FORWARD_DEL);
                        return true;
                    }
                    if (kc == KeyEvent.KEYCODE_ENTER || kc == KeyEvent.KEYCODE_NUMPAD_ENTER) {
                        finishComposingText();
                        sendKeyAsync(KeyEvent.KEYCODE_ENTER);
                        return true;
                    }
                } else if (action == KeyEvent.ACTION_UP) {
                    if (kc == KeyEvent.KEYCODE_FORWARD_DEL
                            || kc == KeyEvent.KEYCODE_ENTER
                            || kc == KeyEvent.KEYCODE_NUMPAD_ENTER) {
                        return true;
                    }
                }
            }
            return super.sendKeyEvent(event);
        }

        @Override
        public boolean performEditorAction(int editorAction) {
            finishComposingText();
            sendKeyAsync(KeyEvent.KEYCODE_ENTER);
            return true;
        }
    }

    /**
     * Crisp antialiased Google Material 3 vector icon Drawable rendered natively via Android Canvas
     * (normalized 24x24 viewport, zero bitmap assets, dynamic tint & icon state).
     */
    private static final class VectorIconDrawable extends Drawable {
        private int mType;
        private int mColor;
        private int mAlpha = 255;
        private final Paint mStroke = new Paint(Paint.ANTI_ALIAS_FLAG);
        private final Paint mFill = new Paint(Paint.ANTI_ALIAS_FLAG);
        private final RectF mTmp = new RectF();
        private final Path mPath = new Path();

        VectorIconDrawable(int type, int color) {
            mType = type;
            mColor = color;
            mStroke.setStyle(Paint.Style.STROKE);
            mStroke.setStrokeCap(Paint.Cap.ROUND);
            mStroke.setStrokeJoin(Paint.Join.ROUND);
            mFill.setStyle(Paint.Style.FILL);
            syncPaint();
        }

        void setIconType(int type) {
            if (mType != type) {
                mType = type;
                invalidateSelf();
            }
        }

        void setColor(int color) {
            if (mColor != color) {
                mColor = color;
                syncPaint();
                invalidateSelf();
            }
        }

        private void syncPaint() {
            mStroke.setColor(mColor);
            mFill.setColor(mColor);
            if (mAlpha < 255) {
                mStroke.setAlpha(mAlpha);
                mFill.setAlpha(mAlpha);
            }
        }

        @Override
        public void draw(Canvas c) {
            Rect b = getBounds();
            int w = b.width();
            int h = b.height();
            if (w <= 0 || h <= 0) return;
            float sz = Math.min(w, h);
            float ox = b.left + (w - sz) * 0.5f;
            float oy = b.top + (h - sz) * 0.5f;
            float u = sz / 24f;
            mStroke.setStrokeWidth(Math.max(1.5f, 2.0f * u));

            switch (mType) {
                case ICON_PIP: {
                    // Material PiP: rounded outer display + filled bottom-right inset window
                    mTmp.set(ox + 2.5f * u, oy + 4.5f * u, ox + 21.5f * u, oy + 19.5f * u);
                    c.drawRoundRect(mTmp, 2.6f * u, 2.6f * u, mStroke);
                    mTmp.set(ox + 11.8f * u, oy + 11.2f * u, ox + 19.0f * u, oy + 16.8f * u);
                    c.drawRoundRect(mTmp, 1.5f * u, 1.5f * u, mFill);
                    break;
                }
                case ICON_DESKTOP: {
                    // Material Desktop / Monitor Cast: crisp rounded screen + stand neck & base
                    mTmp.set(ox + 2.5f * u, oy + 4.0f * u, ox + 21.5f * u, oy + 16.5f * u);
                    c.drawRoundRect(mTmp, 2.5f * u, 2.5f * u, mStroke);
                    c.drawLine(ox + 12f * u, oy + 16.5f * u, ox + 12f * u, oy + 20.2f * u, mStroke);
                    c.drawLine(ox + 8.0f * u, oy + 20.2f * u, ox + 16.0f * u, oy + 20.2f * u, mStroke);
                    break;
                }
                case ICON_LOCK: {
                    // Material closed padlock
                    mTmp.set(ox + 5.0f * u, oy + 10.5f * u, ox + 19.0f * u, oy + 20.5f * u);
                    c.drawRoundRect(mTmp, 2.5f * u, 2.5f * u, mStroke);
                    mPath.reset();
                    mPath.moveTo(ox + 8.0f * u, oy + 10.5f * u);
                    mPath.lineTo(ox + 8.0f * u, oy + 7.5f * u);
                    mTmp.set(ox + 8.0f * u, oy + 3.5f * u, ox + 16.0f * u, oy + 11.5f * u);
                    mPath.arcTo(mTmp, 180f, 180f);
                    mPath.lineTo(ox + 16.0f * u, oy + 10.5f * u);
                    c.drawPath(mPath, mStroke);
                    c.drawCircle(ox + 12f * u, oy + 15.5f * u, 1.4f * u, mFill);
                    break;
                }
                case ICON_UNLOCK: {
                    // Material open padlock (lifted right shackle)
                    mTmp.set(ox + 5.0f * u, oy + 10.5f * u, ox + 19.0f * u, oy + 20.5f * u);
                    c.drawRoundRect(mTmp, 2.5f * u, 2.5f * u, mStroke);
                    mPath.reset();
                    mPath.moveTo(ox + 8.0f * u, oy + 10.5f * u);
                    mPath.lineTo(ox + 8.0f * u, oy + 7.2f * u);
                    mTmp.set(ox + 8.0f * u, oy + 3.2f * u, ox + 16.0f * u, oy + 11.2f * u);
                    mPath.arcTo(mTmp, 180f, 145f);
                    c.drawPath(mPath, mStroke);
                    c.drawCircle(ox + 12f * u, oy + 15.5f * u, 1.4f * u, mFill);
                    break;
                }
                case ICON_RELAUNCH: {
                    // Material circular refresh / relaunch arrow
                    mTmp.set(ox + 4.2f * u, oy + 4.2f * u, ox + 19.8f * u, oy + 19.8f * u);
                    c.drawArc(mTmp, 35f, 290f, false, mStroke);
                    mPath.reset();
                    mPath.moveTo(ox + 18.8f * u, oy + 3.8f * u);
                    mPath.lineTo(ox + 19.2f * u, oy + 9.2f * u);
                    mPath.lineTo(ox + 13.8f * u, oy + 8.8f * u);
                    c.drawPath(mPath, mStroke);
                    break;
                }
                case ICON_CLOSE: {
                    // Material rounded X
                    c.drawLine(ox + 6.0f * u, oy + 6.0f * u, ox + 18.0f * u, oy + 18.0f * u, mStroke);
                    c.drawLine(ox + 18.0f * u, oy + 6.0f * u, ox + 6.0f * u, oy + 18.0f * u, mStroke);
                    break;
                }
                default:
                    break;
            }
        }

        @Override
        public void setAlpha(int alpha) {
            mAlpha = alpha;
            syncPaint();
            invalidateSelf();
        }

        @Override
        public void setColorFilter(ColorFilter colorFilter) {
            mStroke.setColorFilter(colorFilter);
            mFill.setColorFilter(colorFilter);
            invalidateSelf();
        }

        @Override
        public int getOpacity() {
            return -3; // PixelFormat.TRANSLUCENT
        }
    }
}
