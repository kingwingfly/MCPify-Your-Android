package android.net.wifi;
public class WifiInfo {
    public static final int SECURITY_TYPE_PSK = 2;
    public static final int SECURITY_TYPE_SAE = 4;
    public int getNetworkId() { return -1; }
    public String getSSID() { return null; }
    public int getCurrentSecurityType() { return -1; }
    public SupplicantState getSupplicantState() { return null; }
    public boolean isPrimary() { return false; }
    public boolean isTrusted() { return false; }
    public boolean isEphemeral() { return true; }
}
