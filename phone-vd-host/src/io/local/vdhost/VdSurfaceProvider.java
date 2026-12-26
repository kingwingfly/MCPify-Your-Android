package io.local.vdhost;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.database.Cursor;
import android.net.Uri;
import android.os.Binder;
import android.os.Bundle;
import android.os.IBinder;
import android.os.Parcel;
import android.util.Log;
import android.view.Surface;

import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Authenticated cross-process IBinder receiver for Phase 3D zero-copy GPU SurfaceView + 1-hop input.
 *
 * Manifest-protected in BOTH root and noroot flavors with:
 *   android:authorities="io.local.vdhost.surface"
 *   android:exported="true"
 *   android:multiprocess="false"
 *   android:permission="android.permission.INTERACT_ACROSS_USERS_FULL"
 * plus strict runtime Binder.getCallingUid() == 2000 || 0 verification.
 *
 * Receives the live IVdSurface IBinder pushed by UID 2000 ShellHelper (`register-surface-host`),
 * monitors ShellHelper liveness via linkToDeath(), and returns a process-scoped client_token
 * Binder so ShellHelper can also detect io.local.vdhost process death and restore offscreen ImageReaders.
 */
public final class VdSurfaceProvider extends ContentProvider {
    private static final String TAG = "VdSurfaceProvider";

    public static final String AUTHORITY = "io.local.vdhost.surface";
    public static final String INTERFACE_DESC = "io.local.vdhost.IVdSurface";
    public static final String METHOD_REGISTER_BINDER = "register_binder";
    public static final String EXTRA_VD_BINDER = "vd_binder";
    public static final String EXTRA_CLIENT_TOKEN = "client_token";

    public static final int TX_ATTACH_SURFACE = IBinder.FIRST_CALL_TRANSACTION;
    public static final int TX_DETACH_SURFACE = IBinder.FIRST_CALL_TRANSACTION + 1;
    public static final int TX_INJECT_TOUCH = IBinder.FIRST_CALL_TRANSACTION + 2;
    public static final int TX_INJECT_KEY = IBinder.FIRST_CALL_TRANSACTION + 3;
    public static final int TX_COMMIT_TEXT = IBinder.FIRST_CALL_TRANSACTION + 4;
    public static final int TX_IS_FOCUSED_EDITABLE = IBinder.FIRST_CALL_TRANSACTION + 5;

    private static final Object LOCK = new Object();
    private static final AtomicLong sAttachTokenSeq = new AtomicLong(1L);
    private static final CopyOnWriteArrayList<Runnable> sReadyListeners = new CopyOnWriteArrayList<Runnable>();
    private static final Binder sClientProcessToken = new Binder();

    private static IBinder sRemoteBinder = null;
    private static IBinder.DeathRecipient sDeathRecipient = null;

    @Override
    public boolean onCreate() {
        return true;
    }

    @Override
    public Bundle call(String method, String arg, Bundle extras) {
        int callerUid = Binder.getCallingUid();
        if (callerUid != 2000 && callerUid != 0) {
            Log.w(TAG, "Rejecting unauthorized surface binder push from uid=" + callerUid);
            throw new SecurityException("uid_denied:" + callerUid);
        }
        if (!METHOD_REGISTER_BINDER.equals(method)) {
            throw new IllegalArgumentException("unknown_method:" + method);
        }
        IBinder binder = extras != null ? extras.getBinder(EXTRA_VD_BINDER) : null;
        if (binder == null || !binder.isBinderAlive()) {
            throw new IllegalArgumentException("invalid_or_dead_binder");
        }
        installRemoteBinder(binder, callerUid);

        Bundle reply = new Bundle();
        reply.putBoolean("ok", true);
        reply.putBinder(EXTRA_CLIENT_TOKEN, sClientProcessToken);
        return reply;
    }

