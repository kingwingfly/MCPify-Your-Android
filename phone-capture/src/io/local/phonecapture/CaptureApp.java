package io.local.phonecapture;

import io.local.phonebridge.BuildFlavor;

import android.app.Application;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.util.Log;

public final class CaptureApp extends Application {
    private static final String TAG = "PhoneCapture";
    private static final String WHITELIST_CHANGED = "android.os.action.POWER_SAVE_WHITELIST_CHANGED";
    private static volatile CaptureIpc sIpc;

    @Override
    public void onCreate() {
        super.onCreate();
        CaptureIpc ipc = ensureIpc(this);
        // Settings can change without the listener rebinding. Use the broadcast
        // only as a prompt to query our own PowerManager state again.
        try {
            registerReceiver(new BroadcastReceiver() {
                @Override public void onReceive(Context context, Intent intent) {
                    if (WHITELIST_CHANGED.equals(intent.getAction())) ipc.statusChanged();
                }
            }, new IntentFilter(WHITELIST_CHANGED), Context.RECEIVER_NOT_EXPORTED);
        } catch (SecurityException e) {
            Log.w(TAG, "Battery change receiver unavailable, will refresh on reconnect");
        }
    }

    public static CaptureIpc ensureIpc(Context ctx) {
        CaptureIpc cur = sIpc;
        if (cur != null) return cur;
        synchronized (CaptureApp.class) {
            if (sIpc == null) {
                Context appCtx = ctx.getApplicationContext();
                if (appCtx == null) appCtx = ctx;
                sIpc = new CaptureIpc(appCtx);
                sIpc.start();
                Log.i(TAG, "CaptureApp IPC started flavor=" + BuildFlavor.NAME);
            }
            return sIpc;
        }
    }

    public static CaptureIpc getIpc() {
        return sIpc;
    }
}
