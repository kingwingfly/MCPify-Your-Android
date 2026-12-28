package android.content;
import android.content.pm.PackageManager;
import android.content.res.AssetManager;
import android.content.res.Resources;
import java.io.File;
public class Context {
    public static final int MODE_PRIVATE = 0;
    public static final int RECEIVER_NOT_EXPORTED = 4;
    public static final String NOTIFICATION_SERVICE = "notification";
    public static final String KEYGUARD_SERVICE = "keyguard";
    public static final String UI_MODE_SERVICE = "uimode";
    public static final String SHORTCUT_SERVICE = "shortcut";
    public static final String POWER_SERVICE = "power";
    public static final String CLIPBOARD_SERVICE = "clipboard";
    public File getFilesDir() { return null; }
    public AssetManager getAssets() { return null; }
    public Resources getResources() { return null; }
    public SharedPreferences getSharedPreferences(String name, int mode) { return null; }
    public PackageManager getPackageManager() { return null; }
    public Object getSystemService(String name) { return null; }
    public String getPackageName() { return ""; }
    public String getOpPackageName() { return ""; }
    public Context getApplicationContext() { return null; }
    public Context createPackageContext(String pkg, int flags) { return null; }
    public int getDeviceId() { return 0; }
    public AttributionSource getAttributionSource() { return null; }
    public ContentResolver getContentResolver() { return null; }
    public void startActivity(Intent intent) {}
    public Intent registerReceiver(BroadcastReceiver receiver, IntentFilter filter, int flags) { return null; }
}
