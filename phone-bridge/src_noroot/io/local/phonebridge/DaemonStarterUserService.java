package io.local.phonebridge;

import android.os.Binder;
import android.os.IBinder;
import android.os.Parcel;
import android.os.RemoteException;

/**
 * Lightweight Shizuku v13 UserService hosted in Shizuku's privileged shell/root process
 * to launch `/data/local/tmp/phone_mcpd/bin/phone-mcpd --mode=shell serve` detached without PC ADB.
 * Included ONLY in phone-bridge-noroot.apk.
 */
public final class DaemonStarterUserService extends Binder {
    public static final String DESCRIPTOR = "io.local.phonebridge.IDaemonStarter";
    public static final int TX_START_DAEMON = IBinder.FIRST_CALL_TRANSACTION;

    // Both the UserService and older newProcess transport run this exact command.
    // Shell-writable payloads must never be launched by a root Shizuku server.
    static final String START_CMD =
            "umask 077\n"
            + "[ \"$(id -u)\" = 2000 ] || exit 20\n"
            + "cd /data/local/tmp/phone_mcpd || exit 21\n"
            + "bin=$PWD/bin/phone-mcpd\n"
            + "[ -x \"$bin\" ] && [ -s bin/shell_helper.dex ] || exit 21\n"
            + "[ -s pki/ca-cert.pem ] && [ -s pki/server-cert.pem ] && [ -s pki/allowed_clients.toml ] || exit 22\n"
            + "[ -s peers/bridge.sha384 ] || exit 26\n"
            + "[ -s noroot_ipc.secret ] || exit 23\n"
            + "for p in $(pidof phone-mcpd); do [ \"$(tr '\\000' '\\n' 2>/dev/null </proc/$p/cmdline | head -n 1)\" != \"$bin\" ] || exit 24; done\n"
            + "mkdir -p run || exit 25\n"
            + "nohup \"$bin\" --mode=shell serve >>run/daemon.log 2>&1 </dev/null &\n"
            + "pid=$!\nsleep 1\nkill -0 \"$pid\" 2>/dev/null || exit 25";

    static String startResult(int code) {
        switch (code) {
            case 0: return null;
            case 20: return "shell_uid_required";
            case 21: return "daemon_binary_missing";
            case 22: return "phone_authority_missing";
            case 23: return "manager_pairing_missing";
            case 24: return "daemon_already_running";
            case 26: return "manager_verification_missing";
            default: return "daemon_start_failed";
        }
    }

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
            return startResult(new ProcessBuilder("/system/bin/sh", "-c", START_CMD).start().waitFor());
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            return "daemon_start_failed";
        } catch (java.io.IOException e) {
            return "daemon_start_failed";
        }
    }
}
