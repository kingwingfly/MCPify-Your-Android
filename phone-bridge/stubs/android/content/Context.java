package android.content;
import android.content.pm.PackageManager;
import android.content.res.AssetManager;
import java.io.File;
public class Context {
    public File getFilesDir() { return null; }
    public AssetManager getAssets() { return null; }
    public PackageManager getPackageManager() { return null; }
    public String getPackageName() { return ""; }
    public Context getApplicationContext() { return null; }
    public ContentResolver getContentResolver() { return null; }
    public void startActivity(Intent intent) {}
}
