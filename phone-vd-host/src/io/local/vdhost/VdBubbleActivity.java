package io.local.vdhost;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.drawable.GradientDrawable;
import android.net.Uri;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.util.Base64;
import android.util.Log;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsetsController;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.TextView;

import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * Pure fullscreen interactive co-control Bubble viewport (1 instance per VirtualDisplay).
 *
 * UX & Engineering highlights:
 * - Full-viewport FIT_CENTER ImageView with exact coordinate mapping to logical VD (vdW x vdH).
 * - Top control bar is HIDDEN by default; double-tap the top 44dp strip to slide down the
 *   5-control dark-glass bar (返回 / 键盘 / PiP / 锁定接管 / 销毁此副屏) — single taps in the top
 *   strip still forward cleanly to the target app with zero delay!
 * - Adaptive polling: 15 FPS (66ms) while interacting or frames changing; backs off to 2 FPS (500ms)
 *   after 1.5s of unchanged frames (if_none_match_hash skips JPEG encoding & decode completely).
 * - Dedicated single-thread mInputExec forwards DOWN/MOVE(<=60Hz)/UP/CANCEL at sub-ms latency.
 * - onPause()/onStop() immediately sends `vd_human_release` so the agent resumes immediately.
 */
public final class VdBubbleActivity extends Activity {
    private static final String TAG = "VdHostBubbleUi";
    private static final int OBSIDIAN_BG = 0xFF090D16;
    private static final int BAR_BG = 0xE6111827;
    private static final int BTN_BG = 0xFF1E293B;
    private static final int TEXT_MAIN = 0xFFF1F5F9;
    private static final int TEXT_MUTED = 0xFF94A3B8;

    private static final long FAST_POLL_MS = 66L;     // ~15 FPS
    private static final long IDLE_POLL_MS = 500L;    // ~2 FPS
    private static final long IDLE_BACKOFF_MS = 1500L;
    private static final long BAR_AUTO_HIDE_MS = 6000L;
    private static final long DOUBLE_TAP_WINDOW_MS = 350L;
    private static final long MOVE_MIN_INTERVAL_MS = 16L; // <=60Hz coalescing

    private static final ConcurrentHashMap<Integer, VdBubbleActivity> sInstances =
            new ConcurrentHashMap<Integer, VdBubbleActivity>();

    private final Handler mMain = new Handler(Looper.getMainLooper());
    private final ExecutorService mPollExec = Executors.newSingleThreadExecutor();
    private final ExecutorService mInputExec = Executors.newSingleThreadExecutor();
    private final AtomicBoolean mPollInFlight = new AtomicBoolean(false);

    private volatile boolean mVisible = false;
    private volatile int mDisplayId = -1;
    private volatile String mLabel = "后台副屏";
    private volatile int mVdWidth = 720;
    private volatile int mVdHeight = 1560;
    private volatile boolean mHumanLocked = false;
    private volatile String mLastFrameHash = null;
    private volatile long mLastActivityMs = 0L;
    private volatile boolean mTouchDown = false;
    private volatile long mLastMoveSentMs = 0L;

    // Top-edge double-tap tracking (zero delay for single taps!)
    private float mDensity = 3.0f;
    private long mDownTimeMs = 0L;
    private float mDownX = 0f;
    private float mDownY = 0f;
    private boolean mDownInTopStrip = false;
    private boolean mSwallowGesture = false;
    private long mLastTopTapUpMs = 0L;
    private float mLastTopTapX = 0f;
    private float mLastTopTapY = 0f;

    private Bitmap mCurrentBitmap;
    private ImageView mPreviewImage;
    private TextView mPlaceholderText;
    private LinearLayout mControlBar;
    private TextView mBtnLock;
    private TextView mLockBadge;
    private FrameLayout mKeyboardOverlay;
    private EditText mKeyboardInput;

    private final Runnable mPollTick = new Runnable() {
        @Override
        public void run() {
            if (!mVisible) return;
            requestNextFrame();
            long now = SystemClock.uptimeMillis();
            boolean active = mTouchDown || (now - mLastActivityMs) < IDLE_BACKOFF_MS;
            mMain.postDelayed(this, active ? FAST_POLL_MS : IDLE_POLL_MS);
        }
    };

