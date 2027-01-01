package io.local.phonemcp;

import java.lang.reflect.Method;
import java.security.MessageDigest;

/**
 * Standalone DEX entry point. Only PackageManager supplies the current signer.
 * Never load classes or resources from the APK being inspected.
 */
public final class PeerIdentity {
    private static final int GET_SIGNING_CERTIFICATES = 0x08000000;

    public static void main(String[] args) throws Exception {
        boolean manager = args.length == 2 && "--shell-manager".equals(args[1]);
        if (args.length != 1 && !manager) throw new IllegalArgumentException("Expected one package");
        int flags = GET_SIGNING_CERTIFICATES | (manager ? 8 : 0); // GET_PROVIDERS
        Class<?> pm = Class.forName("android.content.pm.IPackageManager");
        Object service = Class.forName("android.app.AppGlobals").getMethod("getPackageManager").invoke(null);
        Object info;
        try {
            Method query = pm.getMethod("getPackageInfo", String.class, long.class, int.class);
            info = query.invoke(service, args[0], (long) flags, 0);
        } catch (NoSuchMethodException legacy) {
            Method query = pm.getMethod("getPackageInfo", String.class, int.class, int.class);
            info = query.invoke(service, args[0], flags, 0);
        }
        if (info == null || !args[0].equals(info.getClass().getField("packageName").get(info))
                || info.getClass().getField("sharedUserId").get(info) != null) {
            throw new SecurityException("Missing package or shared UID");
        }
        if (manager) {
            boolean owned = false;
            Object[] providers = (Object[]) info.getClass().getField("providers").get(info);
            if (providers != null) for (Object provider : providers) {
                Class<?> type = provider.getClass();
                if ("io.local.phonebridge.shizuku".equals(type.getField("authority").get(provider))
                        && "io.local.phonebridge.ShizukuReceiverProvider".equals(type.getField("name").get(provider))
                        && args[0].equals(type.getField("packageName").get(provider))) owned = true;
            }
            if (!owned) throw new SecurityException("Missing Manager provider");
        }
        Object signing = info.getClass().getField("signingInfo").get(info);
        Object[] signers = (Object[]) signing.getClass().getMethod("getApkContentsSigners").invoke(signing);
        if (signers == null || signers.length != 1) throw new SecurityException("Expected one signer");
        byte[] der = (byte[]) signers[0].getClass().getMethod("toByteArray").invoke(signers[0]);
        StringBuilder digest = new StringBuilder();
        for (byte b : MessageDigest.getInstance("SHA-384").digest(der)) {
            digest.append(Character.forDigit((b & 255) >>> 4, 16));
            digest.append(Character.forDigit(b & 15, 16));
        }
        Object app = info.getClass().getField("applicationInfo").get(info);
        int uid = app.getClass().getField("uid").getInt(app);
        String path = (String) app.getClass().getField("sourceDir").get(app);
        System.out.println(args[0] + " " + uid + " " + digest + " " + path);
        // This is a one-shot app_process entry point. Don't leave the caller
        // waiting for the runtime's idle shutdown after a complete response.
        if (System.out.checkError()) throw new java.io.IOException("Identity output failed");
        System.exit(0);
    }
}
