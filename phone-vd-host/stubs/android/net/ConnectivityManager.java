package android.net;
public class ConnectivityManager {
    public static class NetworkCallback {
        public void onLost(Network n) {}
        public void onAvailable(Network n) {}
        public void onLinkPropertiesChanged(Network n, LinkProperties p) {}
        public void onCapabilitiesChanged(Network n, NetworkCapabilities c) {}
    }
    public void registerNetworkCallback(NetworkRequest request, NetworkCallback callback) {}
    public LinkProperties getLinkProperties(Network n) { return null; }
    public NetworkCapabilities getNetworkCapabilities(Network n) { return null; }
}