    private final Runnable mAutoHideBar = new Runnable() {
        @Override
        public void run() {
            hideControlBar();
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
            mDensity = getResources().getDisplayMetrics().density;
            if (mDensity <= 0f) mDensity = 3.0f;
        } catch (Throwable ignored) {
            mDensity = 3.0f;
        }

        parseIntent(getIntent());
        if (mDisplayId > 0) {
            sInstances.put(Integer.valueOf(mDisplayId), this);
        }

        setContentView(buildUi());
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
            sendHumanReleaseAsync(oldId);
            mLastFrameHash = null;
        }
        if (mDisplayId > 0) {
            sInstances.put(Integer.valueOf(mDisplayId), this);
            VdBubbleManager.VdSummary cur = VdBubbleManager.get(this).getDisplay(mDisplayId);
            if (cur != null) applySummary(cur);
            markActive();
            requestNextFrame();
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
        markActive();
        mMain.removeCallbacks(mPollTick);
        mMain.post(mPollTick);
    }

    @Override
    protected void onPause() {
        mVisible = false;
        mTouchDown = false;
        mMain.removeCallbacks(mPollTick);
        mMain.removeCallbacks(mAutoHideBar);
        if (mDisplayId > 0) {
            sendHumanReleaseAsync(mDisplayId);
        }
        super.onPause();
    }

    @Override
    protected void onStop() {
        mVisible = false;
        mMain.removeCallbacks(mPollTick);
        if (mDisplayId > 0) {
            sendHumanReleaseAsync(mDisplayId);
        }
        super.onStop();
    }

