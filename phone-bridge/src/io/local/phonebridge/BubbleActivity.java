package io.local.phonebridge;

import android.app.Activity;
import android.content.Intent;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.drawable.GradientDrawable;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Base64;
import android.util.Log;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsetsController;
import android.widget.FrameLayout;
import android.widget.HorizontalScrollView;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.TextView;

import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * Lightweight native Android floating Bubble collaboration console (zero WebView RAM overhead).
 * Polls `ui_rpc` `get_vd_frame` at ~4 FPS ONLY while resumed & visible.
 * Hands off cleanly to sibling PipPreviewActivity (BAL_ALLOW_VISIBLE_WINDOW) on "画中画".
 */
public final class BubbleActivity extends Activity {
    private static final String TAG = "LocalBridgeBubbleUi";
    private static final int OBSIDIAN_BG = 0xFF090D16;
    private static final int SURFACE_BG = 0xFF131B2E;
    private static final int TEXT_MAIN = 0xFFF1F5F9;
    private static final int TEXT_MUTED = 0xFF94A3B8;
    private static final int ACCENT_CYAN = 0xFF38BDF8;
    private static final int DANGER_BG = 0xFF7F1D1D;
    private static final int DANGER_TEXT = 0xFFFECACA;
    private static final long POLL_INTERVAL_MS = 250L;

    private static volatile BubbleActivity sInstance;

    private final Handler mMain = new Handler(Looper.getMainLooper());
    private final ExecutorService mExec = Executors.newSingleThreadExecutor();
    private final AtomicBoolean mPollInFlight = new AtomicBoolean(false);

    private volatile boolean mVisible = false;
    private volatile int mSelectedDisplayId = -1;
    private List<BubbleManager.VdSummary> mDisplays = new ArrayList<BubbleManager.VdSummary>();
    private Bitmap mCurrentBitmap;

    private TextView mHeaderSub;
    private HorizontalScrollView mSwitcherScroll;
    private LinearLayout mSwitcherRow;
    private ImageView mPreviewImage;
    private TextView mPlaceholderText;

    private final Runnable mPollTick = new Runnable() {
        @Override
        public void run() {
            if (!mVisible) return;
            requestNextFrame();
            mMain.postDelayed(this, POLL_INTERVAL_MS);
        }
    };

