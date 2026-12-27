import android.content.ComponentName;
import android.os.Binder;
import android.os.Bundle;
import android.os.IBinder;
import android.os.Parcel;

import io.local.phonebridge.DaemonStarterUserService;
import io.local.phonebridge.ShizukuLauncher;
import io.local.phonebridge.ShizukuProtocol;
import moe.shizuku.api.BinderContainer;

import java.util.ArrayList;
import java.util.List;

/**
 * Offline JVM unit test verifying exact Shizuku v13 AIDL transaction ordinals,
 * interface descriptors, Bundle keys, BinderContainer round-trip, and full Parcel wire layouts
 * against upstream RikkaApps/Shizuku-API.
 */
public final class ShizukuProtocolTest {
    private static int sPassed = 0;

    private static void assertEq(String name, Object expected, Object actual) {
        if (expected == null ? actual != null : !expected.equals(actual)) {
            throw new AssertionError(name + ": expected=" + expected + " actual=" + actual);
        }
        sPassed++;
    }

    private static void assertTrue(String name, boolean cond) {
        if (!cond) throw new AssertionError(name + ": expected true");
        sPassed++;
    }

    public static void main(String[] args) throws Exception {
        // 1. Verify exact upstream RikkaApps/Shizuku-API v13 transaction codes (FIRST_CALL_TRANSACTION [1] + AIDL id)
        assertEq("TX_GET_VERSION", 3, ShizukuProtocol.TX_GET_VERSION);
        assertEq("TX_GET_UID", 4, ShizukuProtocol.TX_GET_UID);
        assertEq("TX_CHECK_PERMISSION", 5, ShizukuProtocol.TX_CHECK_PERMISSION);
        assertEq("TX_NEW_PROCESS", 8, ShizukuProtocol.TX_NEW_PROCESS);
        assertEq("TX_GET_SELINUX_CONTEXT", 9, ShizukuProtocol.TX_GET_SELINUX_CONTEXT);
        assertEq("TX_ADD_USER_SERVICE", 12, ShizukuProtocol.TX_ADD_USER_SERVICE);
        assertEq("TX_REMOVE_USER_SERVICE", 13, ShizukuProtocol.TX_REMOVE_USER_SERVICE);
        assertEq("TX_ATTACH_APPLICATION_V11", 14, ShizukuProtocol.TX_ATTACH_APPLICATION_V11);
        assertEq("TX_REQUEST_PERMISSION", 15, ShizukuProtocol.TX_REQUEST_PERMISSION);
        assertEq("TX_CHECK_SELF_PERMISSION", 16, ShizukuProtocol.TX_CHECK_SELF_PERMISSION);
        assertEq("TX_SHOULD_SHOW_RATIONALE", 17, ShizukuProtocol.TX_SHOULD_SHOW_RATIONALE);
        assertEq("TX_ATTACH_APPLICATION_V13", 18, ShizukuProtocol.TX_ATTACH_APPLICATION_V13);
        assertEq("TX_APP_BIND_APPLICATION", 2, ShizukuProtocol.TX_APP_BIND_APPLICATION);
        assertEq("TX_APP_DISPATCH_PERMISSION_RESULT", 3, ShizukuProtocol.TX_APP_DISPATCH_PERMISSION_RESULT);
        assertEq("TX_CONN_CONNECTED", 1, ShizukuProtocol.TX_CONN_CONNECTED);
        assertEq("TX_CONN_DIED", 2, ShizukuProtocol.TX_CONN_DIED);
        assertEq("TX_PROC_WAIT_FOR", 4, ShizukuProtocol.TX_PROC_WAIT_FOR);
        assertEq("USER_SERVICE_TX_DESTROY", 16777115, ShizukuProtocol.USER_SERVICE_TX_DESTROY);

        // 2. Verify exact descriptors & ShizukuProvider constants
        assertEq("DESCRIPTOR_SERVICE", "moe.shizuku.server.IShizukuService", ShizukuProtocol.DESCRIPTOR_SERVICE);
        assertEq("DESCRIPTOR_APPLICATION", "moe.shizuku.server.IShizukuApplication", ShizukuProtocol.DESCRIPTOR_APPLICATION);
        assertEq("DESCRIPTOR_SERVICE_CONNECTION", "moe.shizuku.server.IShizukuServiceConnection", ShizukuProtocol.DESCRIPTOR_SERVICE_CONNECTION);
        assertEq("DESCRIPTOR_REMOTE_PROCESS", "moe.shizuku.server.IRemoteProcess", ShizukuProtocol.DESCRIPTOR_REMOTE_PROCESS);
        assertEq("EXTRA_BINDER", "moe.shizuku.privileged.api.intent.extra.BINDER", ShizukuProtocol.EXTRA_BINDER);
        assertEq("PERMISSION_API_V23", "moe.shizuku.manager.permission.API_V23", ShizukuProtocol.PERMISSION_API_V23);

        // 3. Verify BinderContainer Parcelable round-trip
        IBinder fakeServer = new Binder();
        Parcel bcParcel = Parcel.obtain();
        new BinderContainer(fakeServer).writeToParcel(bcParcel, 0);
        bcParcel.rewind();
        BinderContainer decoded = BinderContainer.CREATOR.createFromParcel(bcParcel);
        assertTrue("BinderContainer round-trip", decoded != null && decoded.binder == fakeServer);
        bcParcel.recycle();

        // 4. Verify attachApplicationV13 Parcel layout matches Shizuku.java verbatim
        IBinder fakeApp = new Binder();
        Parcel pAttach = Parcel.obtain();
        ShizukuProtocol.writeAttachV13(pAttach, fakeApp, "io.local.phonebridge");
        pAttach.rewind();
        pAttach.enforceInterface("moe.shizuku.server.IShizukuService");
        assertTrue("attachV13 app binder", pAttach.readStrongBinder() == fakeApp);
        assertEq("attachV13 bundle present flag", 1, pAttach.readInt());
        Bundle attachBundle = Bundle.CREATOR.createFromParcel(pAttach);
        assertEq("attachV13 api_version", 13, attachBundle.getInt("shizuku:attach-api-version", -1));
        assertEq("attachV13 package_name", "io.local.phonebridge", attachBundle.getString("shizuku:attach-package-name"));
        pAttach.recycle();

        // 5. Verify addUserService Parcel layout matches Shizuku.UserServiceArgs.forAdd()
        IBinder fakeConn = new Binder();
        ComponentName comp = new ComponentName("io.local.phonebridge", DaemonStarterUserService.class.getName());
        Parcel pUs = Parcel.obtain();
        ShizukuProtocol.writeAddUserService(pUs, fakeConn, comp, "phone_mcpd_starter", "shizuku_starter", 1, false);
        pUs.rewind();
        pUs.enforceInterface("moe.shizuku.server.IShizukuService");
        assertTrue("addUserService conn binder", pUs.readStrongBinder() == fakeConn);
        assertEq("addUserService bundle present", 1, pUs.readInt());
        Bundle usBundle = Bundle.CREATOR.createFromParcel(pUs);
        assertEq("us tag", "phone_mcpd_starter", usBundle.getString("shizuku:user-service-arg-tag"));
        assertEq("us process_name", "shizuku_starter", usBundle.getString("shizuku:user-service-arg-process-name"));
        assertEq("us version_code", 1, usBundle.getInt("shizuku:user-service-arg-version-code", -1));
        assertEq("us daemon", false, usBundle.getBoolean("shizuku:user-service-arg-daemon", true));
        assertTrue("us component", usBundle.getParcelable("shizuku:user-service-arg-component") == comp);
        pUs.recycle();

        // 6. Verify newProcess Parcel layout
        Parcel pNp = Parcel.obtain();
        ShizukuProtocol.writeNewProcess(pNp, new String[] { "/system/bin/sh", "-c", "echo ok" }, null, "/data/local/tmp");
        pNp.rewind();
        pNp.enforceInterface("moe.shizuku.server.IShizukuService");
        String[] cmd = pNp.createStringArray();
        assertTrue("newProcess cmd len", cmd != null && cmd.length == 3 && "/system/bin/sh".equals(cmd[0]));
        assertTrue("newProcess env null", pNp.createStringArray() == null);
        assertEq("newProcess dir", "/data/local/tmp", pNp.readString());
        pNp.recycle();

        // 7. End-to-end mock Shizuku v13 server handshake via ShizukuLauncher.onBinderReceived()
        final List<Integer> txCodes = new ArrayList<Integer>();
        Binder mockShizukuServer = new Binder() {
            @Override
            protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws android.os.RemoteException {
                txCodes.add(Integer.valueOf(code));
                if (code == ShizukuProtocol.TX_ATTACH_APPLICATION_V13) {
                    data.enforceInterface(ShizukuProtocol.DESCRIPTOR_SERVICE);
                    IBinder appCb = data.readStrongBinder();
                    assertEq("server read bundle flag", 1, data.readInt());
                    Bundle argsB = Bundle.CREATOR.createFromParcel(data);
                    assertEq("server read pkg", "io.local.phonebridge", argsB.getString(ShizukuProtocol.ATTACH_PACKAGE_NAME));
                    reply.writeNoException();

                    // Push IShizukuApplication.bindApplication(tx=2) back to client!
                    Parcel cbData = Parcel.obtain();
                    cbData.writeInterfaceToken(ShizukuProtocol.DESCRIPTOR_APPLICATION);
                    cbData.writeInt(1);
                    Bundle bindData = new Bundle();
                    bindData.putInt(ShizukuProtocol.REPLY_SERVER_VERSION, 13);
                    bindData.putInt(ShizukuProtocol.REPLY_SERVER_PATCH_VERSION, 6);
                    bindData.putInt(ShizukuProtocol.REPLY_SERVER_UID, 2000);
                    bindData.putString(ShizukuProtocol.REPLY_SERVER_SECONTEXT, "u:r:shell:s0");
                    bindData.putBoolean(ShizukuProtocol.REPLY_PERMISSION_GRANTED, true);
                    bindData.writeToParcel(cbData, 0);
                    cbData.rewind();
                    appCb.transact(ShizukuProtocol.TX_APP_BIND_APPLICATION, cbData, null, IBinder.FLAG_ONEWAY);
                    cbData.recycle();
                    return true;
                }
                if (code == ShizukuProtocol.TX_CHECK_SELF_PERMISSION) {
                    data.enforceInterface(ShizukuProtocol.DESCRIPTOR_SERVICE);
                    reply.writeNoException();
                    reply.writeInt(0); // Simulate revocation in Shizuku Manager
                    return true;
                }
                return false;
            }
        };

        final int[] refreshes = {0};
        ShizukuLauncher.setStatusListener(() -> refreshes[0]++);
        ShizukuLauncher.onBinderReceived(mockShizukuServer, "io.local.phonebridge");
        ShizukuLauncher.onBinderReceived(mockShizukuServer, "io.local.phonebridge");
        assertEq("late startup refreshes visible settings once", 1, refreshes[0]);
        assertEq("handshake tx count", 1, txCodes.size());
        assertEq("handshake tx code", 18, txCodes.get(0));
        assertTrue("refresh sees external revocation", ShizukuLauncher.getStatusJson().contains("\"permission_granted\":false"));
        assertEq("checkSelfPermission queries server (revoked)", false, ShizukuLauncher.checkSelfPermission());
        assertEq("checkSelfPermission tx code", 16, txCodes.get(1));
        String status = ShizukuLauncher.getStatusJson();
        assertTrue("status attached=true", status.contains("\"attached\":true"));
        assertTrue("status server_version=13", status.contains("\"server_version\":13"));
        assertTrue("status server_uid=2000", status.contains("\"server_uid\":2000"));
        assertTrue("status permission_granted=false after revoke", status.contains("\"permission_granted\":false"));
        ShizukuLauncher.onBinderReceived(null, "io.local.phonebridge");
        assertEq("disconnect refreshes settings", 2, refreshes[0]);
        ShizukuLauncher.setStatusListener(null);

        System.out.println("SHIZUKU_PROTOCOL_TEST_PASS assertions=" + sPassed);
    }
}
