package io.local.phonebridge;

import android.content.ComponentName;
import android.content.Context;
import android.os.Binder;
import android.os.Bundle;
import android.os.IBinder;
import android.os.Parcel;
import android.os.RemoteException;
import android.util.Log;

import java.util.LinkedHashMap;
import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Pure-Java Shizuku v13 Binder client and daemon starter (zero external AAR dependencies).
 * Implements attachApplicationV13 (tx=18) with v11 fallback (tx=14), permission check/request
 * (tx=16/15), and UserService (tx=12) with newProcess (tx=8) compatibility fallback.
 * Included ONLY in phone-bridge-noroot.apk.
 */
public final class ShizukuLauncher {
    private static final String TAG = "PrismShizuku";
    private static final int PERM_REQ_CODE = 31337;

    private static volatile IBinder sBinder;
    private static volatile int sServerVersion = -1;
    private static volatile int sServerPatch = -1;
    private static volatile int sServerUid = -1;
    private static volatile String sServerSeContext = "";
    private static volatile boolean sPermissionGranted = false;
    private static volatile boolean sAttached = false;
    private static volatile Runnable sStatusListener;

    public static void setStatusListener(Runnable listener) {
        sStatusListener = listener;
    }

    private static void statusChanged() {
        Runnable listener = sStatusListener;
        if (listener != null) listener.run();
    }

    private static final Binder sAppCallback = new Binder() {
        @Override
        protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws RemoteException {
            if (code == ShizukuProtocol.TX_APP_BIND_APPLICATION) {
                data.enforceInterface(ShizukuProtocol.DESCRIPTOR_APPLICATION);
                if (data.readInt() != 0) {
                    Bundle b = Bundle.CREATOR.createFromParcel(data);
                    if (b != null) {
                        sServerVersion = b.getInt(ShizukuProtocol.REPLY_SERVER_VERSION, -1);
                        sServerPatch = b.getInt(ShizukuProtocol.REPLY_SERVER_PATCH_VERSION, -1);
                        sServerUid = b.getInt(ShizukuProtocol.REPLY_SERVER_UID, -1);
                        String sc = b.getString(ShizukuProtocol.REPLY_SERVER_SECONTEXT);
                        sServerSeContext = sc != null ? sc : "";
                        sPermissionGranted = b.getBoolean(ShizukuProtocol.REPLY_PERMISSION_GRANTED, false);
                        sAttached = true;
                        statusChanged();
                        Log.i(TAG, "bindApplication ver=" + sServerVersion + "." + sServerPatch
                                + " uid=" + sServerUid + " granted=" + sPermissionGranted);
                    }
                }
                return true;
            }
            if (code == ShizukuProtocol.TX_APP_DISPATCH_PERMISSION_RESULT) {
                data.enforceInterface(ShizukuProtocol.DESCRIPTOR_APPLICATION);
                int reqCode = data.readInt();
                if (data.readInt() != 0) {
                    Bundle b = Bundle.CREATOR.createFromParcel(data);
                    if (b != null) {
                        sPermissionGranted = b.getBoolean(ShizukuProtocol.REPLY_PERMISSION_ALLOWED, false);
                        statusChanged();
                        Log.i(TAG, "dispatchRequestPermissionResult req=" + reqCode + " granted=" + sPermissionGranted);
                    }
                }
                return true;
            }
            return super.onTransact(code, data, reply, flags);
        }
    };

    private static final IBinder.DeathRecipient sDeathRecipient = new IBinder.DeathRecipient() {
        @Override
        public void binderDied() {
            Log.i(TAG, "Shizuku binder died");
            resetState();
            statusChanged();
        }
    };

    private ShizukuLauncher() {}

    private static void resetState() {
        sBinder = null;
        sServerVersion = -1;
        sServerPatch = -1;
        sServerUid = -1;
        sServerSeContext = "";
        sPermissionGranted = false;
        sAttached = false;
    }

    public static IBinder getBinder() {
        return sBinder;
    }

    public static synchronized void onBinderReceived(IBinder newBinder, String packageName) {
        if (newBinder == null) {
            resetState();
            statusChanged();
            return;
        }
        // Shizuku can deliver the same binder again while the first attach
        // callback is in flight. The server registers one application per PID.
        if (sBinder == newBinder) return;
        if (sBinder != null) {
            try { sBinder.unlinkToDeath(sDeathRecipient, 0); } catch (Throwable ignored) {}
        }
        resetState();
        sBinder = newBinder;
        try {
            newBinder.linkToDeath(sDeathRecipient, 0);
        } catch (Throwable ignored) {}

        if (!attachV13(newBinder, packageName) && !attachV11(newBinder, packageName)) {
            resetState();
            statusChanged();
        }
    }

