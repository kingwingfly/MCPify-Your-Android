package android.content.pm;
import android.graphics.drawable.Drawable;
public abstract class PackageManager {
    public abstract java.util.List<ResolveInfo> queryIntentActivities(android.content.Intent intent, int flags);
    public static class NameNotFoundException extends Exception {}
    public abstract ApplicationInfo getApplicationInfo(String packageName, int flags) throws NameNotFoundException;
    public abstract int getPackageUid(String packageName, int flags) throws NameNotFoundException;
    public abstract CharSequence getApplicationLabel(ApplicationInfo info);
    public abstract Drawable getApplicationIcon(ApplicationInfo info);
    public abstract Drawable getApplicationIcon(String packageName) throws NameNotFoundException;
}
