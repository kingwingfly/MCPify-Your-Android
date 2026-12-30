package io.local.phonemcp;

import android.content.Context;
import android.content.Intent;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.os.Looper;
import io.local.vdhost.MiniJson;
import java.util.HashSet;

/** One-shot, user-0 launcher query for the daemon's trusted DEX only. */
public final class LauncherCatalog {
    public static void main(String[] args) throws Exception {
        Looper.prepareMainLooper();
        Class<?> type = Class.forName("android.app.ActivityThread");
        Object thread = type.getMethod("systemMain").invoke(null);
        Context system = (Context) type.getMethod("getSystemContext").invoke(thread);
        PackageManager pm = system.getPackageManager();
        Intent intent = new Intent("android.intent.action.MAIN").addCategory("android.intent.category.LAUNCHER");
        HashSet<String> seen = new HashSet<>();
        StringBuilder result = new StringBuilder("{");
        for (ResolveInfo entry : pm.queryIntentActivities(intent, 0)) {
            ActivityInfo activity = entry.activityInfo;
            if (activity == null || !activity.exported) continue;
            String pkg = activity.packageName;
            if (pkg == null || pkg.length() > 255 || !seen.add(pkg)) continue;
            // Android labels are untrusted display text. Never return icons,
            // paths, component names or data for another Android profile.
            String label = pkg;
            try {
                CharSequence name = entry.loadLabel(pm);
                if (name != null && name.length() > 0 && name.length() <= 96) label = name.toString();
            } catch (RuntimeException removed) {
                // An update or uninstall can invalidate a resource during enumeration.
            }
            if (seen.size() > 1) result.append(',');
            MiniJson.appendQuoted(result, pkg);
            result.append(':');
            MiniJson.appendQuoted(result, label);
            if (seen.size() >= 1024) break;
        }
        System.out.println(result.append('}'));
        System.exit(System.out.checkError() ? 1 : 0);
    }
}