    @Override
    protected void onDestroy() {
        mVisible = false;
        mMain.removeCallbacksAndMessages(null);
        if (mDisplayId > 0) {
            sInstances.remove(Integer.valueOf(mDisplayId), this);
        }
        mPollExec.shutdownNow();
        mInputExec.shutdownNow();
        if (mPreviewImage != null) mPreviewImage.setImageBitmap(null);
        if (mCurrentBitmap != null && !mCurrentBitmap.isRecycled()) {
            mCurrentBitmap.recycle();
            mCurrentBitmap = null;
        }
        super.onDestroy();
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

        // 1. Pure fullscreen video viewport
        mPreviewImage = new ImageView(this);
        mPreviewImage.setScaleType(ImageView.ScaleType.FIT_CENTER);
        mPreviewImage.setOnTouchListener(new View.OnTouchListener() {
            @Override
            public boolean onTouch(View v, MotionEvent event) {
                return handleViewportTouch(v, event);
            }
        });
        root.addView(mPreviewImage, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        mPlaceholderText = new TextView(this);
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

        // 3. Slide-down dark-glass top control bar (HIDDEN by default; double-tap top 44dp strip to toggle)
        mControlBar = new LinearLayout(this);
        mControlBar.setOrientation(LinearLayout.HORIZONTAL);
        mControlBar.setGravity(Gravity.CENTER_VERTICAL);
        mControlBar.setPadding(dp(8), dp(8), dp(8), dp(8));
        GradientDrawable barBg = new GradientDrawable();
        barBg.setColor(BAR_BG);
        barBg.setCornerRadius(dp(16));
        barBg.setStroke(dp(1), 0x4438BDF8);
        mControlBar.setBackground(barBg);
        mControlBar.setVisibility(View.GONE);

        addBarButton(mControlBar, "返回", BTN_BG, 0x4494A3B8, TEXT_MAIN, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                resetAutoHideBar();
                sendKeyAsync(4); // KEYCODE_BACK
            }
        });
        addBarButton(mControlBar, "键盘", BTN_BG, 0x4494A3B8, TEXT_MAIN, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                hideControlBar();
                showKeyboardOverlay();
            }
        });
        addBarButton(mControlBar, "PiP", 0xFF0369A1, 0x8838BDF8, 0xFFE0F2FE, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                hideControlBar();
                handoffToPip();
            }
        });
        mBtnLock = addBarButton(mControlBar, "锁定", BTN_BG, 0x55FBBF24, 0xFFFDE68A, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                resetAutoHideBar();
                toggleHumanLock();
            }
        });
        addBarButton(mControlBar, "销毁", 0xFF7F1D1D, 0x88F87171, 0xFFFECACA, new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                hideControlBar();
                destroyThisVd();
            }
        });

        FrameLayout.LayoutParams barLp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.TOP);
        barLp.setMargins(dp(8), dp(8), dp(8), 0);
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

    private void markActive() {
        mLastActivityMs = SystemClock.uptimeMillis();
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

            float[] mapped = mapViewToVd(v, vx, vy, false);
            if (mapped == null) {
                mSwallowGesture = true;
                return true;
            }
            mTouchDown = true;
            markActive();
            mMain.removeCallbacks(mPollTick);
            mMain.post(mPollTick);
            sendTouchAsync("down", mapped[0], mapped[1]);
            return true;
        }

        if (mSwallowGesture) {
            if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
                mSwallowGesture = false;
            }
            return true;
        }

        if (action == MotionEvent.ACTION_MOVE) {
            markActive();
            if (now - mLastMoveSentMs >= MOVE_MIN_INTERVAL_MS) {
                mLastMoveSentMs = now;
                float[] mapped = mapViewToVd(v, vx, vy, true);
                if (mapped != null) {
                    sendTouchAsync("move", mapped[0], mapped[1]);
                }
            }
            return true;
        }

        if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
            mTouchDown = false;
            markActive();
            if (action == MotionEvent.ACTION_UP && mDownInTopStrip && (now - mDownTimeMs) < 300L) {
                float dx = vx - mDownX;
                float dy = vy - mDownY;
                if ((dx * dx + dy * dy) <= (tapSlop * tapSlop)) {
                    mLastTopTapUpMs = now;
                    mLastTopTapX = vx;
                    mLastTopTapY = vy;
                }
            }
            float[] mapped = mapViewToVd(v, vx, vy, true);
            if (mapped != null) {
                sendTouchAsync(action == MotionEvent.ACTION_UP ? "up" : "cancel", mapped[0], mapped[1]);
            }
            return true;
        }
        return true;
    }

    /** Exact FIT_CENTER View (vx, vy) -> logical VirtualDisplay (vdW x vdH) coordinate mapping. */
    private float[] mapViewToVd(View v, float vx, float vy, boolean clamp) {
        int vw = v.getWidth();
        int vh = v.getHeight();
        int vdW = mVdWidth;
        int vdH = mVdHeight;
        if (vw <= 0 || vh <= 0 || vdW <= 0 || vdH <= 0) return null;

        float scale = Math.min(vw / (float) vdW, vh / (float) vdH);
        float drawW = vdW * scale;
        float drawH = vdH * scale;
        float offX = (vw - drawW) * 0.5f;
        float offY = (vh - drawH) * 0.5f;

        if (!clamp) {
            if (vx < offX || vx > offX + drawW || vy < offY || vy > offY + drawH) {
                return null;
            }
        }
        float x = (vx - offX) / scale;
        float y = (vy - offY) / scale;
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

    private void sendTouchAsync(final String action, final float x, final float y) {
        final int did = mDisplayId;
        if (did <= 0) return;
        submitInput(new Runnable() {
            @Override
            public void run() {
                String payload = "{\"display_id\":" + did
                        + ",\"event\":{\"kind\":\"touch\",\"action\":" + MiniJson.quote(action)
                        + ",\"x\":" + x + ",\"y\":" + y + "}}";
                VdHostApp.ensureIpc(VdBubbleActivity.this).sendUiRpcFireAndForget("vd_input", payload);
            }
        });
    }

    private void sendKeyAsync(final int keycode) {
        final int did = mDisplayId;
        if (did <= 0) return;
        markActive();
        submitInput(new Runnable() {
            @Override
            public void run() {
                String payload = "{\"display_id\":" + did
                        + ",\"event\":{\"kind\":\"key\",\"keycode\":" + keycode + "}}";
                VdHostApp.ensureIpc(VdBubbleActivity.this).sendUiRpcFireAndForget("vd_input", payload);
            }
        });
    }

    private void sendTextPasteAsync(final String text) {
        final int did = mDisplayId;
        if (did <= 0) return;
        markActive();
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
        // Dispatch on app-scoped executor so Activity.onDestroy() never interrupts release IPC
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

    private void destroyThisVd() {
        final int did = mDisplayId;
        if (did <= 0) return;
        // Dispatch on app-scoped executor so finishAndRemoveTask()/onDestroy() never cancels destroy_vd
        VdHostApp.ensureIpc(this).destroyVdAsync(did);
        try { finishAndRemoveTask(); } catch (Throwable ignored) {}
    }

    private void handoffToPip() {
        final int did = mDisplayId;
        if (did <= 0) return;
        sendHumanReleaseAsync(did);
        // Never call finishAndRemoveTask() here: finishing an embedded Bubble TaskView activity
        // removes the Bubble from SystemUI's stack. Fresh launch auto-collapses the Bubble cleanly,
        // and in-place swap updates the already-pinned PiP window with zero flicker.
        VdPipActivity.openOrSwap(this, did, mLabel);
    }

    private void requestNextFrame() {
        if (!mVisible || mDisplayId <= 0 || mPollExec.isShutdown() || !mPollInFlight.compareAndSet(false, true)) return;
        final int targetId = mDisplayId;
        final String lastHash = mLastFrameHash;
        try {
            mPollExec.execute(new Runnable() {
                @Override
                public void run() {
                    try {
                        VdIpcServer ipc = VdHostApp.ensureIpc(VdBubbleActivity.this);
                        if (!ipc.isConnected()) {
                            showPlaceholder("守护进程未连接");
                            return;
                        }
                        Map<String, Object> req = new LinkedHashMap<String, Object>();
                        req.put("display_id", Integer.valueOf(targetId));
                        req.put("max_width", Integer.valueOf(480));
                        req.put("quality", Integer.valueOf(68));
                        if (lastHash != null && !lastHash.isEmpty()) {
                            req.put("if_none_match_hash", lastHash);
                        }
                        String respJson = ipc.callUiRpc("get_vd_frame", MiniJson.stringify(req), 2500L);
                        if (!mVisible || mDisplayId != targetId) return;
                        Map<String, Object> resp = MiniJson.parseObject(respJson);
                        if (!MiniJson.getBool(resp, "ok", false)) return;

                        Map<String, Object> data = MiniJson.getMap(resp, "data");
                        if (data == null || !MiniJson.getBool(data, "active", false)) {
                            if (mDisplayId == targetId) {
                                runOnUiThread(new Runnable() {
                                    @Override
                                    public void run() {
                                        if (mDisplayId == targetId) {
                                            try { finishAndRemoveTask(); } catch (Throwable ignored) {}
                                        }
                                    }
                                });
                            }
                            return;
                        }

                        final boolean locked = MiniJson.getBool(data, "human_locked", mHumanLocked);
                        if (locked != mHumanLocked && mDisplayId == targetId) {
                            mHumanLocked = locked;
                            runOnUiThread(new Runnable() {
                                @Override public void run() { if (mDisplayId == targetId) refreshLockUi(); }
                            });
                        }

                        final boolean blocked = MiniJson.getBool(data, "blocked", false);
                        final String reason = MiniJson.getString(data, "reason");
                        if (blocked) {
                            runOnUiThread(new Runnable() {
                                @Override
                                public void run() {
                                    if (!mVisible || mDisplayId != targetId) return;
                                    mLastFrameHash = null;
                                    showPlaceholder("敏感界面已保护" + (reason != null && !reason.isEmpty() ? " (" + reason + ")" : ""));
                                }
                            });
                            return;
                        }

                        final String newHash = MiniJson.getString(data, "frame_hash");
                        boolean unchanged = MiniJson.getBool(data, "unchanged", false);
                        if (unchanged) {
                            if (newHash != null && !newHash.isEmpty()) {
                                runOnUiThread(new Runnable() {
                                    @Override
                                    public void run() {
                                        if (mVisible && mDisplayId == targetId) {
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
                        final Bitmap bmp = BitmapFactory.decodeByteArray(bytes, 0, bytes.length);
                        if (bmp == null) return;

                        markActive();
                        runOnUiThread(new Runnable() {
                            @Override
                            public void run() {
                                if (!mVisible || mDisplayId != targetId) {
                                    if (!bmp.isRecycled()) bmp.recycle();
                                    return;
                                }
                                if (newHash != null && !newHash.isEmpty()) {
                                    mLastFrameHash = newHash;
                                }
                                Bitmap prev = mCurrentBitmap;
                                mCurrentBitmap = bmp;
                                mPreviewImage.setImageBitmap(bmp);
                                mPlaceholderText.setVisibility(View.GONE);
                                if (prev != null && prev != bmp && !prev.isRecycled()) {
                                    prev.recycle();
                                }
                            }
                        });
                    } catch (Throwable t) {
                        Log.w(TAG, "Frame poll error: " + t.getMessage());
                    } finally {
                        mPollInFlight.set(false);
                    }
                }
            });
        } catch (RejectedExecutionException ignored) {
            mPollInFlight.set(false);
        }
    }

    private void showPlaceholder(final String msg) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (mPreviewImage != null) mPreviewImage.setImageBitmap(null);
                if (mCurrentBitmap != null && !mCurrentBitmap.isRecycled()) {
                    mCurrentBitmap.recycle();
                    mCurrentBitmap = null;
                }
                if (mPlaceholderText != null) {
                    mPlaceholderText.setText(msg);
                    mPlaceholderText.setVisibility(View.VISIBLE);
                }
            }
        });
    }
}