    private static void installRemoteBinder(final IBinder binder, int callerUid) {
        synchronized (LOCK) {
            if (sRemoteBinder != null && sDeathRecipient != null) {
                try {
                    sRemoteBinder.unlinkToDeath(sDeathRecipient, 0);
                } catch (Throwable ignored) {}
            }
            final IBinder.DeathRecipient recipient = new IBinder.DeathRecipient() {
                @Override
                public void binderDied() {
                    synchronized (LOCK) {
                        if (sRemoteBinder == binder) {
                            sRemoteBinder = null;
                            sDeathRecipient = null;
                            Log.w(TAG, "IVdSurface remote binder died");
                        }
                    }
                }
            };
            try {
                binder.linkToDeath(recipient, 0);
            } catch (Throwable t) {
                Log.w(TAG, "linkToDeath failed: " + t.getMessage());
            }
            sRemoteBinder = binder;
            sDeathRecipient = recipient;
        }
        Log.i(TAG, "Registered IVdSurface binder from uid=" + callerUid);
        for (Runnable r : sReadyListeners) {
            try {
                r.run();
            } catch (Throwable ignored) {}
        }
    }

    public static long nextAttachToken() {
        return sAttachTokenSeq.getAndIncrement();
    }

    public static void addReadyListener(Runnable listener) {
        if (listener != null) {
            sReadyListeners.addIfAbsent(listener);
        }
    }

    public static void removeReadyListener(Runnable listener) {
        if (listener != null) {
            sReadyListeners.remove(listener);
        }
    }

    private static IBinder getLiveBinder() {
        synchronized (LOCK) {
            IBinder b = sRemoteBinder;
            if (b != null && b.isBinderAlive()) {
                return b;
            }
            if (b != null) {
                sRemoteBinder = null;
                sDeathRecipient = null;
            }
            return null;
        }
    }

    public static boolean isBinderReady() {
        return getLiveBinder() != null;
    }