    public static void finishIfRunning() {
        final BubbleActivity cur = sInstance;
        if (cur != null) {
            cur.runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    try { cur.finishAndRemoveTask(); } catch (Throwable ignored) {}
                }
            });
        }
    }

    public static void notifyDisplaysUpdated(final List<BubbleManager.VdSummary> displays) {
        final BubbleActivity cur = sInstance;
        if (cur != null) {
            cur.runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    cur.applyDisplayList(displays);
                }
            });
        }
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        sInstance = this;
        configureObsidianWindow();
        BridgeApp.ensureIpc(this);

        int reqId = getIntent() != null ? getIntent().getIntExtra("display_id", -1) : -1;
        if (reqId > 0) {
            mSelectedDisplayId = reqId;
        } else {
            int pref = BubbleManager.get(this).getPreferredDisplayId();
            if (pref > 0) mSelectedDisplayId = pref;
        }

        setContentView(buildUi());
        applyDisplayList(BubbleManager.get(this).getActiveDisplays());
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        int reqId = intent != null ? intent.getIntExtra("display_id", -1) : -1;
        if (reqId > 0) {
            mSelectedDisplayId = reqId;
            rebuildSwitcherChips();
            requestNextFrame();
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        sInstance = this;
        mVisible = true;
        applyDisplayList(BubbleManager.get(this).getActiveDisplays());
        mMain.removeCallbacksAndMessages(null);
        mMain.post(mPollTick);
    }

    @Override
    protected void onPause() {
        mVisible = false;
        mMain.removeCallbacksAndMessages(null);
        super.onPause();
    }

    @Override
    protected void onDestroy() {
        mVisible = false;
        mMain.removeCallbacksAndMessages(null);
        mExec.shutdownNow();
        if (sInstance == this) sInstance = null;
        if (mPreviewImage != null) {
            mPreviewImage.setImageBitmap(null);
        }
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

    private View buildUi() {
        LinearLayout root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(OBSIDIAN_BG);
        root.setPadding(24, 24, 24, 24);

        // 1. Top bar: Title/sub + "画中画" + "静默关闭"
        LinearLayout topBar = new LinearLayout(this);
        topBar.setOrientation(LinearLayout.HORIZONTAL);
        topBar.setGravity(Gravity.CENTER_VERTICAL);

        LinearLayout titleCol = new LinearLayout(this);
        titleCol.setOrientation(LinearLayout.VERTICAL);
        TextView title = new TextView(this);
        title.setText("棱镜 · 副屏控制台");
        title.setTextColor(TEXT_MAIN);
        title.setTextSize(15f);
        title.setSingleLine(true);
        titleCol.addView(title);

        mHeaderSub = new TextView(this);
        mHeaderSub.setText("同步副屏状态...");
        mHeaderSub.setTextColor(TEXT_MUTED);
        mHeaderSub.setTextSize(11.5f);
        mHeaderSub.setSingleLine(true);
        titleCol.addView(mHeaderSub);

        LinearLayout.LayoutParams titleLp = new LinearLayout.LayoutParams(
                0, ViewGroup.LayoutParams.WRAP_CONTENT, 1.0f);
        topBar.addView(titleCol, titleLp);

        TextView btnPip = makePillButton("画中画", 0xFF0369A1, 0xFF38BDF8, 0xFFE0F2FE);
        btnPip.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                openSiblingPip();
            }
        });
        LinearLayout.LayoutParams pipLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        pipLp.setMargins(12, 0, 0, 0);
        topBar.addView(btnPip, pipLp);

        TextView btnMute = makePillButton("静默关闭", SURFACE_BG, 0x4094A3B8, TEXT_MUTED);
        btnMute.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                BubbleManager.get(BubbleActivity.this).muteCurrentSession();
                finishAndRemoveTask();
            }
        });
        LinearLayout.LayoutParams muteLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        muteLp.setMargins(10, 0, 0, 0);
        topBar.addView(btnMute, muteLp);

        root.addView(topBar, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));

        // 2. Multi-VD switcher row (shown when >1 VD active)
        mSwitcherScroll = new HorizontalScrollView(this);
        mSwitcherScroll.setHorizontalScrollBarEnabled(false);
        mSwitcherScroll.setVisibility(View.GONE);
        mSwitcherRow = new LinearLayout(this);
        mSwitcherRow.setOrientation(LinearLayout.HORIZONTAL);
        mSwitcherRow.setPadding(0, 14, 0, 4);
        mSwitcherScroll.addView(mSwitcherRow);
        root.addView(mSwitcherScroll, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));

        // 3. Center live preview card (weight=1)
        FrameLayout previewBox = new FrameLayout(this);
        GradientDrawable boxBg = new GradientDrawable();
        boxBg.setColor(0xFF050811);
        boxBg.setCornerRadius(24f);
        boxBg.setStroke(2, 0x3338BDF8);
        previewBox.setBackground(boxBg);
        previewBox.setPadding(8, 8, 8, 8);

        mPreviewImage = new ImageView(this);
        mPreviewImage.setScaleType(ImageView.ScaleType.FIT_CENTER);
        previewBox.addView(mPreviewImage, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        mPlaceholderText = new TextView(this);
        mPlaceholderText.setText("正在获取后台副屏画面...");
        mPlaceholderText.setTextColor(TEXT_MUTED);
        mPlaceholderText.setTextSize(13f);
        mPlaceholderText.setGravity(Gravity.CENTER);
        mPlaceholderText.setPadding(24, 24, 24, 24);
        previewBox.addView(mPlaceholderText, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT, Gravity.CENTER));

        LinearLayout.LayoutParams prevLp = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, 0, 1.0f);
        prevLp.setMargins(0, 16, 0, 16);
        root.addView(previewBox, prevLp);

        // 4. Bottom control bar: "销毁此副屏" + "暂停远程操控"
        LinearLayout bottomBar = new LinearLayout(this);
        bottomBar.setOrientation(LinearLayout.HORIZONTAL);

        TextView btnDestroy = makePillButton("销毁此副屏", SURFACE_BG, 0x55818CF8, 0xFFC7D2FE);
        btnDestroy.setGravity(Gravity.CENTER);
        btnDestroy.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                destroySelectedVd();
            }
        });
        LinearLayout.LayoutParams dLp = new LinearLayout.LayoutParams(
                0, ViewGroup.LayoutParams.WRAP_CONTENT, 1.0f);
        dLp.setMargins(0, 0, 10, 0);
        bottomBar.addView(btnDestroy, dLp);

        TextView btnPause = makePillButton("暂停远程操控", DANGER_BG, 0x88F87171, DANGER_TEXT);
        btnPause.setGravity(Gravity.CENTER);
        btnPause.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                emergencyPauseAct();
            }
        });
        LinearLayout.LayoutParams pLp = new LinearLayout.LayoutParams(
                0, ViewGroup.LayoutParams.WRAP_CONTENT, 1.0f);
        pLp.setMargins(10, 0, 0, 0);
        bottomBar.addView(btnPause, pLp);

        root.addView(bottomBar, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));

        return root;
    }

    private TextView makePillButton(String label, int fillColor, int strokeColor, int textColor) {
        TextView tv = new TextView(this);
        tv.setText(label);
        tv.setTextColor(textColor);
        tv.setTextSize(12.5f);
        tv.setGravity(Gravity.CENTER);
        tv.setPadding(24, 14, 24, 14);
        GradientDrawable bg = new GradientDrawable();
        bg.setColor(fillColor);
        bg.setCornerRadius(28f);
        bg.setStroke(2, strokeColor);
        tv.setBackground(bg);
        return tv;
    }

    private void applyDisplayList(List<BubbleManager.VdSummary> displays) {
        mDisplays = displays != null ? new ArrayList<BubbleManager.VdSummary>(displays) : new ArrayList<BubbleManager.VdSummary>();
        boolean foundSelected = false;
        for (int i = 0; i < mDisplays.size(); i++) {
            if (mDisplays.get(i).displayId == mSelectedDisplayId) {
                foundSelected = true;
                break;
            }
        }
        if (!foundSelected) {
            mSelectedDisplayId = mDisplays.isEmpty() ? -1 : mDisplays.get(0).displayId;
        }
        rebuildSwitcherChips();
        updateHeaderSubtitle(null);
    }

    private void rebuildSwitcherChips() {
        if (mSwitcherRow == null || mSwitcherScroll == null) return;
        mSwitcherRow.removeAllViews();
        if (mDisplays.size() <= 1) {
            mSwitcherScroll.setVisibility(View.GONE);
            return;
        }
        mSwitcherScroll.setVisibility(View.VISIBLE);
        for (int i = 0; i < mDisplays.size(); i++) {
            final BubbleManager.VdSummary d = mDisplays.get(i);
            boolean active = d.displayId == mSelectedDisplayId;
            TextView chip = makePillButton(
                    "#" + d.displayId + " " + d.name,
                    active ? 0x3338BDF8 : SURFACE_BG,
                    active ? ACCENT_CYAN : 0x3394A3B8,
                    active ? 0xFFE0F2FE : TEXT_MUTED);
            chip.setPadding(20, 10, 20, 10);
            chip.setOnClickListener(new View.OnClickListener() {
                @Override
                public void onClick(View v) {
                    mSelectedDisplayId = d.displayId;
                    BubbleManager.get(BubbleActivity.this).setPreferredDisplayId(d.displayId);
                    rebuildSwitcherChips();
                    updateHeaderSubtitle(null);
                    requestNextFrame();
                }
            });
            LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
            lp.setMargins(0, 0, 10, 0);
            mSwitcherRow.addView(chip, lp);
        }
    }

    private void updateHeaderSubtitle(String overridePkg) {
        if (mHeaderSub == null) return;
        if (mSelectedDisplayId <= 0) {
            mHeaderSub.setText("当前无活跃后台副屏");
            return;
        }
        String name = "default";
        String pkg = overridePkg != null ? overridePkg : "";
        for (int i = 0; i < mDisplays.size(); i++) {
            BubbleManager.VdSummary d = mDisplays.get(i);
            if (d.displayId == mSelectedDisplayId) {
                name = d.name;
                if (pkg.isEmpty()) pkg = d.foregroundPkg;
                break;
            }
        }
        mHeaderSub.setText("ID #" + mSelectedDisplayId + " · " + name + (pkg.isEmpty() ? "" : " · " + pkg));
    }

    private void requestNextFrame() {
        if (!mVisible || !mPollInFlight.compareAndSet(false, true)) return;
        final int targetId = mSelectedDisplayId;
        mExec.execute(new Runnable() {
            @Override
            public void run() {
                try {
                    BridgeIpcServer ipc = BridgeApp.ensureIpc(BubbleActivity.this);
                    if (!ipc.isConnected()) {
                        showPlaceholderOnUi("守护进程未连接");
                        return;
                    }
                    Map<String, Object> req = new LinkedHashMap<String, Object>();
                    if (targetId > 0) req.put("display_id", Integer.valueOf(targetId));
                    req.put("max_width", Integer.valueOf(420));
                    req.put("quality", Integer.valueOf(60));
                    String respJson = ipc.callUiRpc("get_vd_frame", MiniJson.stringify(req));
                    Map<String, Object> resp = MiniJson.parseObject(respJson);
                    if (!MiniJson.getBool(resp, "ok", false)) {
                        showPlaceholderOnUi("帧获取失败: " + MiniJson.getString(resp, "error"));
                        return;
                    }
                    Map<String, Object> data = MiniJson.getMap(resp, "data");
                    if (data == null || !MiniJson.getBool(data, "active", false)) {
                        runOnUiThread(new Runnable() {
                            @Override
                            public void run() {
                                applyDisplayList(new ArrayList<BubbleManager.VdSummary>());
                                clearImage("当前无运行中的后台副屏");
                            }
                        });
                        return;
                    }

                    final List<BubbleManager.VdSummary> freshDisplays =
                            BubbleManager.parseDisplayList(MiniJson.getList(data, "displays"));
                    final int respDid = MiniJson.getInt(data, "display_id", targetId);
                    final String respPkg = MiniJson.getString(data, "foreground_pkg");
                    final boolean blocked = MiniJson.getBool(data, "blocked", false);
                    final String reason = MiniJson.getString(data, "reason");
                    final String jpegB64 = MiniJson.getString(data, "jpeg_base64");

                    Bitmap decoded = null;
                    if (!blocked && jpegB64 != null && !jpegB64.isEmpty()) {
                        byte[] bytes = Base64.decode(jpegB64, Base64.DEFAULT);
                        decoded = BitmapFactory.decodeByteArray(bytes, 0, bytes.length);
                    }
                    final Bitmap finalBmp = decoded;
                    runOnUiThread(new Runnable() {
                        @Override
                        public void run() {
                            if (!mVisible) {
                                if (finalBmp != null && !finalBmp.isRecycled()) finalBmp.recycle();
                                return;
                            }
                            if (!freshDisplays.isEmpty()) {
                                mDisplays = freshDisplays;
                                if (mSelectedDisplayId <= 0 && respDid > 0) {
                                    mSelectedDisplayId = respDid;
                                }
                                rebuildSwitcherChips();
                            } else if (respDid > 0 && mSelectedDisplayId <= 0) {
                                mSelectedDisplayId = respDid;
                            }
                            updateHeaderSubtitle(respPkg);
                            if (blocked) {
                                if (finalBmp != null && !finalBmp.isRecycled()) finalBmp.recycle();
                                clearImage("敏感界面已保护" + (reason != null && !reason.isEmpty() ? "\n(" + reason + ")" : ""));
                            } else if (finalBmp != null) {
                                Bitmap prev = mCurrentBitmap;
                                mCurrentBitmap = finalBmp;
                                mPreviewImage.setImageBitmap(finalBmp);
                                mPlaceholderText.setVisibility(View.GONE);
                                if (prev != null && prev != finalBmp && !prev.isRecycled()) {
                                    prev.recycle();
                                }
                            } else {
                                clearImage("等待副屏渲染首帧...");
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
    }

    private void showPlaceholderOnUi(final String msg) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                clearImage(msg);
            }
        });
    }

    private void clearImage(String placeholder) {
        if (mPreviewImage != null) mPreviewImage.setImageBitmap(null);
        if (mCurrentBitmap != null && !mCurrentBitmap.isRecycled()) {
            mCurrentBitmap.recycle();
            mCurrentBitmap = null;
        }
        if (mPlaceholderText != null) {
            mPlaceholderText.setText(placeholder);
            mPlaceholderText.setVisibility(View.VISIBLE);
        }
    }

    private void openSiblingPip() {
        try {
            Intent i = new Intent(this, PipPreviewActivity.class);
            i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            i.putExtra("enter_pip", true);
            if (mSelectedDisplayId > 0) {
                i.putExtra("display_id", mSelectedDisplayId);
            }
            startActivity(i);
        } catch (Throwable t) {
            Log.w(TAG, "Failed launching PipPreviewActivity: " + t.getMessage());
        }
    }

    private void destroySelectedVd() {
        final int targetId = mSelectedDisplayId;
        mExec.execute(new Runnable() {
            @Override
            public void run() {
                BridgeIpcServer ipc = BridgeApp.ensureIpc(BubbleActivity.this);
                Map<String, Object> req = new LinkedHashMap<String, Object>();
                if (targetId > 0) {
                    req.put("display_id", Integer.valueOf(targetId));
                } else {
                    req.put("all", Boolean.TRUE);
                }
                ipc.callUiRpc("destroy_vd", MiniJson.stringify(req));
                runOnUiThread(new Runnable() {
                    @Override
                    public void run() {
                        requestNextFrame();
                    }
                });
            }
        });
    }

    private void emergencyPauseAct() {
        mExec.execute(new Runnable() {
            @Override
            public void run() {
                BubbleManager.pauseRemoteActuationPreserveFlags(BubbleActivity.this);
                BubbleManager.get(BubbleActivity.this).cancelBubbleNotification();
                runOnUiThread(new Runnable() {
                    @Override
                    public void run() {
                        finishAndRemoveTask();
                    }
                });
            }
        });
    }
}
