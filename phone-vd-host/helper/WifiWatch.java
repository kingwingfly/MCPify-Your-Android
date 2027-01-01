package io.local.phonemcp;

import android.content.AttributionSource;
import android.content.Context;
import android.content.ContextWrapper;
import android.net.ConnectivityManager;
import android.net.LinkAddress;
import android.net.LinkProperties;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.NetworkRequest;
import android.net.wifi.SupplicantState;
import android.net.wifi.WifiConfiguration;
import android.net.wifi.WifiInfo;
import android.net.wifi.WifiManager;
import android.os.Looper;
import java.net.Inet4Address;
import java.net.InetAddress;
import java.net.NetworkInterface;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.util.concurrent.Semaphore;
import java.util.concurrent.TimeUnit;

/** Standalone DEX entry point for the daemon. No Wi-Fi permissions in the APKs. */
public final class WifiWatch {
    private final WifiManager wifi;
    private final ConnectivityManager connectivity;
    private final Semaphore changed = new Semaphore(0);

    private WifiWatch(Context system) {
        wifi = (WifiManager) system.getSystemService("wifi");
        connectivity = (ConnectivityManager) system.getSystemService("connectivity");
    }

    private static Context shellContext(Context system) throws Exception {
        // app_process has a system Context whose attribution is "android".
        // The network services must see the actual caller, UID 2000 and its
        // own package. Only wrap this helper's private, code-free Context.
        Context base = system.createPackageContext("com.android.shell", 0);
        Context shell = new ContextWrapper(base) {
            @Override public String getPackageName() { return "com.android.shell"; }
            @Override public String getOpPackageName() { return getPackageName(); }
            @Override public Context getApplicationContext() { return this; }
            @Override public AttributionSource getAttributionSource() {
                return new AttributionSource.Builder(android.os.Process.myUid())
                        .setPackageName(getPackageName()).build();
            }
        };
        java.lang.reflect.Method outer = base.getClass().getDeclaredMethod("setOuterContext", Context.class);
        outer.setAccessible(true);
        outer.invoke(base, shell);
        return shell;
    }

    // The fingerprint is compared only inside this daemon. Network IDs can be
    // reused. Never use a name, radio MAC, interface or subnet alone as proof.
    private String sample() throws Exception {
        Network net = wifi.getCurrentNetwork();
        if (net == null) return null;
        NetworkCapabilities caps = connectivity.getNetworkCapabilities(net);
        if (caps == null || !caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
                || !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_TRUSTED)
                || !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)) return null;

        WifiInfo info = wifi.getConnectionInfo();
        if (info == null || !info.isPrimary() || !info.isTrusted() || info.isEphemeral()
                || info.getSupplicantState() != SupplicantState.COMPLETED) return null;
        int auth = info.getCurrentSecurityType();
        if (auth != WifiInfo.SECURITY_TYPE_PSK && auth != WifiInfo.SECURITY_TYPE_SAE) return null;
        int id = info.getNetworkId();
        String ssid = info.getSSID();
        if (id < 0 || ssid == null || ssid.isEmpty() || "<unknown ssid>".equals(ssid)) return null;
        boolean saved = false;
        for (WifiConfiguration entry : wifi.getConfiguredNetworks()) {
            if (entry.networkId == id && ssid.equals(entry.SSID)) {
                saved = true;
                break;
            }
        }
        if (!saved) return null;

        LinkProperties link = connectivity.getLinkProperties(net);
        if (link == null || link.getInterfaceName() == null) return null;
        NetworkInterface iface = NetworkInterface.getByName(link.getInterfaceName());
        if (iface == null || !iface.isUp() || iface.getIndex() <= 0) return null;
        InetAddress ip = null;
        for (LinkAddress candidate : link.getLinkAddresses()) {
            InetAddress address = candidate.getAddress();
            if (!(address instanceof Inet4Address) || !address.isSiteLocalAddress()) continue;
            if (ip != null) return null;
            ip = address;
        }
        if (ip == null || !net.equals(wifi.getCurrentNetwork())) return null;
        String identity = id + "/" + auth + "/" + ssid;
        byte[] digest = MessageDigest.getInstance("SHA-384").digest(identity.getBytes(StandardCharsets.UTF_8));
        StringBuilder hex = new StringBuilder();
        for (byte b : digest) {
            hex.append(Character.forDigit((b & 255) >>> 4, 16));
            hex.append(Character.forDigit(b & 15, 16));
        }
        return "{\"profile\":\"" + hex + "\",\"net\":" + net.getNetworkHandle()
                + ",\"index\":" + iface.getIndex() + ",\"ip\":\"" + ip.getHostAddress() + "\"}";
    }

    private void run(boolean watch) throws Exception {
        if (watch) {
            // Listen passively. Never request a connection or change the user's radio.
            NetworkRequest request = new NetworkRequest.Builder()
                    .addTransportType(NetworkCapabilities.TRANSPORT_WIFI).build();
            connectivity.registerNetworkCallback(request, new ConnectivityManager.NetworkCallback() {
                @Override public void onAvailable(Network n) { changed.release(); }
                @Override public void onLost(Network n) { changed.release(); }
                @Override public void onLinkPropertiesChanged(Network n, LinkProperties p) { changed.release(); }
                @Override public void onCapabilitiesChanged(Network n, NetworkCapabilities c) { changed.release(); }
            });
        }
        do {
            changed.drainPermits();
            System.out.println(sample());
            if (System.out.checkError() || !watch) return;
            // A bounded heartbeat lets the daemon detect a stalled Android service.
            if (changed.tryAcquire(4, TimeUnit.SECONDS)) Thread.sleep(80);
        } while (true);
    }

    public static void main(String[] args) {
        int uid = android.os.Process.myUid();
        if ((uid != 0 && uid != 2000) || args.length != 1
                || !("check".equals(args[0]) || "watch".equals(args[0]))) System.exit(1);
        try {
            Looper.prepareMainLooper();
            Class<?> type = Class.forName("android.app.ActivityThread");
            Object thread = type.getMethod("systemMain").invoke(null);
            Context system = (Context) type.getMethod("getSystemContext").invoke(thread);
            if (uid == 2000) system = shellContext(system);
            new WifiWatch(system).run("watch".equals(args[0]));
            System.exit(0);
        } catch (Exception | LinkageError unavailable) {
            // The caller treats EOF as a failed check. Never print Wi-Fi data.
            System.exit(1);
        }
    }
}
