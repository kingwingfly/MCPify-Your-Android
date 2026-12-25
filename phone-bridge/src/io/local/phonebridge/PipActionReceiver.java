package io.local.phonebridge;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.util.Log;

import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * Non-exported BroadcastReceiver handling native PiP RemoteAction clicks:
 * - ACTION_EXPAND_BUBBLE ("返回控制台"): auto-expands Bubble console and closes PiP.
 * - ACTION_PAUSE_ALL ("暂停/关闭"): immediately sets act_paused=true (destroying all VDs) and closes PiP.
 */
public final class PipActionReceiver extends BroadcastReceiver {
    private static final String TAG = "LocalBridgePipAct";
    public static final String ACTION_EXPAND_BUBBLE = "io.local.phonebridge.ACTION_EXPAND_BUBBLE";
    public static final String ACTION_PAUSE_ALL = "io.local.phonebridge.ACTION_PAUSE_ALL";

    private static final ExecutorService EXEC = Executors.newSingleThreadExecutor();

    @Override
    public void onReceive(final Context context, Intent intent) {
        String action = intent != null ? intent.getAction() : "";
        Log.i(TAG, "PiP RemoteAction received: " + action);
        if (ACTION_EXPAND_BUBBLE.equals(action)) {
            int did = PipPreviewActivity.getActiveDisplayId();
            BubbleManager.get(context).expandBubbleFromPip(did);
        } else if (ACTION_PAUSE_ALL.equals(action)) {
            BubbleManager.get(context).cancelBubbleNotification();
            PipPreviewActivity.finishIfRunning();
            BubbleActivity.finishIfRunning();
            final Context appCtx = context.getApplicationContext() != null ? context.getApplicationContext() : context;
            EXEC.execute(new Runnable() {
                @Override
                public void run() {
                    try {
                        BubbleManager.pauseRemoteActuationPreserveFlags(appCtx);
                    } catch (Throwable t) {
                        Log.w(TAG, "Failed pausing remote actuation from PiP: " + t.getMessage());
                    }
                }
            });
        }
    }
}
