package android.os;
public final class Bundle implements Parcelable {
    public Bundle() {}
    public void setClassLoader(ClassLoader loader) {}
    public void putInt(String key, int value) {}
    public void putBoolean(String key, boolean value) {}
    public void putString(String key, String value) {}
    public void putParcelable(String key, Parcelable value) {}
    public int getInt(String key, int defaultValue) { return defaultValue; }
    public String getString(String key) { return null; }
    public CharSequence getCharSequence(String key) { return null; }
    public CharSequence[] getCharSequenceArray(String key) { return null; }
    public boolean getBoolean(String key, boolean defaultValue) { return defaultValue; }
    public long getLong(String key, long defaultValue) { return defaultValue; }
    public <T extends Parcelable> T getParcelable(String key) { return null; }
    public Parcelable[] getParcelableArray(String key) { return null; }
    public boolean containsKey(String key) { return false; }
    public int describeContents() { return 0; }
    public void writeToParcel(Parcel dest, int flags) {}
    public static final Creator<Bundle> CREATOR = new Creator<Bundle>() {
        public Bundle createFromParcel(Parcel in) { return new Bundle(); }
        public Bundle[] newArray(int size) { return new Bundle[size]; }
    };
}
