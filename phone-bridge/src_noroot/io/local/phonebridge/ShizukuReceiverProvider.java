package io.local.phonebridge;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.content.Context;
import android.content.pm.ProviderInfo;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;
import android.os.IBinder;
import android.util.Log;

import moe.shizuku.api.BinderContainer;

/**
 * Pure-Java ShizukuProvider receiver (`authorities="io.local.phonebridge.shizuku"`,
 * `exported="true"`, `multiprocess="false"`, `permission="android.permission.INTERACT_ACROSS_USERS_FULL"`).
 * Included ONLY in phone-bridge-noroot.apk.
 */
public final class ShizukuReceiverProvider extends ContentProvider {
    private static final String TAG = "PrismShizukuProv";

    @Override
    public void attachInfo(Context context, ProviderInfo info) {
        super.attachInfo(context, info);
        if (info != null && info.multiprocess) {
            throw new IllegalStateException("android:multiprocess must be false");
        }
    }

    @Override
    public boolean onCreate() {
        // The owner may start Shizuku via ADB while Settings stays in the foreground.
        ShizukuLauncher.setStatusListener(() -> {
            BridgeIpcServer ipc = BridgeApp.getIpc();
            if (ipc != null) ipc.changed();
        });
        return true;
    }

    @Override
    public Bundle call(String method, String arg, Bundle extras) {
        // The private approval receiver stays unexported. These calls can
        // start or thaw Manager, but never carry a request or a decision.
        if ("prism_session".equals(method) || "prism_wake".equals(method)) {
            if (android.os.Binder.getCallingUid() != 2000) throw new SecurityException("shell required");
            BridgeIpcServer ipc = BridgeApp.ensureIpc(getContext());
            Bundle result = new Bundle();
            if ("prism_session".equals(method)) result.putString("secret", ipc.processKeyHex());
            return result;
        }
        if (extras == null || method == null) return null;
        extras.setClassLoader(BinderContainer.class.getClassLoader());
        Bundle reply = new Bundle();
        if (ShizukuProtocol.METHOD_SEND_BINDER.equals(method)) {
            BinderContainer container = extras.getParcelable(ShizukuProtocol.EXTRA_BINDER);
            if (container != null && container.binder != null) {
                Context ctx = getContext();
                String pkg = ctx != null ? ctx.getPackageName() : "io.local.phonebridge";
                Log.i(TAG, "Received Shizuku binder via sendBinder");
                ShizukuLauncher.onBinderReceived(container.binder, pkg);
            }
            return reply;
        }
        if (ShizukuProtocol.METHOD_GET_BINDER.equals(method)) {
            IBinder b = ShizukuLauncher.getBinder();
            if (b == null || !b.pingBinder()) return null;
            reply.putParcelable(ShizukuProtocol.EXTRA_BINDER, new BinderContainer(b));
            return reply;
        }
        return reply;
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
