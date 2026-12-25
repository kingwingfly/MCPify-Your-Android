package io.local.phonebridge;

import android.content.ComponentName;
import android.os.Bundle;
import android.os.IBinder;
import android.os.Parcel;

/**
 * Pure-Java Shizuku v13 Binder protocol constants and Parcel codecs verified verbatim
 * against upstream RikkaApps/Shizuku-API (`IShizukuService.aidl`, `IShizukuApplication.aidl`,
 * `IShizukuServiceConnection.aidl`, `IRemoteProcess.aidl`, `ShizukuApiConstants.java`, `Shizuku.java`).
 * Included ONLY in phone-bridge-noroot.apk.
 */
public final class ShizukuProtocol {
    private ShizukuProtocol() {}

    public static final int API_VERSION = 13;

    // AIDL Interface descriptors
    public static final String DESCRIPTOR_SERVICE = "moe.shizuku.server.IShizukuService";
    public static final String DESCRIPTOR_APPLICATION = "moe.shizuku.server.IShizukuApplication";
    public static final String DESCRIPTOR_SERVICE_CONNECTION = "moe.shizuku.server.IShizukuServiceConnection";
    public static final String DESCRIPTOR_REMOTE_PROCESS = "moe.shizuku.server.IRemoteProcess";

    // ShizukuProvider constants
    public static final String METHOD_SEND_BINDER = "sendBinder";
    public static final String METHOD_GET_BINDER = "getBinder";
    public static final String EXTRA_BINDER = "moe.shizuku.privileged.api.intent.extra.BINDER";
    public static final String PERMISSION_API_V23 = "moe.shizuku.manager.permission.API_V23";

    // IShizukuService.aidl transaction codes (IBinder.FIRST_CALL_TRANSACTION [1] + AIDL explicit id)
    public static final int TX_GET_VERSION = IBinder.FIRST_CALL_TRANSACTION + 2;                  // 3
    public static final int TX_GET_UID = IBinder.FIRST_CALL_TRANSACTION + 3;                      // 4
    public static final int TX_CHECK_PERMISSION = IBinder.FIRST_CALL_TRANSACTION + 4;             // 5
    public static final int TX_NEW_PROCESS = IBinder.FIRST_CALL_TRANSACTION + 7;                  // 8
    public static final int TX_GET_SELINUX_CONTEXT = IBinder.FIRST_CALL_TRANSACTION + 8;          // 9
    public static final int TX_ADD_USER_SERVICE = IBinder.FIRST_CALL_TRANSACTION + 11;            // 12
    public static final int TX_REMOVE_USER_SERVICE = IBinder.FIRST_CALL_TRANSACTION + 12;         // 13
    public static final int TX_ATTACH_APPLICATION_V11 = IBinder.FIRST_CALL_TRANSACTION + 13;      // 14
    public static final int TX_REQUEST_PERMISSION = IBinder.FIRST_CALL_TRANSACTION + 14;          // 15
    public static final int TX_CHECK_SELF_PERMISSION = IBinder.FIRST_CALL_TRANSACTION + 15;       // 16
    public static final int TX_SHOULD_SHOW_RATIONALE = IBinder.FIRST_CALL_TRANSACTION + 16;       // 17
    public static final int TX_ATTACH_APPLICATION_V13 = IBinder.FIRST_CALL_TRANSACTION + 17;      // 18

    // IShizukuApplication.aidl transaction codes (FIRST_CALL_TRANSACTION + explicit id)
    public static final int TX_APP_BIND_APPLICATION = IBinder.FIRST_CALL_TRANSACTION + 1;         // 2
    public static final int TX_APP_DISPATCH_PERMISSION_RESULT = IBinder.FIRST_CALL_TRANSACTION + 2; // 3

    // IShizukuServiceConnection.aidl transaction codes (sequential, no explicit id)
    public static final int TX_CONN_CONNECTED = IBinder.FIRST_CALL_TRANSACTION;                   // 1
    public static final int TX_CONN_DIED = IBinder.FIRST_CALL_TRANSACTION + 1;                    // 2

    // IRemoteProcess.aidl transaction codes (sequential, no explicit id)
    public static final int TX_PROC_WAIT_FOR = IBinder.FIRST_CALL_TRANSACTION + 3;                // 4
    public static final int TX_PROC_EXIT_VALUE = IBinder.FIRST_CALL_TRANSACTION + 4;              // 5
    public static final int TX_PROC_DESTROY = IBinder.FIRST_CALL_TRANSACTION + 5;                 // 6
    public static final int TX_PROC_ALIVE = IBinder.FIRST_CALL_TRANSACTION + 6;                   // 7

    // UserService lifecycle destroy code (ShizukuApiConstants.USER_SERVICE_TRANSACTION_destroy)
    public static final int USER_SERVICE_TX_DESTROY = 16777115;

