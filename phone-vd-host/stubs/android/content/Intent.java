package android.content;
import android.net.Uri;
public class Intent {
    public static final String ACTION_VIEW = "android.intent.action.VIEW";
    public static final int FLAG_ACTIVITY_NEW_TASK = 0x10000000;
    public static final int FLAG_GRANT_READ_URI_PERMISSION = 0x00000001;
    public Intent() {}
    public Intent(String action) {}
    public Intent addCategory(String category) { return this; }
    public Intent(Context packageContext, Class<?> cls) {}
    public Intent setAction(String action) { return this; }
    public Intent setData(Uri data) { return this; }
    public Uri getData() { return null; }
    public Intent addFlags(int flags) { return this; }
    public Intent putExtra(String name, int value) { return this; }
    public Intent putExtra(String name, boolean value) { return this; }
    public Intent putExtra(String name, String value) { return this; }
    public String getAction() { return null; }
    public int getIntExtra(String name, int defaultValue) { return defaultValue; }
    public boolean getBooleanExtra(String name, boolean defaultValue) { return defaultValue; }
    public String getStringExtra(String name) { return null; }
}
