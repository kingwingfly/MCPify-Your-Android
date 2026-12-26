package io.local.vdhost;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.graphics.Insets;
import android.graphics.drawable.GradientDrawable;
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
import android.widget.LinearLayout;
import android.widget.TextView;
import android.window.OnBackInvokedCallback;
import android.window.OnBackInvokedDispatcher;

import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Pure fullscreen native 60 FPS GPU SurfaceView co-control Bubble viewport (1 instance per VD).
 *
 * Phase 3D architecture:
 * - Zero JPEG polling, zero ImageView, zero Bitmap decode: VirtualDisplay renders directly to
 *   this Activity's SurfaceView Surface via 1-hop Binder (IVdSurface).
 * - Dynamic VirtualDisplay.resize(surfaceW, surfaceH, densityDpi) on surfaceChanged ensures
 *   exact 1:1 edge-to-edge fit with ZERO letterboxing / black bars and 1:1 touch mapping.
 * - Seamless Main-Screen Display 0 Live IME Proxy (ZERO blocking modal dialogs!):
 *   - Invisible 1x1px focusable ImeProxyView hosts Display 0's real keyboard (Gboard / Chinese
 *     Pinyin / swipe / candidates) locally while streaming committed text, Backspace, and Enter
 *     to the VD via 1-hop Binder (`TX_COMMIT_TEXT` / `TX_INJECT_KEY`), preserving `0x0001EDCA`
 *     (`STEAL_TOP_FOCUS_DISABLED`) isolation so background AI never steals Display 0 focus.
 *   - WindowInsets.Type.ime() pads SurfaceView bottom above Display 0's keyboard -> automatic
 *     VirtualDisplay.resize(w, h - imeBottom, dpi) keeps VD input boxes visible above keyboard.
 *   - Short single-taps trigger a debounced 180ms transient `isFocusedEditable(displayId)` check
 *     to auto-pop Display 0's keyboard when tapping EditTexts and auto-hide when tapping elsewhere.
 * - System side-swipe Back gesture (`OnBackInvokedCallback` + `onBackPressed`) intercepts
 *   Back without collapsing the Bubble and forwards `KEYCODE_BACK` via 1-hop Binder to the VD.
 * - Hidden double-tap top-44dp dark-glass pill: PiP | 桌面 | 锁定接管.
 */
public final class VdBubbleActivity extends Activity implements SurfaceHolder.Callback {
    private static final String TAG = "VdHostBubbleUi";
    private static final int OBSIDIAN_BG = 0xFF090D16;
    private static final int BAR_BG = 0xE6111827;
    private static final int BTN_BG = 0xFF1E293B;
    private static final int TEXT_MAIN = 0xFFF1F5F9;
    private static final int TEXT_MUTED = 0xFF94A3B8;

    private static final long BAR_AUTO_HIDE_MS = 6000L;
    private static final long DOUBLE_TAP_WINDOW_MS = 350L;
    private static final long MOVE_MIN_INTERVAL_MS = 16L; // <=60Hz coalescing
    private static final long EDITABLE_PROBE_DELAY_MS = 180L;
    private static final long EDITABLE_PROBE_RETRY_MS = 350L;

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
    private volatile String mLabel = "后台副屏";
    private volatile int mVdWidth = 720;
    private volatile int mVdHeight = 1560;
    private volatile boolean mHumanLocked = false;
    private volatile boolean mAppExited = false;
    private volatile boolean mImeVisible = false;
    private volatile long mLastMoveSentMs = 0L;

    private Surface mLiveSurface = null;
    private int mSurfaceW = 0;
    private int mSurfaceH = 0;
    private int mLastAttachedW = 0;
    private int mLastAttachedH = 0;
    private Surface mLastAttachedSurface = null;
    private long mAttachToken = 0L;

    // Top-edge double-tap & single-tap tracking (zero delay for single taps!)
    private float mDensity = 3.0f;
    private int mDensityDpi = 440;
    private long mDownTimeMs = 0L;
    private float mDownX = 0f;
    private float mDownY = 0f;
    private boolean mDownInTopStrip = false;
    private boolean mSwallowGesture = false;
    private long mLastTopTapUpMs = 0L;
    private float mLastTopTapX = 0f;
    private float mLastTopTapY = 0f;

    private FrameLayout mSurfaceContainer;
    private SurfaceView mSurfaceView;
    private ImeProxyView mImeProxyView;
    private TextView mPlaceholderText;
    private LinearLayout mAppExitedOverlay;
    private LinearLayout mControlBar;
    private TextView mBtnLock;
    private TextView mLockBadge;
    private OnBackInvokedCallback mBackCallback;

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
        configureObsidianWindow();
        VdHostApp.ensureIpc(this);

