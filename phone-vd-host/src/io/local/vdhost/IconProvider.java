package io.local.vdhost;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.content.Context;
import android.content.Intent;
import android.database.Cursor;
import android.graphics.Bitmap;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.os.Process;
import android.util.Base64;
import android.util.Log;

import java.io.File;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.util.List;
import java.util.Locale;

/**
 * Non-exported read-only ContentProvider serving real target-app adaptive PNG icons cached under
 * `files/icons/` for `Icon.createWithAdaptiveBitmapContentUri(uri)` (zero W/Notification warnings).
 */
public final class IconProvider extends ContentProvider {
    private static final String TAG = "VdHostIconProvider";
    public static final String AUTHORITY = "io.local.vdhost.icons";
    private static final String DEFAULT_ICON_NAME = "default_vd.png";

    @Override
    public boolean onCreate() {
        return true;
    }

    @Override
    public Cursor query(Uri uri, String[] projection, String selection, String[] selectionArgs, String sortOrder) {
        return null;
    }

    @Override
    public String getType(Uri uri) {
        return "image/png";
    }

    @Override
    public Uri insert(Uri uri, ContentValues values) {
        return null;
    }

    @Override
    public int delete(Uri uri, String selection, String[] selectionArgs) {
        return 0;
    }

    @Override
    public int update(Uri uri, ContentValues values, String selection, String[] selectionArgs) {
        return 0;
    }

    @Override
    public ParcelFileDescriptor openFile(Uri uri, String mode) throws FileNotFoundException {
        if (!"r".equals(mode)) {
            throw new SecurityException("read_only_provider");
        }
        Context ctx = getContext();
        if (ctx == null || uri == null) {
            throw new FileNotFoundException("missing context or uri");
        }
        List<String> segments = uri.getPathSegments();
        if (segments == null || segments.size() != 1) {
            throw new FileNotFoundException("invalid icon uri path");
        }
        String seg = segments.get(0);
        if (!isSafeFileName(seg)) {
            throw new FileNotFoundException("invalid icon filename");
        }
        File dir = new File(ctx.getFilesDir(), "icons");
        File f = new File(dir, seg);
        if (!f.exists() || !f.isFile()) {
            throw new FileNotFoundException("icon not found: " + seg);
        }
        return ParcelFileDescriptor.open(f, ParcelFileDescriptor.MODE_READ_ONLY);
    }

    private static boolean isLowerHex64(String s) {
        if (s == null || s.length() != 64) return false;
        for (int i = 0; i < 64; i++) {
            char c = s.charAt(i);
            boolean hex = (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f');
            if (!hex) return false;
        }
        return true;
    }

    private static boolean isSafeFileName(String name) {
        if (DEFAULT_ICON_NAME.equals(name)) return true;
        if (name == null || name.length() != 73) return false;
        if (!name.startsWith("icon_") || !name.endsWith(".png")) return false;
        return isLowerHex64(name.substring(5, 69));
    }

    public static File iconsDir(Context ctx) {
        File dir = new File(ctx.getFilesDir(), "icons");
        if (!dir.exists()) {
            dir.mkdirs();
        }
        return dir;
    }

    public static String shaFileName(String sha256) {
        if (sha256 == null || sha256.length() != 64) return null;
        String lower = sha256.toLowerCase(Locale.US);
        if (!isLowerHex64(lower)) return null;
        return "icon_" + lower + ".png";
    }

    public static void storeIconFromBase64(Context ctx, String sha256, String pngB64) {
        if (ctx == null || pngB64 == null || pngB64.isEmpty()) return;
        String fileName = shaFileName(sha256);
        if (fileName == null) return;
        File dir = iconsDir(ctx);
        File target = new File(dir, fileName);
        if (target.exists() && target.length() > 0) return;

        byte[] bytes;
        try {
            bytes = Base64.decode(pngB64, Base64.DEFAULT);
        } catch (Throwable t) {
            Log.w(TAG, "Invalid base64 icon for sha=" + sha256);
            return;
        }
        if (bytes == null || bytes.length < 16 || bytes.length > 524_288) return;

        File tmp = new File(dir, fileName + ".tmp." + Process.myPid() + "." + Thread.currentThread().getId());
        FileOutputStream fos = null;
        try {
            fos = new FileOutputStream(tmp);
            fos.write(bytes);
            fos.flush();
            fos.close();
            fos = null;
            if (!tmp.renameTo(target)) {
                tmp.delete();
            }
        } catch (Throwable t) {
            Log.w(TAG, "Failed caching icon " + fileName + ": " + t.getMessage());
            try { tmp.delete(); } catch (Throwable ignored) {}
        } finally {
            if (fos != null) {
                try { fos.close(); } catch (Throwable ignored) {}
            }
        }
    }

    public static Uri ensureIconUri(Context ctx, String sha256) {
        File dir = iconsDir(ctx);
        String fileName = shaFileName(sha256);
        File f = fileName != null ? new File(dir, fileName) : null;
        if (f == null || !f.exists() || f.length() == 0) {
            fileName = DEFAULT_ICON_NAME;
            f = new File(dir, fileName);
            if (!f.exists() || f.length() == 0) {
                writeDefaultAdaptivePng(f);
            }
        }
        Uri uri = Uri.parse("content://" + AUTHORITY + "/" + fileName);
        try {
            ctx.grantUriPermission("com.android.systemui", uri, Intent.FLAG_GRANT_READ_URI_PERMISSION);
            ctx.grantUriPermission("android", uri, Intent.FLAG_GRANT_READ_URI_PERMISSION);
        } catch (Throwable t) {
            Log.w(TAG, "grantUriPermission failed: " + t.getMessage());
        }
        return uri;
    }

    private static void writeDefaultAdaptivePng(File out) {
        Bitmap bmp = Bitmap.createBitmap(162, 162, Bitmap.Config.ARGB_8888);
        bmp.eraseColor(0xFF0E1526);
        for (int y = 44; y < 118; y++) {
            int half = (y - 44) * 34 / 74;
            int color = y < 81 ? 0xFF38BDF8 : 0xFFC084FC;
            for (int x = 81 - half; x <= 81 + half; x++) {
                if (x >= 0 && x < 162) {
                    bmp.setPixel(x, y, color);
                }
            }
        }
        File tmp = new File(out.getParentFile(), out.getName() + ".tmp." + Process.myPid() + "." + Thread.currentThread().getId());
        FileOutputStream fos = null;
        try {
            fos = new FileOutputStream(tmp);
            bmp.compress(Bitmap.CompressFormat.PNG, 100, fos);
            fos.flush();
            fos.close();
            fos = null;
            if (!tmp.renameTo(out)) {
                tmp.delete();
            }
        } catch (Throwable t) {
            Log.w(TAG, "Failed writing default adaptive icon: " + t.getMessage());
            try { tmp.delete(); } catch (Throwable ignored) {}
        } finally {
            if (fos != null) {
                try { fos.close(); } catch (Throwable ignored) {}
            }
            if (!bmp.isRecycled()) bmp.recycle();
        }
    }
}
