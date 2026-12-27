package android.content;
public interface SharedPreferences {
    String getString(String key, String defValue);
    java.util.Set<String> getStringSet(String key, java.util.Set<String> defValue);
    Editor edit();
    interface Editor {
        Editor putString(String key, String value);
        Editor putStringSet(String key, java.util.Set<String> values);
        void apply();
    }
}
