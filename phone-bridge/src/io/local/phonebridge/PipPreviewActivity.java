package io.local.phonebridge;

import android.app.Activity;
import android.app.PendingIntent;
import android.app.PictureInPictureParams;
import android.app.RemoteAction;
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
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * Sibling singleTask Activity (`taskAffinity=".pip"`, `excludeFromRecents=true`) for
 * native Android 17 9:19 portrait Picture-in-Picture live VirtualDisplay preview.
 *
 * NOTE on Android PiP lifecycle: in PiP mode an Activity stays between onStart() and onStop()
 * (it receives onPause() upon entering PiP!), so frame polling runs strictly between onStart()
 * and onStop() and terminates immediately on onStop()/onDestroy().
 */
public final class PipPreviewActivity extends Activity {
    private static final String TAG = "LocalBridgePip";
    private static final int OBSIDIAN_BG = 0xFF090D16;
    private static final long POLL_INTERVAL_MS = 250L;

    private static volatile PipPreviewActivity sInstance;

    private final Handler mMain = new Handler(Looper.getMainLooper());
    private final ExecutorService mExec = Executors.newSingleThreadExecutor();
    private final AtomicBoolean mPollInFlight = new AtomicBoolean(false);

    private volatile boolean mStarted = false;
    private volatile boolean mWantPip = true;
    private volatile boolean mClosingOrHandled = false;
    private boolean mPendingExpandFromPip = false;
    private volatile int mDisplayId = -1;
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

    public static void finishIfRunning() {
        final PipPreviewActivity cur = sInstance;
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

    public static void notifyDisplaysUpdated(final List<BubbleManager.VdSummary> displays) {
        final PipPreviewActivity cur = sInstance;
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
                boolean exists = false;
                for (int i = 0; i < displays.size(); i++) {
                    if (displays.get(i).displayId == cur.mDisplayId) {
                        exists = true;
                        break;
                    }
                }
                if (!exists) {
                    cur.mDisplayId = displays.get(0).displayId;
                }
            }
        });
    }

    public static int getActiveDisplayId() {
        PipPreviewActivity cur = sInstance;
        return cur != null ? cur.mDisplayId : -1;
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        sInstance = this;
        BridgeApp.ensureIpc(this);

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
        mStatusText.setText("棱镜副屏");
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
        parseIntent(intent);
    }

    private void parseIntent(Intent intent) {
        if (intent != null) {
            mWantPip = intent.getBooleanExtra("enter_pip", true);
            int did = intent.getIntExtra("display_id", -1);
            if (did > 0) mDisplayId = did;
        }
        if (mDisplayId <= 0) {
            int pref = BubbleManager.get(this).getPreferredDisplayId();
            if (pref > 0) mDisplayId = pref;
        }
    }

    @Override
    protected void onStart() {
        super.onStart();
        sInstance = this;
        mStarted = true;
        mMain.removeCallbacksAndMessages(null);
        mMain.post(mPollTick);
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (mPendingExpandFromPip) {
            mPendingExpandFromPip = false;
            if (!mClosingOrHandled && !isFinishing() && !isDestroyed()) {
                mClosingOrHandled = true;
                BubbleManager.get(this).expandBubbleFromPip(mDisplayId);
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
            }, 150L);
        }
    }

    @Override
    public void onPictureInPictureModeChanged(boolean isInPip, Configuration newConfig) {
        Log.i(TAG, "onPictureInPictureModeChanged isInPip=" + isInPip + " closing=" + mClosingOrHandled);
        if (!isInPip && !mClosingOrHandled && !isFinishing() && !isDestroyed()) {
            // Defer handoff to onResume(): genuine PiP-expand triggers onResume(), while
            // drag-to-dismiss or finishAndRemoveTask() goes straight to onStop() without onResume().
            mPendingExpandFromPip = true;
        }
    }

    @Override
    protected void onStop() {
        mStarted = false;
        mPendingExpandFromPip = false;
        mMain.removeCallbacksAndMessages(null);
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
        Intent expandIntent = new Intent(this, PipActionReceiver.class)
                .setAction(PipActionReceiver.ACTION_EXPAND_BUBBLE);
        PendingIntent expandPi = PendingIntent.getBroadcast(
                this, 201, expandIntent, PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);

        Intent pauseIntent = new Intent(this, PipActionReceiver.class)
                .setAction(PipActionReceiver.ACTION_PAUSE_ALL);
        PendingIntent pausePi = PendingIntent.getBroadcast(
                this, 202, pauseIntent, PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);

        List<RemoteAction> actions = new ArrayList<RemoteAction>();
        actions.add(new RemoteAction(
                BubbleManager.makeAccentActionIcon(0xFF38BDF8),
                "返回控制台",
                "返回控制台",
                expandPi));
        actions.add(new RemoteAction(
                BubbleManager.makeAccentActionIcon(0xFFF87171),
                "暂停/关闭",
                "暂停/关闭",
                pausePi));

        return new PictureInPictureParams.Builder()
                .setAspectRatio(new Rational(9, 19))
                .setActions(actions)
                .setTitle("棱镜画中画")
                .build();
    }

    private void requestNextFrame() {
        if (!mStarted || !mPollInFlight.compareAndSet(false, true)) return;
        final int targetId = mDisplayId;
        mExec.execute(new Runnable() {
            @Override
            public void run() {
                try {
                    BridgeIpcServer ipc = BridgeApp.ensureIpc(PipPreviewActivity.this);
                    if (!ipc.isConnected()) {
                        finishOnUi();
                        return;
                    }
                    Map<String, Object> req = new LinkedHashMap<String, Object>();
                    if (targetId > 0) req.put("display_id", Integer.valueOf(targetId));
                    req.put("max_width", Integer.valueOf(360));
                    req.put("quality", Integer.valueOf(58));
                    String respJson = ipc.callUiRpc("get_vd_frame", MiniJson.stringify(req));
                    Map<String, Object> resp = MiniJson.parseObject(respJson);
                    if (!MiniJson.getBool(resp, "ok", false)) return;

                    Map<String, Object> data = MiniJson.getMap(resp, "data");
                    if (data == null || !MiniJson.getBool(data, "active", false)) {
                        finishOnUi();
                        return;
                    }
                    int respDid = MiniJson.getInt(data, "display_id", targetId);
                    if (respDid > 0) mDisplayId = respDid;

                    final boolean blocked = MiniJson.getBool(data, "blocked", false);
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
                            if (!mStarted) {
                                if (finalBmp != null && !finalBmp.isRecycled()) finalBmp.recycle();
                                return;
                            }
                            if (blocked) {
                                if (finalBmp != null && !finalBmp.isRecycled()) finalBmp.recycle();
                                mImageView.setImageBitmap(null);
                                if (mCurrentBitmap != null && !mCurrentBitmap.isRecycled()) {
                                    mCurrentBitmap.recycle();
                                    mCurrentBitmap = null;
                                }
                                mStatusText.setText("敏感界面已保护");
                                mStatusText.setVisibility(View.VISIBLE);
                            } else if (finalBmp != null) {
                                Bitmap prev = mCurrentBitmap;
                                mCurrentBitmap = finalBmp;
                                mImageView.setImageBitmap(finalBmp);
                                mStatusText.setVisibility(View.GONE);
                                if (prev != null && prev != finalBmp && !prev.isRecycled()) {
                                    prev.recycle();
                                }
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
    }

    private void finishOnUi() {
        mClosingOrHandled = true;
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                mPendingExpandFromPip = false;
                try { finishAndRemoveTask(); } catch (Throwable ignored) {}
            }
        });
    }
}
