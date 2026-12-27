package io.local.phonebridge;

import android.app.Application;
import android.app.UiModeManager;
import android.content.Context;
import android.util.Log;

public final class BridgeApp extends Application {
    private static final String TAG = "LocalBridge";
    static final String UI_PREFS = "prism_ui_prefs";
    static final String THEME_MODE = "theme_mode";
    private static volatile BridgeIpcServer sIpc;

    @Override
    public void onCreate() {
        super.onCreate();
        // Migrate an existing manual preference even when a notification
        // starts the updated Manager before its first visible launch.
        try {
            String mode = getSharedPreferences(UI_PREFS, MODE_PRIVATE).getString(THEME_MODE, "system");
            if ("light".equals(mode) || "dark".equals(mode)) syncLaunchTheme(this, mode);
        } catch (RuntimeException unavailable) {
            Log.w(TAG, "Launch theme preference unavailable");
        }
        ensureIpc(this);
    }

    static void syncLaunchTheme(Context context, String mode) {
        // Android 12+ persists the app override for the next starting window.
        // AUTO clears the override so the system night schedule applies again.
        int night = "dark".equals(mode) ? UiModeManager.MODE_NIGHT_YES
                : "light".equals(mode) ? UiModeManager.MODE_NIGHT_NO : UiModeManager.MODE_NIGHT_AUTO;
        try {
            UiModeManager manager = (UiModeManager) context.getSystemService(Context.UI_MODE_SERVICE);
            if (manager != null) manager.setApplicationNightMode(night);
        } catch (RuntimeException unavailable) {
            Log.w(TAG, "Could not sync the launch theme");
        }
    }

    public static BridgeIpcServer ensureIpc(Context ctx) {
        BridgeIpcServer cur = sIpc;
        if (cur != null) return cur;
        synchronized (BridgeApp.class) {
            if (sIpc == null) {
                Context appCtx = ctx.getApplicationContext();
                if (appCtx == null) appCtx = ctx;
                sIpc = new BridgeIpcServer(appCtx);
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
