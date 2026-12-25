package io.local.phonebridge;

import android.content.Context;

/**
 * Root-flavor no-op hook: guarantees phone-bridge-root.apk contains ZERO external starter
 * bytecode, permissions, strings, or ContentProviders.
 */
public final class NoRootStarterHook {
    private NoRootStarterHook() {}

    public static String getStatusJson(Context ctx) {
        return "{\"supported\":false}";
    }

    public static boolean requestPermission(Context ctx) {
        return false;
    }

    public static String startDaemon(Context ctx) {
        return "{\"ok\":false,\"error\":\"unsupported_in_root_flavor\"}";
    }
}
