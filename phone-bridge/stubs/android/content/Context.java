package android.content;
import android.content.pm.PackageManager;
import android.content.res.AssetManager;
import java.io.File;
public class Context {
    public File getFilesDir() { return null; }
    public AssetManager getAssets() { return null; }
    public PackageManager getPackageManager() { return null; }
    public String getPackageName() { return ""; }
    public String getOpPackageName() { return ""; }
    public Context getApplicationContext() { return null; }
    public Context createPackageContext(String pkg, int flags) { return null; }
    public int getDeviceId() { return 0; }
    public AttributionSource getAttributionSource() { return null; }
    public ContentResolver getContentResolver() { return null; }
    public void startActivity(Intent intent) {}
}
