package io.local.phonebridge;

import android.content.Context;

/**
 * NoRoot-flavor bridge to pure-Java Shizuku v13 Binder launcher.
 * Included ONLY in phone-bridge-noroot.apk.
 */
public final class NoRootStarterHook {
    private NoRootStarterHook() {}

    public static String getStatusJson(Context ctx) {
        return ShizukuLauncher.getStatusJson();
    }

    public static boolean requestPermission(Context ctx) {
        return ShizukuLauncher.requestPermission();
    }

    public static String startDaemon(Context ctx) {
        return ShizukuLauncher.startDaemon(ctx);
    }
}
