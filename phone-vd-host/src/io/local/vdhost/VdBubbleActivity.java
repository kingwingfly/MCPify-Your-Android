package io.local.vdhost;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.graphics.drawable.GradientDrawable;
import android.net.Uri;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.util.DisplayMetrics;
import android.util.Log;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.Surface;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsetsController;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;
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

/**
 * Pure fullscreen native 60 FPS GPU SurfaceView co-control Bubble viewport (1 instance per VD).
 *
 * Phase 3D architecture:
 * - Zero JPEG polling, zero ImageView, zero Bitmap decode: VirtualDisplay renders directly to
 *   this Activity's SurfaceView Surface via 1-hop Binder (IVdSurface).
 * - Dynamic VirtualDisplay.resize(surfaceW, surfaceH, densityDpi) on surfaceChanged ensures
 *   exact 1:1 edge-to-edge fit with ZERO letterboxing / black bars and 1:1 touch mapping.
 * - Sub-millisecond 1-hop Binder touch (<=60Hz MOVE coalescing) & Back key injection;
 *   CJK text paste uses daemon clipboard-mutex IPC (`vd_input` `text_paste`).
 * - Monotonic attachToken eliminates Bubble<->PiP handoff detach races.
 * - System side-swipe Back gesture (`OnBackInvokedCallback` + `onBackPressed`) intercepts
 *   Back without collapsing the Bubble and forwards `KEYCODE_BACK` via 1-hop Binder to the VD.
 * - Top control bar stays hidden by default; double-tap top 44dp strip slides down a compact
 *   3-button dark-glass pill (键盘 / PiP / 锁定接管). Native Bubble dismiss (drag-to-X / Don't
 *   bubble) handles VD teardown with remove_task=true.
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

    private static final ConcurrentHashMap<Integer, VdBubbleActivity> sInstances =
            new ConcurrentHashMap<Integer, VdBubbleActivity>();

    private final Handler mMain = new Handler(Looper.getMainLooper());
    private final ExecutorService mSurfaceExec = Executors.newSingleThreadExecutor();
    private final ExecutorService mInputExec = Executors.newSingleThreadExecutor();
    private final Object mSurfaceLock = new Object();

    private volatile boolean mVisible = false;
    private volatile int mDisplayId = -1;
    private volatile String mLabel = "后台副屏";
    private volatile int mVdWidth = 720;
    private volatile int mVdHeight = 1560;
    private volatile boolean mHumanLocked = false;
    private volatile long mLastMoveSentMs = 0L;

    private Surface mLiveSurface = null;
    private int mSurfaceW = 0;
    private int mSurfaceH = 0;
    private int mLastAttachedW = 0;
    private int mLastAttachedH = 0;
    private Surface mLastAttachedSurface = null;
    private long mAttachToken = 0L;

    // Top-edge double-tap tracking (zero delay for single taps!)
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

    private SurfaceView mSurfaceView;
    private TextView mPlaceholderText;
    private LinearLayout mControlBar;
    private TextView mBtnLock;
    private TextView mLockBadge;
    private FrameLayout mKeyboardOverlay;
    private EditText mKeyboardInput;
    private OnBackInvokedCallback mBackCallback;

    private final Runnable mAutoHideBar = new Runnable() {
        @Override
        public void run() {
            hideControlBar();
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
            detachSurfaceSync(oldId);
            sendHumanReleaseAsync(oldId);
        }
        if (mDisplayId > 0) {
            sInstances.put(Integer.valueOf(mDisplayId), this);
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
        mMain.removeCallbacks(mAutoHideBar);
        if (mDisplayId > 0) {
            sendHumanReleaseAsync(mDisplayId);
        }
        super.onPause();
    }

    @Override
    protected void onStop() {
        mVisible = false;
        if (mDisplayId > 0) {
            detachSurfaceSync(mDisplayId);
            sendHumanReleaseAsync(mDisplayId);
        }
        super.onStop();
    }

    @Override
    protected void onDestroy() {
        mVisible = false;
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

        // 1. Edge-to-edge native 60 FPS GPU SurfaceView
        mSurfaceView = new SurfaceView(this);
        mSurfaceView.getHolder().addCallback(this);
        mSurfaceView.setOnTouchListener(new View.OnTouchListener() {
            @Override
            public boolean onTouch(View v, MotionEvent event) {
                return handleViewportTouch(v, event);
            }
        });
        root.addView(mSurfaceView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        mPlaceholderText = new TextView(this);
        mPlaceholderText.setBackgroundColor(OBSIDIAN_BG);
        mPlaceholderText.setText("正在连接副屏 #" + mDisplayId + "...");
        mPlaceholderText.setTextColor(TEXT_MUTED);
        mPlaceholderText.setTextSize(13f);
        mPlaceholderText.setGravity(Gravity.CENTER);
        root.addView(mPlaceholderText, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT, Gravity.CENTER));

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

        // 3. Slide-down compact 3-button dark-glass pill (HIDDEN by default; double-tap top 44dp strip)
        //    System side-swipe Back forwards KEYCODE_BACK natively; drag-to-X handles VD teardown.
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

        addPillButton(mControlBar, "键盘", BTN_BG, 0x4494A3B8, TEXT_MAIN, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                hideControlBar();
                showKeyboardOverlay();
            }
        });
        addPillButton(mControlBar, "PiP", 0xFF0369A1, 0x8838BDF8, 0xFFE0F2FE, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                hideControlBar();
                handoffToPip();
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

        // 4. Lightweight dark-glass CJK keyboard input modal (HIDDEN by default)
        mKeyboardOverlay = new FrameLayout(this);
        mKeyboardOverlay.setBackgroundColor(0xB3000000);
        mKeyboardOverlay.setVisibility(View.GONE);
        mKeyboardOverlay.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                hideKeyboardOverlay();
            }
        });

        LinearLayout modal = new LinearLayout(this);
        modal.setOrientation(LinearLayout.VERTICAL);
        modal.setPadding(dp(14), dp(14), dp(14), dp(14));
        GradientDrawable modalBg = new GradientDrawable();
        modalBg.setColor(0xFF0F172A);
        modalBg.setCornerRadius(dp(16));
        modalBg.setStroke(dp(1), 0x5538BDF8);
        modal.setBackground(modalBg);
        modal.setOnClickListener(new View.OnClickListener() {
            @Override public void onClick(View v) {}
        });

        TextView modalTitle = new TextView(this);
        modalTitle.setText("发送到副屏 #" + mDisplayId + "（支持中文粘贴）");
        modalTitle.setTextColor(TEXT_MAIN);
        modalTitle.setTextSize(13f);
        modal.addView(modalTitle);

        mKeyboardInput = new EditText(this);
        mKeyboardInput.setHint("输入文字或中文...");
        mKeyboardInput.setTextColor(TEXT_MAIN);
        mKeyboardInput.setHintTextColor(TEXT_MUTED);
        mKeyboardInput.setTextSize(14f);
        mKeyboardInput.setPadding(dp(10), dp(10), dp(10), dp(10));
        GradientDrawable inputBg = new GradientDrawable();
        inputBg.setColor(OBSIDIAN_BG);
        inputBg.setCornerRadius(dp(10));
        inputBg.setStroke(dp(1), 0x4494A3B8);
        mKeyboardInput.setBackground(inputBg);
        LinearLayout.LayoutParams inLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        inLp.setMargins(0, dp(10), 0, dp(10));
        modal.addView(mKeyboardInput, inLp);

        LinearLayout modalBtns = new LinearLayout(this);
        modalBtns.setOrientation(LinearLayout.HORIZONTAL);
        addBarButton(modalBtns, "取消", BTN_BG, 0x4494A3B8, TEXT_MUTED, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                hideKeyboardOverlay();
            }
        });
        addBarButton(modalBtns, "发送文本", 0xFF0369A1, 0x8838BDF8, 0xFFE0F2FE, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                String txt = mKeyboardInput.getText() != null ? mKeyboardInput.getText().toString() : "";
                if (!txt.isEmpty()) {
                    sendTextPasteAsync(txt);
                    mKeyboardInput.setText("");
                }
                hideKeyboardOverlay();
            }
        });
        modal.addView(modalBtns, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));

        FrameLayout.LayoutParams modalLp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.CENTER);
        modalLp.setMargins(dp(16), 0, dp(16), 0);
        mKeyboardOverlay.addView(modal, modalLp);
        root.addView(mKeyboardOverlay, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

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

    private TextView addBarButton(LinearLayout row, String label, int fill, int stroke, int textColor,
                                  View.OnClickListener listener) {
        TextView tv = new TextView(this);
        tv.setText(label);
        tv.setTextColor(textColor);
        tv.setTextSize(12f);
        tv.setSingleLine(true);
        tv.setGravity(Gravity.CENTER);
        tv.setPadding(dp(6), dp(8), dp(6), dp(8));
        GradientDrawable bg = new GradientDrawable();
        bg.setColor(fill);
        bg.setCornerRadius(dp(10));
        bg.setStroke(dp(1), stroke);
        tv.setBackground(bg);
        tv.setOnClickListener(listener);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1.0f);
        lp.setMargins(dp(3), 0, dp(3), 0);
        row.addView(tv, lp);
        return tv;
    }

    private void applySummary(VdBubbleManager.VdSummary d) {
        if (d == null) return;
        mLabel = d.displayLabel();
        if (d.width > 0) mVdWidth = d.width;
        if (d.height > 0) mVdHeight = d.height;
        mHumanLocked = d.humanLocked;
        refreshLockUi();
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

    private void showKeyboardOverlay() {
        if (mKeyboardOverlay == null || mKeyboardInput == null) return;
        mKeyboardOverlay.setVisibility(View.VISIBLE);
        mKeyboardInput.requestFocus();
        try {
            InputMethodManager imm = (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
            if (imm != null) imm.showSoftInput(mKeyboardInput, InputMethodManager.SHOW_IMPLICIT);
        } catch (Throwable ignored) {}
    }

    private void hideKeyboardOverlay() {
        if (mKeyboardOverlay == null) return;
        try {
            InputMethodManager imm = (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
            if (imm != null && mKeyboardInput != null) {
                imm.hideSoftInputFromWindow(mKeyboardInput.getWindowToken(), 0);
            }
        } catch (Throwable ignored) {}
        mKeyboardOverlay.setVisibility(View.GONE);
    }

    private boolean handleViewportTouch(View v, MotionEvent ev) {
        if (mDisplayId <= 0) return true;
        int action = ev.getActionMasked();
        float vx = ev.getX();
        float vy = ev.getY();
        int topStripPx = dp(44);
        float tapSlop = dp(24);
        long now = SystemClock.uptimeMillis();

        if (action == MotionEvent.ACTION_DOWN) {
            if (mControlBar != null && mControlBar.getVisibility() == View.VISIBLE && vy > dp(64)) {
                hideControlBar();
            }
            mDownTimeMs = now;
            mDownX = vx;
            mDownY = vy;
            mDownInTopStrip = (vy <= topStripPx);
            mSwallowGesture = false;

            // Detect second tap in top 44dp strip within 350ms -> toggle slide-down bar cleanly!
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
            if (action == MotionEvent.ACTION_UP && mDownInTopStrip && (now - mDownTimeMs) < 300L) {
                float dx = vx - mDownX;
                float dy = vy - mDownY;
                if ((dx * dx + dy * dy) <= (tapSlop * tapSlop)) {
                    mLastTopTapUpMs = now;
                    mLastTopTapX = vx;
                    mLastTopTapY = vy;
                }
            }
            float[] mapped = mapViewToVd(v, vx, vy);
            if (mapped != null) {
                sendTouchAsync(
                        action == MotionEvent.ACTION_UP ? MotionEvent.ACTION_UP : MotionEvent.ACTION_CANCEL,
                        mapped[0],
                        mapped[1]
                );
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

    private void sendTextPasteAsync(final String text) {
        final int did = mDisplayId;
        if (did <= 0) return;
        submitInput(new Runnable() {
            @Override
            public void run() {
                String payload = "{\"display_id\":" + did
                        + ",\"event\":{\"kind\":\"text_paste\",\"text\":" + MiniJson.quote(text) + "}}";
                VdHostApp.ensureIpc(VdBubbleActivity.this).callUiRpc("vd_input", payload, 5000L);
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
        if (mKeyboardOverlay != null && mKeyboardOverlay.getVisibility() == View.VISIBLE) {
            hideKeyboardOverlay();
            return;
        }
        if (mControlBar != null && mControlBar.getVisibility() == View.VISIBLE) {
            hideControlBar();
            return;
        }
        if (mDisplayId > 0) {
            Log.i(TAG, "System Back intercepted -> 1-hop KEYCODE_BACK to vd=#" + mDisplayId);
            sendKeyAsync(4); // KeyEvent.KEYCODE_BACK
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
}
