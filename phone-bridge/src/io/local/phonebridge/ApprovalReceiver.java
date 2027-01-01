package io.local.phonebridge;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;

/** Private, explicit target. The daemon can wake Manager without granting anything. */
public final class ApprovalReceiver extends BroadcastReceiver {
    static final String WAKE = "io.local.phonebridge.REVIEW_PENDING";
    static final String ALLOW = "io.local.phonebridge.ALLOW_SESSION";
    static final String ALLOW_ONCE = "io.local.phonebridge.ALLOW_ONCE";
    static final String DENY = "io.local.phonebridge.DENY";
    static final String WATCH = "io.local.phonebridge.TAKE_WITH_VIEWER";
    static final String TAKE = "io.local.phonebridge.TAKE_DISPLAY";
    static final String HAND_BACK = "io.local.phonebridge.HAND_BACK_DISPLAY";

    @Override public void onReceive(Context context, Intent intent) {
        String action = intent.getAction();
        if (!WAKE.equals(action) && !ALLOW.equals(action)
                && !ALLOW_ONCE.equals(action) && !DENY.equals(action) && !TAKE.equals(action)
                && !WATCH.equals(action) && !HAND_BACK.equals(action)) return;
        if (intent.getStringExtra("duration") != null) return; // retired notification action
        BridgeIpcServer ipc = BridgeApp.ensureIpc(context);
        PendingResult pending = goAsync();
        ipc.approvals.handle(ipc, action, intent.getStringExtra("request"), pending);
    }
}
