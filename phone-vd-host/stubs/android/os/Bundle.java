package android.os;
public final class Bundle implements Parcelable {
    public Bundle() {}
    public void putInt(String key, int value) {}
    public int getInt(String key, int defaultValue) { return defaultValue; }
    public void putBoolean(String key, boolean value) {}
    public void putString(String key, String value) {}
    public void putCharSequence(String key, CharSequence value) {}
    public void putBinder(String key, IBinder value) {}
    public IBinder getBinder(String key) { return null; }
    public String getString(String key) { return null; }
    public CharSequence getCharSequence(String key) { return null; }
    public boolean getBoolean(String key, boolean defaultValue) { return defaultValue; }
    public long getLong(String key, long defaultValue) { return defaultValue; }
    public <T extends Parcelable> T getParcelable(String key) { return null; }
    public Parcelable[] getParcelableArray(String key) { return null; }
    public boolean containsKey(String key) { return false; }
}