    // Bundle keys from ShizukuApiConstants.java
    public static final String ATTACH_PACKAGE_NAME = "shizuku:attach-package-name";
    public static final String ATTACH_API_VERSION = "shizuku:attach-api-version";

    public static final String REPLY_SERVER_VERSION = "shizuku:attach-reply-version";
    public static final String REPLY_SERVER_PATCH_VERSION = "shizuku:attach-reply-patch-version";
    public static final String REPLY_SERVER_UID = "shizuku:attach-reply-uid";
    public static final String REPLY_SERVER_SECONTEXT = "shizuku:attach-reply-secontext";
    public static final String REPLY_PERMISSION_GRANTED = "shizuku:attach-reply-permission-granted";
    public static final String REPLY_SHOULD_SHOW_RATIONALE = "shizuku:attach-reply-should-show-request-permission-rationale";
    public static final String REPLY_PERMISSION_ALLOWED = "shizuku:request-permission-reply-allowed";

    public static final String USER_SERVICE_ARG_TAG = "shizuku:user-service-arg-tag";
    public static final String USER_SERVICE_ARG_COMPONENT = "shizuku:user-service-arg-component";
    public static final String USER_SERVICE_ARG_DEBUGGABLE = "shizuku:user-service-arg-debuggable";
    public static final String USER_SERVICE_ARG_VERSION_CODE = "shizuku:user-service-arg-version-code";
    public static final String USER_SERVICE_ARG_PROCESS_NAME = "shizuku:user-service-arg-process-name";
    public static final String USER_SERVICE_ARG_DAEMON = "shizuku:user-service-arg-daemon";
    public static final String USER_SERVICE_ARG_USE_32_BIT = "shizuku:user-service-arg-use-32-bit-app-process";
    public static final String USER_SERVICE_ARG_REMOVE = "shizuku:user-service-remove";

    public static void writeAttachV13(Parcel data, IBinder appCallback, String packageName) {
        Bundle args = new Bundle();
        args.putInt(ATTACH_API_VERSION, API_VERSION);
        args.putString(ATTACH_PACKAGE_NAME, packageName);
        data.writeInterfaceToken(DESCRIPTOR_SERVICE);
        data.writeStrongBinder(appCallback);
        data.writeInt(1);
        args.writeToParcel(data, 0);
    }

    public static void writeAttachV11(Parcel data, IBinder appCallback, String packageName) {
        data.writeInterfaceToken(DESCRIPTOR_SERVICE);
        data.writeStrongBinder(appCallback);
        data.writeString(packageName);
    }

    public static void writeCheckSelfPermission(Parcel data) {
        data.writeInterfaceToken(DESCRIPTOR_SERVICE);
    }

    public static void writeRequestPermission(Parcel data, int requestCode) {
        data.writeInterfaceToken(DESCRIPTOR_SERVICE);
        data.writeInt(requestCode);
    }

    public static void writeAddUserService(Parcel data, IBinder connBinder, ComponentName component,
                                           String tag, String processSuffix, int versionCode, boolean daemon) {
        Bundle args = new Bundle();
        args.putParcelable(USER_SERVICE_ARG_COMPONENT, component);
        args.putBoolean(USER_SERVICE_ARG_DEBUGGABLE, false);
        args.putInt(USER_SERVICE_ARG_VERSION_CODE, versionCode);
        args.putBoolean(USER_SERVICE_ARG_DAEMON, daemon);
        args.putBoolean(USER_SERVICE_ARG_USE_32_BIT, false);
        args.putString(USER_SERVICE_ARG_PROCESS_NAME, processSuffix);
        if (tag != null) {
            args.putString(USER_SERVICE_ARG_TAG, tag);
        }
        data.writeInterfaceToken(DESCRIPTOR_SERVICE);
        data.writeStrongBinder(connBinder);
        data.writeInt(1);
        args.writeToParcel(data, 0);
    }

    public static void writeRemoveUserService(Parcel data, ComponentName component, String tag, boolean remove) {
        Bundle args = new Bundle();
        args.putParcelable(USER_SERVICE_ARG_COMPONENT, component);
        if (tag != null) {
            args.putString(USER_SERVICE_ARG_TAG, tag);
        }
        args.putBoolean(USER_SERVICE_ARG_REMOVE, remove);
        data.writeInterfaceToken(DESCRIPTOR_SERVICE);
        data.writeStrongBinder(null);
        data.writeInt(1);
        args.writeToParcel(data, 0);
    }

    public static void writeNewProcess(Parcel data, String[] cmd, String[] env, String dir) {
        data.writeInterfaceToken(DESCRIPTOR_SERVICE);
        data.writeStringArray(cmd);
        data.writeStringArray(env);
        data.writeString(dir);
    }
}
