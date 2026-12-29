package android.content;
import android.content.pm.PackageManager;
import android.content.res.Resources;
import android.net.Uri;
import java.io.File;
public class Context {
    public static final String NOTIFICATION_SERVICE = "notification";
    public static final String SHORTCUT_SERVICE = "shortcut";
    public static final String INPUT_METHOD_SERVICE = "input_method";
    public static final String WINDOW_SERVICE = "window";
    public Context getApplicationContext() { return null; }
    public File getFilesDir() { return null; }
    public String getPackageName() { return null; }
    public String getOpPackageName() { return null; }
    public Context createPackageContext(String pkg, int flags) { return null; }
    public int getDeviceId() { return 0; }
    public android.view.Display getDisplay() { return null; }
    public AttributionSource getAttributionSource() { return null; }
    public PackageManager getPackageManager() { return null; }
    public Resources getResources() { return null; }
    public Object getSystemService(String name) { return null; }
    public void startActivity(Intent intent) {}
    public void grantUriPermission(String toPackage, Uri uri, int modeFlags) {}
}
