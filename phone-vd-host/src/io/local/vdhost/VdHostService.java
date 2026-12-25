package io.local.vdhost;

import android.app.Service;
import android.content.Intent;
import android.os.IBinder;
import android.util.Log;

/**
 * Lightweight daemon wakeup entry point (`am start-service -n io.local.vdhost/.VdHostService`).
 * Does NOT post any permanent foreground notification; simply ensures VdIpcServer is listening.
 */
public final class VdHostService extends Service {
    private static final String TAG = "VdHostService";

    @Override
    public void onCreate() {
        super.onCreate();
        VdHostApp.ensureIpc(this);
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        VdHostApp.ensureIpc(this);
        Log.i(TAG, "VdHostService awake flavor=" + BuildFlavor.NAME);
        return START_NOT_STICKY;
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
