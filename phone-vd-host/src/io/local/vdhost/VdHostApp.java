package io.local.vdhost;

import android.app.Application;
import android.content.Context;
import android.util.Log;

import java.util.Map;

public final class VdHostApp extends Application {
    private static final String TAG = "VdHostApp";
    private static volatile VdIpcServer sIpc;

    @Override
    public void onCreate() {
        super.onCreate();
        ensureIpc(this);
    }

    public static VdIpcServer ensureIpc(Context ctx) {
        VdIpcServer cur = sIpc;
        if (cur != null) return cur;
        synchronized (VdHostApp.class) {
            if (sIpc == null) {
                Context appCtx = ctx.getApplicationContext();
                if (appCtx == null) appCtx = ctx;
                final VdBubbleManager bm = VdBubbleManager.get(appCtx);
                sIpc = new VdIpcServer(appCtx);
                sIpc.setVdStateListener(new VdIpcServer.VdStateListener() {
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
                Log.i(TAG, "VdHostApp IPC started flavor=" + BuildFlavor.NAME);
            }
            return sIpc;
        }
    }

    public static VdIpcServer getIpc() {
        return sIpc;
    }
}
