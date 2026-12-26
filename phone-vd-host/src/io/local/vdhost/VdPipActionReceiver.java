package io.local.vdhost;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.util.Log;

/**
 * Non-exported receiver for native PiP RemoteAction buttons:
 * - ACTION_EXPAND_BUBBLE ("返回控制"): expands the exact VD's Bubble and closes PiP.
 * - ACTION_DESTROY_VD ("关闭此副屏"): destroys ONLY the currently viewed VirtualDisplay
 *   (with remove_task=true so the VD's app task is cleanly terminated too).
 */
public final class VdPipActionReceiver extends BroadcastReceiver {
    private static final String TAG = "VdHostPipAction";
    public static final String ACTION_EXPAND_BUBBLE = "io.local.vdhost.action.EXPAND_BUBBLE";
    public static final String ACTION_DESTROY_VD = "io.local.vdhost.action.DESTROY_VD";

    @Override
    public void onReceive(final Context context, Intent intent) {
        if (intent == null) return;
        String action = intent.getAction();
        final int displayId = intent.getIntExtra("display_id", VdPipActivity.getActiveDisplayId());
        Log.i(TAG, "onReceive action=" + action + " displayId=" + displayId);

        if (ACTION_EXPAND_BUBBLE.equals(action)) {
            VdBubbleManager.get(context).expandBubble(displayId);
            VdPipActivity.finishQuietly();
        } else if (ACTION_DESTROY_VD.equals(action) && displayId > 0) {
            VdHostApp.ensureIpc(context).destroyVdAsync(displayId, true);
            if (VdPipActivity.getActiveDisplayId() == displayId) {
                VdPipActivity.finishQuietly();
            }
        }
    }
}
