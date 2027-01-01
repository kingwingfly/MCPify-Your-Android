package android.net;
public final class NetworkCapabilities {
    public static final int TRANSPORT_WIFI = 1;
    public static final int NET_CAPABILITY_TRUSTED = 14;
    public static final int NET_CAPABILITY_NOT_VPN = 15;
    public boolean hasCapability(int cap) { return false; }
    public boolean hasTransport(int type) { return false; }
}
