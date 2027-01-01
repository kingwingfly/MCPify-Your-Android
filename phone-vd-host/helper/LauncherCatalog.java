package io.local.phonemcp;

import android.content.Context;
import android.content.Intent;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.drawable.Drawable;
import android.os.Looper;
import android.util.Base64;
import io.local.vdhost.MiniJson;
import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.InputStreamReader;
import java.util.HashSet;

/** Private pipe to the daemon. Reuse the VM, never a previous launcher query. */
public final class LauncherCatalog {
    // A bounded second pass keeps enumeration fast on phones with hundreds of apps.
    // The daemon sends package names on stdin so they never appear in process listings.
    private static String icon(ResolveInfo entry, PackageManager pm) {
        final int size = 72;
        Bitmap bitmap = null;
        try {
            Drawable drawable = entry.loadIcon(pm);
            if (drawable == null) return null;
            bitmap = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888);
            drawable.setBounds(0, 0, size, size);
            drawable.draw(new Canvas(bitmap));
            ByteArrayOutputStream png = new ByteArrayOutputStream();
            if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, png) || png.size() > 24576) return null;
            return Base64.encodeToString(png.toByteArray(), Base64.NO_WRAP);
        } catch (RuntimeException unavailable) {
            return null;
        } finally {
            if (bitmap != null) bitmap.recycle();
        }
    }

    public static void main(String[] args) throws Exception {
        if (args.length != 1 || !"--pipe".equals(args[0])) throw new IllegalArgumentException();
        Looper.prepareMainLooper();
        Class<?> type = Class.forName("android.app.ActivityThread");
        Object thread = type.getMethod("systemMain").invoke(null);
        Context system = (Context) type.getMethod("getSystemContext").invoke(thread);
        BufferedReader reader = new BufferedReader(new InputStreamReader(System.in, "UTF-8"));
        String line;
        while ((line = reader.readLine()) != null) {
            HashSet<String> requested = new HashSet<>();
            if (!line.isEmpty()) {
                for (String pkg : line.split(" ", -1)) {
                    if (requested.size() >= 16 || pkg.isEmpty() || pkg.length() > 255 || !requested.add(pkg)) {
                        throw new IllegalArgumentException();
                    }
                }
            }
            System.out.println(query(system.getPackageManager(), requested));
            if (System.out.checkError()) break;
        }
        System.exit(0);
    }

    private static String query(PackageManager pm, HashSet<String> requested) {
        boolean icons = !requested.isEmpty();
        Intent intent = new Intent("android.intent.action.MAIN").addCategory("android.intent.category.LAUNCHER");
        HashSet<String> seen = new HashSet<>();
        StringBuilder result = new StringBuilder("{");
        for (ResolveInfo entry : pm.queryIntentActivities(intent, 0)) {
            if (seen.size() >= 1024 || (icons && requested.isEmpty())) break;
            ActivityInfo activity = entry.activityInfo;
            if (activity == null || !activity.exported) continue;
            String pkg = activity.packageName;
            if (pkg == null || pkg.length() > 255 || !seen.add(pkg)) continue;
            // Only the same exported launcher activities can supply a thumbnail.
            if (icons) {
                if (!requested.remove(pkg)) continue;
                String value = icon(entry, pm);
                if (value == null) continue;
                if (result.length() > 1) result.append(',');
                MiniJson.appendQuoted(result, pkg);
                result.append(':');
                MiniJson.appendQuoted(result, value);
                continue;
            }
            // Android labels are untrusted display text.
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
        }
        return result.append('}').toString();
    }
}