    private static boolean attachV13(IBinder binder, String packageName) {
        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            ShizukuProtocol.writeAttachV13(data, sAppCallback, packageName);
            boolean ok = binder.transact(ShizukuProtocol.TX_ATTACH_APPLICATION_V13, data, reply, 0);
            reply.readException();
            return ok;
        } catch (Throwable t) {
            Log.w(TAG, "attachApplicationV13 failed: " + t.getMessage());
            return false;
        } finally {
            reply.recycle();
            data.recycle();
        }
    }

    private static boolean attachV11(IBinder binder, String packageName) {
        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            ShizukuProtocol.writeAttachV11(data, sAppCallback, packageName);
            boolean ok = binder.transact(ShizukuProtocol.TX_ATTACH_APPLICATION_V11, data, reply, 0);
            reply.readException();
            return ok;
        } catch (Throwable t) {
            Log.w(TAG, "attachApplicationV11 failed: " + t.getMessage());
            return false;
        } finally {
            reply.recycle();
            data.recycle();
        }
    }

    public static boolean checkSelfPermission() {
        IBinder b = sBinder;
        if (b == null || !b.pingBinder()) {
            sPermissionGranted = false;
            return false;
        }
        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            ShizukuProtocol.writeCheckSelfPermission(data);
            b.transact(ShizukuProtocol.TX_CHECK_SELF_PERMISSION, data, reply, 0);
            reply.readException();
            sPermissionGranted = reply.readInt() != 0;
            return sPermissionGranted;
        } catch (Throwable t) {
            Log.w(TAG, "checkSelfPermission error: " + t.getMessage());
            sPermissionGranted = false;
            return false;
        } finally {
            reply.recycle();
            data.recycle();
        }
    }

    public static boolean requestPermission() {
        IBinder b = sBinder;
        if (b == null || !b.pingBinder()) return false;
        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            ShizukuProtocol.writeRequestPermission(data, PERM_REQ_CODE);
            b.transact(ShizukuProtocol.TX_REQUEST_PERMISSION, data, reply, 0);
            reply.readException();
            return true;
        } catch (Throwable t) {
            Log.w(TAG, "requestPermission error: " + t.getMessage());
            return false;
        } finally {
            reply.recycle();
            data.recycle();
        }
    }

    public static String getStatusJson() {
        IBinder b = sBinder;
        boolean alive = b != null && b.pingBinder();
        if (alive && sAttached) {
            checkSelfPermission();
        }
        Map<String, Object> m = new LinkedHashMap<String, Object>();
        m.put("supported", Boolean.TRUE);
        m.put("binder_alive", Boolean.valueOf(alive));
        m.put("attached", Boolean.valueOf(alive && sAttached));
        m.put("permission_granted", Boolean.valueOf(alive && sPermissionGranted));
        m.put("server_version", Integer.valueOf(alive ? sServerVersion : -1));
        m.put("server_uid", Integer.valueOf(alive ? sServerUid : -1));
        m.put("server_secontext", alive ? sServerSeContext : "");
        return MiniJson.stringify(m);
    }

    /**
     * Launches phone-mcpd --mode=shell serve via Shizuku v13 addUserService (tx=12),
     * falling back cleanly to newProcess (tx=8) if UserService binding is unavailable.
     */
    public static String startDaemon(Context ctx) {
        IBinder b = sBinder;
        if (b == null || !b.pingBinder()) {
            return "{\"ok\":false,\"error\":\"shizuku_not_running\"}";
        }
        if (!sAttached || sServerUid != 2000) {
            return "{\"ok\":false,\"error\":\"shell_uid_required\"}";
        }
        if (!checkSelfPermission()) {
            return "{\"ok\":false,\"error\":\"shizuku_permission_denied\"}";
        }
        String usErr = tryStartViaUserService(b, ctx.getPackageName());
        if (usErr == null) {
            return "{\"ok\":true,\"method\":\"user_service\"}";
        }
        // Only fall back if the launcher was never reached. Starting twice
        // after an ambiguous Binder error could race the first daemon.
        if (!"user_service_unavailable".equals(usErr)) {
            return "{\"ok\":false,\"error\":" + MiniJson.quote(usErr) + "}";
        }
        String npErr = tryStartViaNewProcess(b);
        if (npErr == null) {
            return "{\"ok\":true,\"method\":\"new_process\"}";
        }
        return "{\"ok\":false,\"error\":" + MiniJson.quote(npErr) + "}";
    }

    private static String tryStartViaUserService(IBinder serviceBinder, String packageName) {
        final CountDownLatch latch = new CountDownLatch(1);
        final AtomicReference<IBinder> remoteRef = new AtomicReference<IBinder>(null);
        Binder conn = new Binder() {
            @Override
            protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws RemoteException {
                if (code == ShizukuProtocol.TX_CONN_CONNECTED) {
                    data.enforceInterface(ShizukuProtocol.DESCRIPTOR_SERVICE_CONNECTION);
                    remoteRef.set(data.readStrongBinder());
                    latch.countDown();
                    return true;
                }
                if (code == ShizukuProtocol.TX_CONN_DIED) {
                    data.enforceInterface(ShizukuProtocol.DESCRIPTOR_SERVICE_CONNECTION);
                    latch.countDown();
                    return true;
                }
                return super.onTransact(code, data, reply, flags);
            }
        };

        ComponentName comp = new ComponentName(packageName, DaemonStarterUserService.class.getName());
        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            ShizukuProtocol.writeAddUserService(data, conn, comp, "phone_mcpd_starter", "shizuku_starter", 1, false);
            serviceBinder.transact(ShizukuProtocol.TX_ADD_USER_SERVICE, data, reply, 0);
            reply.readException();
            reply.readInt();
        } catch (Throwable t) {
            return "user_service_unavailable";
        } finally {
            reply.recycle();
            data.recycle();
        }

        try {
            if (!latch.await(4000L, TimeUnit.MILLISECONDS)) {
                return "user_service_unavailable";
            }
            IBinder remote = remoteRef.get();
            if (remote == null) {
                return "user_service_unavailable";
            }
            Parcel sData = Parcel.obtain();
            Parcel sReply = Parcel.obtain();
            try {
                sData.writeInterfaceToken(DaemonStarterUserService.DESCRIPTOR);
                remote.transact(DaemonStarterUserService.TX_START_DAEMON, sData, sReply, 0);
                sReply.readException();
                boolean ok = sReply.readInt() != 0;
                String msg = sReply.readString();
                // Cleanly destroy one-shot starter process
                Parcel dData = Parcel.obtain();
                Parcel dReply = Parcel.obtain();
                try {
                    remote.transact(ShizukuProtocol.USER_SERVICE_TX_DESTROY, dData, dReply, IBinder.FLAG_ONEWAY);
                } catch (Throwable ignored) {
                } finally {
                    dReply.recycle();
                    dData.recycle();
                }
                return ok ? null : (msg != null ? msg : "start_failed");
            } finally {
                sReply.recycle();
                sData.recycle();
            }
        } catch (Throwable t) {
            return "daemon_start_failed";
        } finally {
            Parcel rData = Parcel.obtain();
            Parcel rReply = Parcel.obtain();
            try {
                ShizukuProtocol.writeRemoveUserService(rData, comp, "phone_mcpd_starter", true);
                serviceBinder.transact(ShizukuProtocol.TX_REMOVE_USER_SERVICE, rData, rReply, 0);
            } catch (Throwable ignored) {
            } finally {
                rReply.recycle();
                rData.recycle();
            }
        }
    }

    private static String tryStartViaNewProcess(IBinder serviceBinder) {
        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            ShizukuProtocol.writeNewProcess(data, new String[] { "/system/bin/sh", "-c", DaemonStarterUserService.START_CMD }, null, "/data/local/tmp");
            serviceBinder.transact(ShizukuProtocol.TX_NEW_PROCESS, data, reply, 0);
            reply.readException();
            IBinder procBinder = reply.readStrongBinder();
            if (procBinder == null) {
                return "new_process_returned_null";
            }
            // Wait for wrapper shell to spawn detached nohup daemon
            Parcel wData = Parcel.obtain();
            Parcel wReply = Parcel.obtain();
            try {
                wData.writeInterfaceToken(ShizukuProtocol.DESCRIPTOR_REMOTE_PROCESS);
                procBinder.transact(ShizukuProtocol.TX_PROC_WAIT_FOR, wData, wReply, 0);
                wReply.readException();
                int rc = wReply.readInt();
                return DaemonStarterUserService.startResult(rc);
            } finally {
                wReply.recycle();
                wData.recycle();
            }
        } catch (Throwable t) {
            return "daemon_start_failed";
        } finally {
            reply.recycle();
            data.recycle();
        }
    }
}
