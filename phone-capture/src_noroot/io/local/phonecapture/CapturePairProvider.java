package io.local.phonecapture;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.content.Context;
import android.database.Cursor;
import android.net.Uri;
import android.os.Binder;
import android.os.Bundle;
import android.os.Process;
import android.util.Log;

/**
 * NoRoot-flavor-ONLY shell pairing ContentProvider (`authorities="io.local.phonecapture.pair"`,
 * `exported="true"`, `multiprocess="false"`, `permission="android.permission.INTERACT_ACROSS_USERS_FULL"`).
 *
 * Allows UID 2000 (adb shell / phone-mcpd --mode=shell) to retrieve or rotate the 64-hex
 * 127.0.0.1:18767 pairing secret via:
 *   content call --uri content://io.local.phonecapture.pair --method get_secret
 * while blocking all third-party apps via BOTH manifest permission AND runtime UID check.
 * Excluded completely from phone-capture-root.apk.
 */
public final class CapturePairProvider extends ContentProvider {
    private static final String TAG = "CapturePairProvider";

    @Override
    public boolean onCreate() {
        return true;
    }

    @Override
    public Bundle call(String method, String arg, Bundle extras) {
        if (io.local.phonebridge.BuildFlavor.IS_ROOT) {
            throw new SecurityException("unsupported_in_root_flavor");
        }
        int callerUid = Binder.getCallingUid();
        if (callerUid != 2000 && callerUid != 0 && callerUid != Process.myUid()) {
            Log.w(TAG, "Rejecting unauthorized pair caller uid=" + callerUid);
            throw new SecurityException("uid_denied:" + callerUid);
        }
        Context ctx = getContext();
        if (ctx == null) {
            throw new IllegalStateException("missing_context");
        }
        CaptureIpc ipc = CaptureApp.ensureIpc(ctx);
        Bundle reply = new Bundle();
        if ("get_secret".equals(method)) {
            String hex = ipc.getNoRootSecretHex();
            if (hex == null || hex.length() != 64) {
                throw new IllegalStateException("secret_unavailable");
            }
            reply.putString("secret", hex);
            reply.putInt("port", CaptureIpc.LOOPBACK_PORT);
            Log.i(TAG, "Delivered noroot pairing secret to uid=" + callerUid);
            return reply;
        }
        if ("rotate_secret".equals(method)) {
            String hex = ipc.regenerateNoRootSecretHex();
            if (hex == null || hex.length() != 64) {
                throw new IllegalStateException("secret_rotate_failed");
            }
            reply.putString("secret", hex);
            reply.putInt("port", CaptureIpc.LOOPBACK_PORT);
            Log.i(TAG, "Rotated noroot pairing secret for uid=" + callerUid);
            return reply;
        }
        throw new IllegalArgumentException("unknown_method:" + method);
    }

    @Override
    public Cursor query(Uri uri, String[] projection, String selection, String[] selectionArgs, String sortOrder) {
        return null;
    }

    @Override
    public String getType(Uri uri) {
        return null;
    }

    @Override
    public Uri insert(Uri uri, ContentValues values) {
        return null;
    }

    @Override
    public int delete(Uri uri, String selection, String[] selectionArgs) {
        return 0;
    }

    @Override
    public int update(Uri uri, ContentValues values, String selection, String[] selectionArgs) {
        return 0;
    }
}
