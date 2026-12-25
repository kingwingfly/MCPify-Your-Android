package io.local.phonebridge;

import android.os.Binder;
import android.os.IBinder;
import android.os.Parcel;
import android.os.RemoteException;

import java.io.File;

/**
 * Lightweight Shizuku v13 UserService hosted in Shizuku's privileged shell/root process
 * to launch `/data/local/tmp/phone_mcpd/bin/phone-mcpd --mode=shell serve` detached without PC ADB.
 * Included ONLY in phone-bridge-noroot.apk.
 */
public final class DaemonStarterUserService extends Binder {
    public static final String DESCRIPTOR = "io.local.phonebridge.IDaemonStarter";
    public static final int TX_START_DAEMON = IBinder.FIRST_CALL_TRANSACTION;

    private static final String DAEMON_BIN = "/data/local/tmp/phone_mcpd/bin/phone-mcpd";
    private static final String RUN_DIR = "/data/local/tmp/phone_mcpd/run";

    public DaemonStarterUserService() {}

    @Override
    protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws RemoteException {
        if (code == ShizukuProtocol.USER_SERVICE_TX_DESTROY) {
            if (reply != null) reply.writeNoException();
            System.exit(0);
            return true;
        }
        if (code == TX_START_DAEMON) {
            data.enforceInterface(DESCRIPTOR);
            String err = startShellDaemonDetached();
            if (reply != null) {
                reply.writeNoException();
                reply.writeInt(err == null ? 1 : 0);
                reply.writeString(err != null ? err : "started");
            }
            return true;
        }
        return super.onTransact(code, data, reply, flags);
    }

    public static String startShellDaemonDetached() {
        try {
            File bin = new File(DAEMON_BIN);
            if (!bin.exists()) {
                return "daemon_binary_missing:" + DAEMON_BIN;
            }
            File runDir = new File(RUN_DIR);
            if (!runDir.exists()) {
                runDir.mkdirs();
            }
            String cmd = "nohup " + DAEMON_BIN + " --mode=shell serve >>" + RUN_DIR + "/daemon.log 2>&1 </dev/null &";
            Process p = new ProcessBuilder("/system/bin/sh", "-c", cmd).start();
            p.waitFor();
            return null;
        } catch (Throwable t) {
            return t.getClass().getSimpleName() + ": " + t.getMessage();
        }
    }
}