    /**
     * Attaches a live SurfaceView Surface to VirtualDisplay `displayId`.
     * - width > 0 && height > 0: dynamically resizes VD 1:1 to (width, height, dpi) before attaching (Bubble).
     * - width <= 0 || height <= 0: preserves current VD logical resolution without resizing (PiP).
     * Returns int[]{actualWidth, actualHeight, actualDpi} on success, or null on failure.
     */
    public static int[] attachSurface(int displayId, int width, int height, int dpi, long token, Surface surface) {
        if (displayId <= 0 || token <= 0L || surface == null || !surface.isValid()) {
            return null;
        }
        IBinder b = getLiveBinder();
        if (b == null) return null;

        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            data.writeInterfaceToken(INTERFACE_DESC);
            data.writeInt(displayId);
            data.writeInt(width);
            data.writeInt(height);
            data.writeInt(dpi);
            data.writeLong(token);
            data.writeInt(1);
            surface.writeToParcel(data, 0);
            boolean txOk = b.transact(TX_ATTACH_SURFACE, data, reply, 0);
            if (!txOk) return null;
            reply.readException();
            int ok = reply.readInt();
            int actualW = reply.readInt();
            int actualH = reply.readInt();
            int actualDpi = reply.readInt();
            if (ok == 1) {
                return new int[] { actualW, actualH, actualDpi };
            }
            return null;
        } catch (Throwable t) {
            Log.w(TAG, "attachSurface(#" + displayId + ") failed: " + t.getClass().getSimpleName() + ": " + t.getMessage());
            return null;
        } finally {
            data.recycle();
            reply.recycle();
        }
    }

    /**
     * Detaches a previously attached Surface iff ShellHelper's active attach token matches `token`.
     * Restores ShellHelper's offscreen ImageReader cleanly when detached.
     */
    public static boolean detachSurface(int displayId, long token) {
        if (displayId <= 0 || token <= 0L) return false;
        IBinder b = getLiveBinder();
        if (b == null) return false;

        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            data.writeInterfaceToken(INTERFACE_DESC);
            data.writeInt(displayId);
            data.writeLong(token);
            boolean txOk = b.transact(TX_DETACH_SURFACE, data, reply, 0);
            if (!txOk) return false;
            reply.readException();
            return reply.readInt() == 1;
        } catch (Throwable t) {
            Log.w(TAG, "detachSurface(#" + displayId + ") failed: " + t.getClass().getSimpleName() + ": " + t.getMessage());
            return false;
        } finally {
            data.recycle();
            reply.recycle();
        }
    }

    /** 1-hop direct Binder touchscreen injection into active VirtualDisplay `displayId`. */
    public static boolean injectTouch(int displayId, int actionInt, float x, float y) {
        if (displayId <= 0 || !Float.isFinite(x) || !Float.isFinite(y)) return false;
        IBinder b = getLiveBinder();
        if (b == null) return false;

        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            data.writeInterfaceToken(INTERFACE_DESC);
            data.writeInt(displayId);
            data.writeInt(actionInt);
            data.writeFloat(x);
            data.writeFloat(y);
            boolean txOk = b.transact(TX_INJECT_TOUCH, data, reply, 0);
            if (!txOk) return false;
            reply.readException();
            return reply.readInt() == 1;
        } catch (Throwable t) {
            Log.w(TAG, "injectTouch(#" + displayId + ") failed: " + t.getMessage());
            return false;
        } finally {
            data.recycle();
            reply.recycle();
        }
    }

    /** 1-hop direct Binder key injection into active VirtualDisplay `displayId`. */
    public static boolean injectKey(int displayId, int keycode) {
        if (displayId <= 0 || keycode <= 0 || keycode > 1000) return false;
        IBinder b = getLiveBinder();
        if (b == null) return false;

        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            data.writeInterfaceToken(INTERFACE_DESC);
            data.writeInt(displayId);
            data.writeInt(keycode);
            boolean txOk = b.transact(TX_INJECT_KEY, data, reply, 0);
            if (!txOk) return false;
            reply.readException();
            return reply.readInt() == 1;
        } catch (Throwable t) {
            Log.w(TAG, "injectKey(#" + displayId + ") failed: " + t.getMessage());
            return false;
        } finally {
            data.recycle();
            reply.recycle();
        }
    }

    /** 1-hop direct Binder text commit into active VirtualDisplay `displayId` (ASCII KCM / CJK atomic paste). */
    public static boolean commitText(int displayId, String text) {
        if (displayId <= 0 || text == null || text.isEmpty() || text.length() > 4096) return false;
        IBinder b = getLiveBinder();
        if (b == null) return false;

        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            data.writeInterfaceToken(INTERFACE_DESC);
            data.writeInt(displayId);
            data.writeString(text);
            boolean txOk = b.transact(TX_COMMIT_TEXT, data, reply, 0);
            if (!txOk) return false;
            reply.readException();
            return reply.readInt() == 1;
        } catch (Throwable t) {
            Log.w(TAG, "commitText(#" + displayId + ") failed: " + t.getMessage());
            return false;
        } finally {
            data.recycle();
            reply.recycle();
        }
    }

    /** 1-hop direct Binder transient check whether active VirtualDisplay `displayId` has a focused editable view. */
    public static boolean isFocusedEditable(int displayId) {
        if (displayId <= 0) return false;
        IBinder b = getLiveBinder();
        if (b == null) return false;

        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            data.writeInterfaceToken(INTERFACE_DESC);
            data.writeInt(displayId);
            boolean txOk = b.transact(TX_IS_FOCUSED_EDITABLE, data, reply, 0);
            if (!txOk) return false;
            reply.readException();
            return reply.readInt() == 1;
        } catch (Throwable t) {
            Log.w(TAG, "isFocusedEditable(#" + displayId + ") failed: " + t.getMessage());
            return false;
        } finally {
            data.recycle();
            reply.recycle();
        }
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
