package android.os;
public final class Bundle implements Parcelable {
    public String getString(String key) { return null; }
    public CharSequence getCharSequence(String key) { return null; }
    public boolean getBoolean(String key, boolean defaultValue) { return defaultValue; }
    public long getLong(String key, long defaultValue) { return defaultValue; }
    public <T extends Parcelable> T getParcelable(String key) { return null; }
    public Parcelable[] getParcelableArray(String key) { return null; }
    public boolean containsKey(String key) { return false; }
}
