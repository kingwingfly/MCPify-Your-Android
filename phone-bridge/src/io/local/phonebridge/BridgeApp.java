package io.local.phonebridge;

import android.app.Application;
import android.content.Context;
import android.util.Log;

import java.util.Map;

public final class BridgeApp extends Application {
    private static final String TAG = "LocalBridge";
    private static volatile BridgeIpcServer sIpc;

    @Override
    public void onCreate() {
        super.onCreate();
        ensureIpc(this);
    }

    public static BridgeIpcServer ensureIpc(Context ctx) {
        BridgeIpcServer cur = sIpc;
        if (cur != null) return cur;
        synchronized (BridgeApp.class) {
            if (sIpc == null) {
                Context appCtx = ctx.getApplicationContext();
                if (appCtx == null) appCtx = ctx;
                final BubbleManager bm = BubbleManager.get(appCtx);
                sIpc = new BridgeIpcServer(appCtx);
                sIpc.setVdStateListener(new BridgeIpcServer.VdStateListener() {
                    @Override
                    public void onVdStateEvent(Map<String, Object> msg) {
                        bm.onVdStateEvent(msg);
                    }

                    @Override
                    public void onDaemonDisconnected() {
                        bm.onDaemonDisconnected();
                    }
                });
                sIpc.start();
                Log.i(TAG, "BridgeApp IPC started flavor=" + BuildFlavor.NAME);
            }
            return sIpc;
        }
    }

    public static BridgeIpcServer getIpc() {
        return sIpc;
    }
}