        try {
            DisplayMetrics dm = getResources().getDisplayMetrics();
            if (dm != null) {
                if (dm.density > 0f) mDensity = dm.density;
                if (dm.densityDpi >= 120 && dm.densityDpi <= 640) mDensityDpi = dm.densityDpi;
            }
        } catch (Throwable ignored) {
            mDensity = 3.0f;
            mDensityDpi = 440;
        }

        parseIntent(getIntent());
        if (mDisplayId > 0) {
            sInstances.put(Integer.valueOf(mDisplayId), this);
        }

        setContentView(buildUi());
        registerSystemBackInterceptor();
        VdSurfaceProvider.addReadyListener(mBinderReadyListener);

        VdBubbleManager.VdSummary cur = VdBubbleManager.get(this).getDisplay(mDisplayId);
        if (cur != null) {
            applySummary(cur);
        }
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        int oldId = mDisplayId;
        parseIntent(intent);
        if (oldId > 0 && oldId != mDisplayId) {
            sInstances.remove(Integer.valueOf(oldId), this);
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
        mInputExec.shutdownNow();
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
                            showPlaceholder("正在等待底层直连通道...");
                            return;
                        }
                        long tok = VdSurfaceProvider.nextAttachToken();
                        int[] actual = VdSurfaceProvider.attachSurface(
                                targetId, mSurfaceW, mSurfaceH, mDensityDpi, tok, mLiveSurface);
                        if (actual != null) {
                            mAttachToken = tok;
                            mLastAttachedSurface = mLiveSurface;
                            mLastAttachedW = mSurfaceW;
                            mLastAttachedH = mSurfaceH;
                            mVdWidth = actual[0];
                            mVdHeight = actual[1];
                            Log.i(TAG, "Attached SurfaceView vd=#" + targetId + " size=" + actual[0] + "x" + actual[1] + " dpi=" + actual[2]);
                            hidePlaceholder();
                        } else {
                            showPlaceholder("正在连接副屏 #" + targetId + "...");
                        }
                    }
                }
            });
        } catch (RejectedExecutionException ignored) {}
    }

    private void configureObsidianWindow() {
        try {
            Window w = getWindow();
            if (w != null) {
                w.setStatusBarColor(OBSIDIAN_BG);
                w.setNavigationBarColor(OBSIDIAN_BG);
                w.setSoftInputMode(
                        WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE
                                | WindowManager.LayoutParams.SOFT_INPUT_STATE_HIDDEN);
                View decor = w.getDecorView();
                if (decor != null) {
                    decor.setBackgroundColor(OBSIDIAN_BG);
                    WindowInsetsController wic = decor.getWindowInsetsController();
                    if (wic != null) {
                        wic.setSystemBarsAppearance(
                                0,
                                WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS
                                        | WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS);
                    }
                }
            }
        } catch (Throwable ignored) {}
    }

    private int dp(int v) {
        return Math.round(v * mDensity);
    }

    private View buildUi() {
        FrameLayout root = new FrameLayout(this);
        root.setBackgroundColor(OBSIDIAN_BG);

        // 0. Invisible 1x1px focusable main-screen IME proxy (hosts Display 0 real keyboard cleanly)
        mImeProxyView = new ImeProxyView(this);
        root.addView(mImeProxyView, new FrameLayout.LayoutParams(1, 1, Gravity.TOP));

        // 1. Edge-to-edge native 60 FPS GPU SurfaceView container (pads bottom dynamically above Display 0 IME)
        mSurfaceContainer = new FrameLayout(this);
        mSurfaceContainer.setBackgroundColor(OBSIDIAN_BG);
        mSurfaceView = new SurfaceView(this);
        mSurfaceView.getHolder().addCallback(this);
        mSurfaceView.setOnTouchListener(new View.OnTouchListener() {
            @Override
            public boolean onTouch(View v, MotionEvent event) {
                return handleViewportTouch(v, event);
            }
        });
        mSurfaceContainer.addView(mSurfaceView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        root.addView(mSurfaceContainer, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        root.setOnApplyWindowInsetsListener(new View.OnApplyWindowInsetsListener() {
            @Override
            public WindowInsets onApplyWindowInsets(View v, WindowInsets insets) {
                int imeBottom = 0;
                boolean imeVisible = false;
                try {
                    imeVisible = insets.isVisible(WindowInsets.Type.ime());
                    if (imeVisible) {
                        Insets imeInsets = insets.getInsets(WindowInsets.Type.ime());
                        if (imeInsets != null && imeInsets.bottom > 0) {
                            imeBottom = imeInsets.bottom;
                        }
                    }
                } catch (Throwable ignored) {}
                mImeVisible = imeVisible;
                if (mSurfaceContainer != null) {
                    mSurfaceContainer.setPadding(0, 0, 0, imeBottom);
                }
                return insets;
            }
        });

        mPlaceholderText = new TextView(this);
        mPlaceholderText.setBackgroundColor(OBSIDIAN_BG);
        mPlaceholderText.setText("正在连接副屏 #" + mDisplayId + "...");
        mPlaceholderText.setTextColor(TEXT_MUTED);
        mPlaceholderText.setTextSize(13f);
        mPlaceholderText.setGravity(Gravity.CENTER);
        root.addView(mPlaceholderText, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT, Gravity.CENTER));

        // 1b. App-exited dark overlay (shown when root Activity exits on VD with no Launcher)
        mAppExitedOverlay = new LinearLayout(this);
        mAppExitedOverlay.setOrientation(LinearLayout.VERTICAL);
        mAppExitedOverlay.setGravity(Gravity.CENTER);
        mAppExitedOverlay.setBackgroundColor(0xE8090D16);
        mAppExitedOverlay.setClickable(true);
        mAppExitedOverlay.setPadding(dp(24), dp(24), dp(24), dp(24));
        mAppExitedOverlay.setVisibility(View.GONE);

        LinearLayout exitedCard = new LinearLayout(this);
        exitedCard.setOrientation(LinearLayout.VERTICAL);
        exitedCard.setGravity(Gravity.CENTER_HORIZONTAL);
        exitedCard.setPadding(dp(22), dp(20), dp(22), dp(20));
        GradientDrawable cardBg = new GradientDrawable();
        cardBg.setColor(0xF2111827);
        cardBg.setCornerRadius(dp(18));
        cardBg.setStroke(dp(1), 0x4438BDF8);
        exitedCard.setBackground(cardBg);

        TextView exitedTitle = new TextView(this);
        exitedTitle.setText("当前应用已退出");
        exitedTitle.setTextColor(TEXT_MAIN);
        exitedTitle.setTextSize(15f);
        exitedTitle.setGravity(Gravity.CENTER);
        exitedCard.addView(exitedTitle);

        TextView exitedSub = new TextView(this);
        exitedSub.setText("虚拟副屏无系统桌面，按返回键已退出当前应用");
        exitedSub.setTextColor(TEXT_MUTED);
        exitedSub.setTextSize(12f);
        exitedSub.setGravity(Gravity.CENTER);
        LinearLayout.LayoutParams subLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        subLp.setMargins(0, dp(6), 0, dp(16));
        exitedCard.addView(exitedSub, subLp);

        TextView btnRelaunch = new TextView(this);
        btnRelaunch.setText("重新打开");
        btnRelaunch.setTextColor(0xFFFFFFFF);
        btnRelaunch.setTextSize(13f);
        btnRelaunch.setSingleLine(true);
        btnRelaunch.setGravity(Gravity.CENTER);
        btnRelaunch.setPadding(dp(22), dp(10), dp(22), dp(10));
        GradientDrawable relaunchBg = new GradientDrawable();
        relaunchBg.setColor(0xFF0284C7);
        relaunchBg.setCornerRadius(dp(14));
        relaunchBg.setStroke(dp(1), 0x8838BDF8);
        btnRelaunch.setBackground(relaunchBg);
        btnRelaunch.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                VdHostApp.ensureIpc(VdBubbleActivity.this).relaunchVdAppAsync(mDisplayId);
            }
        });
        exitedCard.addView(btnRelaunch, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT));

        mAppExitedOverlay.addView(exitedCard, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        root.addView(mAppExitedOverlay, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        // 2. Subtle non-blocking badge ONLY when human_locked == true
        mLockBadge = new TextView(this);
        mLockBadge.setText("已锁定接管 · 双击顶部展开控制条");
        mLockBadge.setTextColor(0xFFFDE68A);
        mLockBadge.setTextSize(11f);
        mLockBadge.setPadding(dp(10), dp(4), dp(10), dp(4));
        GradientDrawable badgeBg = new GradientDrawable();
        badgeBg.setColor(0xCC78350F);
        badgeBg.setCornerRadius(dp(14));
        badgeBg.setStroke(dp(1), 0x88FBBF24);
        mLockBadge.setBackground(badgeBg);
        mLockBadge.setVisibility(View.GONE);
        FrameLayout.LayoutParams badgeLp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.TOP | Gravity.CENTER_HORIZONTAL);
        badgeLp.setMargins(0, dp(8), 0, 0);
        root.addView(mLockBadge, badgeLp);

        // 3. Slide-down ultra-clean 3-button dark-glass pill (HIDDEN by default; double-tap top 44dp strip)
        //    Main-screen Display 0 IME auto-pops on tapping EditTexts; side-swipe Back forwards
        //    KEYCODE_BACK natively; drag-to-X handles VD teardown.
        mControlBar = new LinearLayout(this);
        mControlBar.setOrientation(LinearLayout.HORIZONTAL);
        mControlBar.setGravity(Gravity.CENTER_VERTICAL);
        mControlBar.setPadding(dp(8), dp(6), dp(8), dp(6));
        GradientDrawable barBg = new GradientDrawable();
        barBg.setColor(BAR_BG);
        barBg.setCornerRadius(dp(20));
        barBg.setStroke(dp(1), 0x4438BDF8);
        mControlBar.setBackground(barBg);
        mControlBar.setVisibility(View.GONE);

        addPillButton(mControlBar, "PiP", 0xFF0369A1, 0x8838BDF8, 0xFFE0F2FE, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                hideControlBar();
                hideMainIme(true);
                handoffToPip();
            }
        });
        addPillButton(mControlBar, "桌面", 0xFF0F766E, 0x882DD4BF, 0xFFCCFBF1, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                hideControlBar();
                VdHostApp.ensureIpc(VdBubbleActivity.this).openDesktopPreviewAsync(mDisplayId);
            }
        });
        mBtnLock = addPillButton(mControlBar, "锁定", BTN_BG, 0x55FBBF24, 0xFFFDE68A, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                resetAutoHideBar();
                toggleHumanLock();
            }
        });

        FrameLayout.LayoutParams barLp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.TOP | Gravity.CENTER_HORIZONTAL);
        barLp.setMargins(dp(12), dp(8), dp(12), 0);
        root.addView(mControlBar, barLp);

        return root;
    }

    private TextView addPillButton(LinearLayout row, String label, int fill, int stroke, int textColor,
                                   View.OnClickListener listener) {
        TextView tv = new TextView(this);
        tv.setText(label);
        tv.setTextColor(textColor);
        tv.setTextSize(12f);
        tv.setSingleLine(true);
        tv.setGravity(Gravity.CENTER);
        tv.setPadding(dp(16), dp(7), dp(16), dp(7));
        GradientDrawable bg = new GradientDrawable();
        bg.setColor(fill);
        bg.setCornerRadius(dp(14));
        bg.setStroke(dp(1), stroke);
        tv.setBackground(bg);
        tv.setOnClickListener(listener);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        lp.setMargins(dp(4), 0, dp(4), 0);
        row.addView(tv, lp);
        return tv;
    }

    private void applySummary(VdBubbleManager.VdSummary d) {
        if (d == null) return;
        mLabel = d.displayLabel();
        if (d.width > 0) mVdWidth = d.width;
        if (d.height > 0) mVdHeight = d.height;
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
        if (mBtnLock != null) {
            mBtnLock.setText(mHumanLocked ? "解锁" : "锁定");
        }
        if (mLockBadge != null) {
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

    /** 1:1 edge-to-edge SurfaceView mapping (scales cleanly during brief resize transitions). */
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

    private void sendTouchAsync(final int actionInt, final float x, final float y) {
        final int did = mDisplayId;
        if (did <= 0) return;
        submitInput(new Runnable() {
            @Override
            public void run() {
                VdSurfaceProvider.injectTouch(did, actionInt, x, y);
            }
        });
    }

    private void sendKeyAsync(final int keycode) {
        final int did = mDisplayId;
        if (did <= 0) return;
        submitInput(new Runnable() {
            @Override
            public void run() {
                VdSurfaceProvider.injectKey(did, keycode);
            }
        });
    }

    private void sendCommitTextAsync(final String text) {
        final int did = mDisplayId;
        if (did <= 0 || text == null || text.isEmpty()) return;
        submitInput(new Runnable() {
            @Override
            public void run() {
                VdSurfaceProvider.commitText(did, text);
            }
        });
    }

    private void sendHumanReleaseAsync(final int did) {
        if (did <= 0) return;
        VdHostApp.ensureIpc(this).sendHumanReleaseAsync(did);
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
        try {
            OnBackInvokedDispatcher disp = getOnBackInvokedDispatcher();
            if (disp != null) {
                mBackCallback = new OnBackInvokedCallback() {
                    @Override
                    public void onBackInvoked() {
                        handleSystemBack();
                    }
                };
                disp.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, mBackCallback);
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
            Log.i(TAG, "System Back intercepted -> 1-hop KEYCODE_BACK to vd=#" + mDisplayId);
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
     * via 1-hop IVdSurface Binder without any modal dialog or Display 0 focus-stealing!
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
}
