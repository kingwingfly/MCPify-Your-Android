package io.local.vdhost;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.util.Log;

/**
 * Non-exported receiver for Android 17 Bubble & Notification dismissal deleteIntents:
 * - ACTION_BUBBLE_DELETED: fired by BubbleMetadata.Builder.setDeleteIntent() on swipe-to-X
 *   and Manage -> Dismiss bubble.
 * - ACTION_NOTIF_DELETED: fired by Notification.Builder.setDeleteIntent() on Manage -> Don't bubble
 *   conversation or notification shade clear.
 *
 * Delegates directly to VdBubbleManager.onUserBubbleDismissed() to clean up overflow notifications,
 * dynamic shortcuts, orphaned disabled conversation child channels, Bubble/PiP UI, and destroy
 * the corresponding VirtualDisplay with remove_task=true.
 */
public final class VdBubbleDismissReceiver extends BroadcastReceiver {
    private static final String TAG = "VdBubbleDismissRx";
    public static final String ACTION_BUBBLE_DELETED = "io.local.vdhost.action.BUBBLE_DELETED";
    public static final String ACTION_NOTIF_DELETED = "io.local.vdhost.action.NOTIF_DELETED";

    @Override
    public void onReceive(Context context, Intent intent) {
        if (context == null || intent == null) return;
        String action = intent.getAction();
        int displayId = intent.getIntExtra("display_id", -1);
        Log.i(TAG, "onReceive action=" + action + " displayId=" + displayId);
        if (displayId <= 0) return;

        if (ACTION_BUBBLE_DELETED.equals(action)) {
            VdBubbleManager.get(context).onUserBubbleDismissed(displayId, "bubble_deleted");
        } else if (ACTION_NOTIF_DELETED.equals(action)) {
            VdBubbleManager.get(context).onUserBubbleDismissed(displayId, "notif_deleted");
        }
    }
}
