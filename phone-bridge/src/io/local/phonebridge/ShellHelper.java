package io.local.phonebridge;

import android.accessibilityservice.AccessibilityServiceInfo;
import android.app.UiAutomation;
import android.app.UiAutomationConnection;
import android.content.AttributionSource;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.Context;
import android.content.ContextWrapper;
import android.content.IClipboard;
import android.content.pm.ApplicationInfo;
import android.graphics.Bitmap;
import android.graphics.PixelFormat;
import android.graphics.Rect;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.os.Looper;
import android.os.PersistableBundle;
import android.os.Process;
import android.os.ServiceManager;
import android.util.Base64;
import android.util.SparseArray;
import android.view.Display;
import android.view.IWindowManager;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;

import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.InputStreamReader;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * Bundled in Prism's base.apk classes.dex (zero /data/local/tmp/*.dex artifacts).
 * Invoked by the local daemon as UID 2000 (u:r:shell:s0) via:
 *   CLASSPATH=<base.apk> app_process64 /system/bin io.local.phonebridge.ShellHelper worker
 *
 * Verified Android 17 (SDK 37) invariants:
 * - Looper.prepareMainLooper() mandatory before UiAutomation.connect() and DisplayManager creation
 * - Multi-VD Pool (MAX_VIRTUAL_DISPLAYS = 3) backed by per-VD ImageReader RGBA_8888 + cached Bitmap
 * - Base flag mask 0x0001EDCB omits VIRTUAL_DISPLAY_FLAG_SECURE (0x4) & ALWAYS_UNLOCKED (0x1000);
 *   0x0001FDCB adds ALWAYS_UNLOCKED ONLY when allow_lockscreen == true (still omits SECURE)
 * - Display 0: fast getRootInActiveWindow(); Display >0: FLAG_RETRIEVE_INTERACTIVE_WINDOWS + getWindowsOnAllDisplays()
 * - SDK 37 4-arg IClipboard with EXTRA_IS_SENSITIVE & fail-closed lockscreen clipboard protection
 */
public final class ShellHelper {
    private static final String CALLING_PKG = "com.android.shell";
    private static final int MAX_NODES = 2000;
    private static final int MAX_DEPTH = 48;

    private static final int MAX_VIRTUAL_DISPLAYS = 3;
    private static final int VD_FLAGS_LOCKSCREEN_OFF = 0x0001EDCB;
    private static final int VD_FLAGS_LOCKSCREEN_ON  = 0x0001FDCB;
    private static final int VD_DEFAULT_WIDTH = 1080;
    private static final int VD_DEFAULT_HEIGHT = 2340;
    private static final int VD_DEFAULT_DPI = 440;
    private static final String VD_DEFAULT_NAME = "default";
    private static final int VD_MIN_DIM = 240;
    private static final int VD_MAX_DIM = 4096;
    private static final int VD_MIN_DPI = 120;
    private static final int VD_MAX_DPI = 640;

    private static final Object VD_LOCK = new Object();

    private static Context sFakeShellContext = null;
    private static HandlerThread sVdImgHt = null;
    private static Handler sVdImgHandler = null;
    private static final LinkedHashMap<Integer, VdEntry> sVds = new LinkedHashMap<Integer, VdEntry>();

    private static final class VdEntry {
        final int displayId;
        final String name;
        final int width;
        final int height;
        final int dpi;
        final boolean allowLockscreen;
        final VirtualDisplay vd;
        final ImageReader reader;
        final Object imgLock = new Object();
        Image latestImage = null;
        Bitmap cachedBitmap = null;
        volatile boolean closed = false;

        VdEntry(int displayId, String name, int width, int height, int dpi, boolean allowLockscreen,
                VirtualDisplay vd, ImageReader reader) {
            this.displayId = displayId;
            this.name = name;
            this.width = width;
            this.height = height;
            this.dpi = dpi;
            this.allowLockscreen = allowLockscreen;
            this.vd = vd;
            this.reader = reader;
        }

        void closeQuietly() {
            closed = true;
            synchronized (imgLock) {
                if (latestImage != null) {
                    try { latestImage.close(); } catch (Throwable ignored) {}
                    latestImage = null;
                }
                if (cachedBitmap != null) {
                    try {
                        if (!cachedBitmap.isRecycled()) {
                            cachedBitmap.recycle();
                        }
                    } catch (Throwable ignored) {}
                    cachedBitmap = null;
                }
            }
            if (vd != null) {
                try { vd.release(); } catch (Throwable ignored) {}
            }
            if (reader != null) {
                try { reader.close(); } catch (Throwable ignored) {}
            }
        }
    }

    private ShellHelper() {}

    public static void main(String[] args) throws Exception {
        Looper.prepareMainLooper();
        Runtime.getRuntime().addShutdownHook(new Thread(new Runnable() {
            @Override
            public void run() {
                cleanupAllVirtualDisplaysQuietly();
            }
        }, "LocalBridgeVdCleanup"));

        String cmd = args.length > 0 ? args[0] : "dump";

        HandlerThread ht = new HandlerThread("LocalBridgeShellHelper");
        ht.start();
        try {
            if ("worker".equals(cmd)) {
                System.out.println("{\"ready\":true,\"uid\":" + Process.myUid() + ",\"pid\":" + Process.myPid() + "}");
                System.out.flush();
                BufferedReader br = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
                String line;
                while ((line = br.readLine()) != null) {
                    line = line.trim();
                    if (line.isEmpty()) continue;
                    if ("quit".equals(line)) break;
                    String resp = dispatchLine(ht, line);
                    if (resp == null) break;
                    System.out.println(resp);
                    System.out.flush();
                }
            } else {
                StringBuilder joined = new StringBuilder(cmd);
                for (int i = 1; i < args.length; i++) {
                    joined.append(' ').append(args[i]);
                }
                String resp = dispatchLine(ht, joined.toString());
                if (resp != null) {
                    System.out.println(resp);
                    System.out.flush();
                }
            }
        } finally {
            cleanupAllVirtualDisplaysQuietly();
            synchronized (VD_LOCK) {
                if (sVdImgHt != null) {
                    try { sVdImgHt.quitSafely(); } catch (Throwable ignored) {}
                    sVdImgHt = null;
                    sVdImgHandler = null;
                }
            }
            ht.quitSafely();
        }
    }

    private static String dispatchLine(HandlerThread ht, String line) {
        try {
            if (line.startsWith("{")) {
                Map<String, Object> req = MiniJson.parseObject(line);
                String c = MiniJson.getString(req, "cmd");
                if ("quit".equals(c)) return null;
                if ("dump".equals(c)) {
                    boolean compressed = MiniJson.getBool(req, "compressed", true);
                    int displayId = MiniJson.getInt(req, "display_id", 0);
                    return runFastDump(ht, compressed, displayId);
                }
                if ("vd-create".equals(c)) {
                    int w = MiniJson.getInt(req, "width", VD_DEFAULT_WIDTH);
                    int h = MiniJson.getInt(req, "height", VD_DEFAULT_HEIGHT);
                    int dpi = MiniJson.getInt(req, "dpi", VD_DEFAULT_DPI);
                    String name = MiniJson.getString(req, "name");
                    boolean allowLockscreen = MiniJson.getBool(req, "allow_lockscreen", false);
                    return runVdCreate(w, h, dpi, name, allowLockscreen);
                }
                if ("vd-info".equals(c) || "vd-list".equals(c)) {
                    return runVdList();
                }
                if ("vd-destroy".equals(c)) {
                    boolean all = MiniJson.getBool(req, "all", false);
                    int displayId = MiniJson.getInt(req, "display_id", -1);
                    return runVdDestroy(displayId, all);
                }
                if ("vd-grab".equals(c)) {
                    int displayId = MiniJson.getInt(req, "display_id", -1);
                    return runVdGrab(ht, displayId);
                }
                if ("clip-get".equals(c)) {
                    return runClipGet();
                }
                if ("clip-set".equals(c)) {
                    String text = MiniJson.getString(req, "text");
                    if (text == null) return errJson("missing_text");
                    boolean sens = MiniJson.getBool(req, "sensitive", false);
                    return runClipSet(text, sens);
                }
                if ("clip-paste".equals(c)) {
                    String text = MiniJson.getString(req, "text");
                    if (text == null) return errJson("missing_text");
                    int displayId = MiniJson.getInt(req, "display_id", 0);
                    return runClipPaste(text, displayId);
                }
                return errJson("unknown_cmd");
            }

            if ("dump".equals(line) || line.startsWith("dump ")) {
                return runFastDump(ht, line.contains("--compressed"), 0);
            }
            if ("vd-info".equals(line) || "vd-list".equals(line)) {
                return runVdList();
            }
            if ("vd-destroy".equals(line)) {
                return runVdDestroy(-1, true);
            }
            if ("vd-grab".equals(line)) {
                return runVdGrab(ht, -1);
            }
            if ("clip-get".equals(line)) {
                return runClipGet();
            }
            if (line.startsWith("clip-set ")) {
                String text = decodeB64Arg(line.substring("clip-set ".length()).trim());
                return runClipSet(text, false);
            }
            if (line.startsWith("clip-paste ")) {
                String text = decodeB64Arg(line.substring("clip-paste ".length()).trim());
                return runClipPaste(text, 0);
            }
            return errJson("unknown_cmd");
        } catch (Throwable t) {
            return errJson(t.getClass().getSimpleName() + ": " + t.getMessage());
        }
    }

    private static String decodeB64Arg(String b64) {
        if (b64.isEmpty()) return "";
        return new String(Base64.decode(b64, Base64.DEFAULT), StandardCharsets.UTF_8);
    }

    // ------------------------------------------------------------------
    // Multi-VirtualDisplay Pool Engine (MAX_VIRTUAL_DISPLAYS = 3)
    // ------------------------------------------------------------------

    private static Context getOrCreateFakeShellContextLocked() throws Exception {
        if (sFakeShellContext != null) {
            return sFakeShellContext;
        }
        Class<?> atClass = Class.forName("android.app.ActivityThread");
        Constructor<?> atCtor = atClass.getDeclaredConstructor();
        atCtor.setAccessible(true);
        Object at = atCtor.newInstance();

        Field sCur = atClass.getDeclaredField("sCurrentActivityThread");
        sCur.setAccessible(true);
        sCur.set(null, at);

        Field mSys = atClass.getDeclaredField("mSystemThread");
        mSys.setAccessible(true);
        mSys.setBoolean(at, true);

        try {
            Class<?> ccClass = Class.forName("android.app.ConfigurationController");
            Class<?> atiClass = Class.forName("android.app.ActivityThreadInternal");
            Constructor<?> ccCtor = ccClass.getDeclaredConstructor(atiClass);
            ccCtor.setAccessible(true);
            Object cc = ccCtor.newInstance(at);
            Field mCc = atClass.getDeclaredField("mConfigurationController");
            mCc.setAccessible(true);
            mCc.set(at, cc);
        } catch (Throwable ignored) {}

        try {
            Class<?> abdClass = Class.forName("android.app.ActivityThread$AppBindData");
            Constructor<?> abdCtor = abdClass.getDeclaredConstructor();
            abdCtor.setAccessible(true);
            Object abd = abdCtor.newInstance();
            ApplicationInfo ai = new ApplicationInfo();
            ai.packageName = CALLING_PKG;
            Field aiField = abdClass.getDeclaredField("appInfo");
            aiField.setAccessible(true);
            aiField.set(abd, ai);
            Field mBa = atClass.getDeclaredField("mBoundApplication");
            mBa.setAccessible(true);
            mBa.set(at, abd);
        } catch (Throwable ignored) {}

        Method getSysCtx = atClass.getDeclaredMethod("getSystemContext");
        Context sysCtx = (Context) getSysCtx.invoke(at);
        sFakeShellContext = new FakeShellContext(sysCtx);
        return sFakeShellContext;
    }

    private static final class FakeShellContext extends ContextWrapper {
        FakeShellContext(Context base) {
            super(base);
        }
        @Override public String getPackageName() { return CALLING_PKG; }
        @Override public String getOpPackageName() { return CALLING_PKG; }
        @Override public Context getApplicationContext() { return this; }
        @Override public Context createPackageContext(String pkg, int flags) { return this; }
        @Override public int getDeviceId() { return 0; }
        @Override public AttributionSource getAttributionSource() {
            return new AttributionSource.Builder(Process.myUid())
                    .setPackageName(CALLING_PKG)
                    .build();
        }
    }

    private static void ensureVdImgThreadLocked() {
        if (sVdImgHt == null) {
            sVdImgHt = new HandlerThread("LocalBridgeVdImg");
            sVdImgHt.start();
            sVdImgHandler = new Handler(sVdImgHt.getLooper());
        }
    }

    private static void cleanupAllVirtualDisplaysQuietly() {
        synchronized (VD_LOCK) {
            for (VdEntry e : sVds.values()) {
                e.closeQuietly();
            }
            sVds.clear();
        }
    }

    private static void setDisplayImePolicyQuietly(int displayId, int policy) {
        try {
            IBinder wb = ServiceManager.getService("window");
            if (wb == null) return;
            IWindowManager wm = IWindowManager.Stub.asInterface(wb);
            if (wm == null) return;
            wm.getClass().getMethod("setDisplayImePolicy", int.class, int.class).invoke(wm, displayId, policy);
        } catch (Throwable ignored) {}
    }

    private static String runVdCreate(int width, int height, int dpi, String rawName, boolean allowLockscreen) {
        if (width < VD_MIN_DIM || width > VD_MAX_DIM
                || height < VD_MIN_DIM || height > VD_MAX_DIM
                || dpi < VD_MIN_DPI || dpi > VD_MAX_DPI) {
            return errJson("invalid_vd_dimensions");
        }
        String name = (rawName == null || rawName.trim().isEmpty()) ? VD_DEFAULT_NAME : rawName.trim();
        if (name.length() > 48) {
            name = name.substring(0, 48);
        }
        int vdFlags = allowLockscreen ? VD_FLAGS_LOCKSCREEN_ON : VD_FLAGS_LOCKSCREEN_OFF;

        synchronized (VD_LOCK) {
            VdEntry existingByName = null;
            for (VdEntry e : sVds.values()) {
                if (name.equals(e.name)) {
                    existingByName = e;
                    break;
                }
            }
            if (existingByName != null) {
                if (existingByName.width == width
                        && existingByName.height == height
                        && existingByName.dpi == dpi
                        && existingByName.allowLockscreen == allowLockscreen) {
                    return "{\"ok\":true,\"display_id\":" + existingByName.displayId
                            + ",\"name\":" + MiniJson.quote(existingByName.name)
                            + ",\"width\":" + existingByName.width
                            + ",\"height\":" + existingByName.height
                            + ",\"dpi\":" + existingByName.dpi
                            + ",\"allow_lockscreen\":" + existingByName.allowLockscreen
                            + ",\"created\":false}";
                }
                sVds.remove(existingByName.displayId);
                existingByName.closeQuietly();
            } else if (sVds.size() >= MAX_VIRTUAL_DISPLAYS) {
                return errJson("MAX_VIRTUAL_DISPLAYS_REACHED");
            }

            ImageReader reader = null;
            VirtualDisplay vd = null;
            try {
                Context fakeCtx = getOrCreateFakeShellContextLocked();
                ensureVdImgThreadLocked();

                reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 3);
                final VdEntry[] entryHolder = new VdEntry[1];
                reader.setOnImageAvailableListener(new ImageReader.OnImageAvailableListener() {
                    @Override
                    public void onImageAvailable(ImageReader r) {
                        Image img;
                        try {
                            img = r.acquireLatestImage();
                        } catch (Throwable ignored) {
                            return;
                        }
                        if (img == null) return;
                        VdEntry entry = entryHolder[0];
                        if (entry == null || entry.closed) {
                            try { img.close(); } catch (Throwable ignored) {}
                            return;
                        }
                        synchronized (entry.imgLock) {
                            if (entry.closed) {
                                try { img.close(); } catch (Throwable ignored) {}
                                return;
                            }
                            if (entry.latestImage != null) {
                                try { entry.latestImage.close(); } catch (Throwable ignored) {}
                            }
                            entry.latestImage = img;
                        }
                    }
                }, sVdImgHandler);

                Constructor<DisplayManager> dmCtor = DisplayManager.class.getDeclaredConstructor(Context.class);
                dmCtor.setAccessible(true);
                DisplayManager dm = dmCtor.newInstance(fakeCtx);

                String osVdName = "prism_vd_" + name;
                vd = dm.createVirtualDisplay(osVdName, width, height, dpi, reader.getSurface(), vdFlags);
                if (vd == null || vd.getDisplay() == null) {
                    try { reader.close(); } catch (Throwable ignored) {}
                    return errJson("create_virtual_display_returned_null");
                }
                Display disp = vd.getDisplay();
                int displayId = disp.getDisplayId();
                if (displayId <= 0) {
                    try { vd.release(); } catch (Throwable ignored) {}
                    try { reader.close(); } catch (Throwable ignored) {}
                    return errJson("invalid_virtual_display_id");
                }

                VdEntry entry = new VdEntry(displayId, name, width, height, dpi, allowLockscreen, vd, reader);
                entryHolder[0] = entry;
                sVds.put(displayId, entry);

                setDisplayImePolicyQuietly(displayId, 0);

                return "{\"ok\":true,\"display_id\":" + displayId
                        + ",\"name\":" + MiniJson.quote(name)
                        + ",\"width\":" + width
                        + ",\"height\":" + height
                        + ",\"dpi\":" + dpi
                        + ",\"allow_lockscreen\":" + allowLockscreen
                        + ",\"created\":true}";
            } catch (Throwable t) {
                if (vd != null) {
                    try { vd.release(); } catch (Throwable ignored) {}
                }
                if (reader != null) {
                    try { reader.close(); } catch (Throwable ignored) {}
                }
                Throwable cause = t.getCause() != null ? t.getCause() : t;
                return errJson("vd_create_failed: " + cause.getClass().getSimpleName() + ": " + cause.getMessage());
            }
        }
    }

    private static String runVdList() {
        synchronized (VD_LOCK) {
            StringBuilder arr = new StringBuilder("[");
            VdEntry first = null;
            int idx = 0;
            for (VdEntry e : sVds.values()) {
                if (first == null) first = e;
                if (idx++ > 0) arr.append(',');
                arr.append("{\"display_id\":").append(e.displayId)
                   .append(",\"name\":").append(MiniJson.quote(e.name))
                   .append(",\"width\":").append(e.width)
                   .append(",\"height\":").append(e.height)
                   .append(",\"dpi\":").append(e.dpi)
                   .append(",\"allow_lockscreen\":").append(e.allowLockscreen)
                   .append('}');
            }
            arr.append(']');

            if (first != null) {
                return "{\"ok\":true,\"active\":true"
                        + ",\"display_id\":" + first.displayId
                        + ",\"name\":" + MiniJson.quote(first.name)
                        + ",\"width\":" + first.width
                        + ",\"height\":" + first.height
                        + ",\"dpi\":" + first.dpi
                        + ",\"allow_lockscreen\":" + first.allowLockscreen
                        + ",\"displays\":" + arr + "}";
            }
            return "{\"ok\":true,\"active\":false,\"display_id\":null,\"name\":null,\"width\":null,\"height\":null,\"dpi\":null,\"allow_lockscreen\":false,\"displays\":[]}";
        }
    }

    private static String runVdDestroy(int displayId, boolean all) {
        synchronized (VD_LOCK) {
            if (all) {
                int count = sVds.size();
                StringBuilder ids = new StringBuilder("[");
                int idx = 0;
                for (VdEntry e : sVds.values()) {
                    if (idx++ > 0) ids.append(',');
                    ids.append(e.displayId);
                    e.closeQuietly();
                }
                ids.append(']');
                sVds.clear();
                return "{\"ok\":true,\"destroyed\":" + (count > 0)
                        + ",\"destroyed_count\":" + count
                        + ",\"destroyed_ids\":" + ids + "}";
            }

            if (displayId > 0) {
                VdEntry removed = sVds.remove(displayId);
                if (removed != null) {
                    removed.closeQuietly();
                    return "{\"ok\":true,\"destroyed\":true,\"display_id\":" + displayId
                            + ",\"destroyed_count\":1,\"destroyed_ids\":[" + displayId + "]}";
                }
                return "{\"ok\":true,\"destroyed\":false,\"display_id\":" + displayId
                        + ",\"destroyed_count\":0,\"destroyed_ids\":[]}";
            }

            if (sVds.isEmpty()) {
                return "{\"ok\":true,\"destroyed\":false,\"destroyed_count\":0,\"destroyed_ids\":[]}";
            }
            if (sVds.size() == 1) {
                VdEntry only = sVds.values().iterator().next();
                sVds.remove(only.displayId);
                only.closeQuietly();
                return "{\"ok\":true,\"destroyed\":true,\"display_id\":" + only.displayId
                        + ",\"destroyed_count\":1,\"destroyed_ids\":[" + only.displayId + "]}";
            }
            return errJson("multiple_vds_specify_display_id_or_all");
        }
    }

    private static Bitmap imageToBitmap(Image img) {
        int w = img.getWidth();
        int h = img.getHeight();
        Image.Plane plane = img.getPlanes()[0];
        ByteBuffer buf = plane.getBuffer();
        int pixelStride = plane.getPixelStride();
        int rowStride = plane.getRowStride();
        int rowBytes = w * 4;
        byte[] packed = new byte[h * rowBytes];
        buf.rewind();
        if (pixelStride == 4 && rowStride == rowBytes) {
            int n = Math.min(packed.length, buf.remaining());
            buf.get(packed, 0, n);
        } else {
            byte[] rowBuf = new byte[Math.max(rowStride, rowBytes)];
            for (int y = 0; y < h; y++) {
                int toRead = Math.min(rowStride, buf.remaining());
                if (toRead <= 0) break;
                buf.get(rowBuf, 0, toRead);
                int dstRow = y * rowBytes;
                if (pixelStride == 4) {
                    System.arraycopy(rowBuf, 0, packed, dstRow, Math.min(rowBytes, toRead));
                } else {
                    int maxPx = Math.min(w, toRead / Math.max(1, pixelStride));
                    for (int x = 0; x < maxPx; x++) {
                        int src = x * pixelStride;
                        int dst = dstRow + x * 4;
                        packed[dst] = rowBuf[src];
                        packed[dst + 1] = rowBuf[src + 1];
                        packed[dst + 2] = rowBuf[src + 2];
                        packed[dst + 3] = rowBuf[src + 3];
                    }
                }
            }
        }
        Bitmap bmp = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
        bmp.copyPixelsFromBuffer(ByteBuffer.wrap(packed));
        return bmp;
    }

    private static Bitmap takeUiAutomationScreenshot(HandlerThread uiHt, int displayId) {
        UiAutomation ua = new UiAutomation(uiHt.getLooper(), new UiAutomationConnection());
        try {
            ua.connect();
            Method m = UiAutomation.class.getMethod("takeScreenshot", int.class);
            Object res = m.invoke(ua, displayId);
            return (res instanceof Bitmap) ? (Bitmap) res : null;
        } catch (Throwable ignored) {
            return null;
        } finally {
            try { ua.disconnect(); } catch (Throwable ignored) {}
            try { ua.destroy(); } catch (Throwable ignored) {}
        }
    }

    private static String runVdGrab(HandlerThread uiHt, int requestedDisplayId) {
        long t0 = System.nanoTime();
        VdEntry entry;
        synchronized (VD_LOCK) {
            if (requestedDisplayId > 0) {
                entry = sVds.get(requestedDisplayId);
            } else {
                entry = sVds.isEmpty() ? null : sVds.values().iterator().next();
            }
        }
        if (entry == null || entry.closed) {
            return errJson("no_active_virtual_display");
        }
        int displayId = entry.displayId;
        byte[] pngBytes;
        int outW;
        int outH;

        try {
            Bitmap targetBmp = null;
            synchronized (entry.imgLock) {
                if (entry.closed) {
                    return errJson("no_active_virtual_display");
                }
                try {
                    Image fresh = entry.reader.acquireLatestImage();
                    if (fresh != null) {
                        if (entry.latestImage != null) {
                            try { entry.latestImage.close(); } catch (Throwable ignored) {}
                        }
                        entry.latestImage = fresh;
                    }
                } catch (Throwable ignored) {}

                if (entry.latestImage != null) {
                    try {
                        Bitmap next = imageToBitmap(entry.latestImage);
                        if (entry.cachedBitmap != null && !entry.cachedBitmap.isRecycled()) {
                            entry.cachedBitmap.recycle();
                        }
                        entry.cachedBitmap = next;
                    } finally {
                        try { entry.latestImage.close(); } catch (Throwable ignored) {}
                        entry.latestImage = null;
                    }
                }

                if (entry.cachedBitmap != null && !entry.cachedBitmap.isRecycled()) {
                    targetBmp = entry.cachedBitmap;
                }
            }

            boolean fallbackOwned = false;
            if (targetBmp == null) {
                Bitmap shot = takeUiAutomationScreenshot(uiHt, displayId);
                if (shot != null) {
                    synchronized (entry.imgLock) {
                        if (!entry.closed && (entry.cachedBitmap == null || entry.cachedBitmap.isRecycled())) {
                            entry.cachedBitmap = shot;
                            targetBmp = entry.cachedBitmap;
                        } else {
                            targetBmp = shot;
                            fallbackOwned = true;
                        }
                    }
                }
            }

            if (targetBmp == null) {
                return errJson("no_frame_yet");
            }

            try {
                outW = targetBmp.getWidth();
                outH = targetBmp.getHeight();
                ByteArrayOutputStream bos = new ByteArrayOutputStream(65536);
                if (!targetBmp.compress(Bitmap.CompressFormat.PNG, 100, bos)) {
                    return errJson("png_compress_failed");
                }
                pngBytes = bos.toByteArray();
            } finally {
                if (fallbackOwned && !targetBmp.isRecycled()) {
                    targetBmp.recycle();
                }
            }
        } catch (Throwable t) {
            return errJson("vd_grab_failed: " + t.getClass().getSimpleName() + ": " + t.getMessage());
        }

        long ms = (System.nanoTime() - t0) / 1_000_000L;
        String b64 = Base64.encodeToString(pngBytes, Base64.NO_WRAP);
        return "{\"ok\":true,\"display_id\":" + displayId
                + ",\"width\":" + outW
                + ",\"height\":" + outH
                + ",\"png_base64\":" + MiniJson.quote(b64)
                + ",\"ms\":" + ms + "}";
    }

    // ------------------------------------------------------------------
    // Multi-Display UiAutomation Tree Dump (display 0 fast path + display >0)
    // ------------------------------------------------------------------

    private static String runFastDump(HandlerThread ht, boolean compressed, int displayId) {
        if (displayId < 0) {
            return errJson("invalid_display_id");
        }
        long t0 = System.nanoTime();
        UiAutomation ua = new UiAutomation(ht.getLooper(), new UiAutomationConnection());
        long tConn = 0, tDump = 0, tDisc = 0;
        StringBuilder nodesJson = new StringBuilder(8192);
        int[] count = new int[] { 0 };
        String rootPkg = "";
        String err = null;
        try {
            ua.connect();
            AccessibilityServiceInfo info = ua.getServiceInfo();
            if (info != null) {
                boolean changed = false;
                if (compressed) {
                    info.flags &= ~AccessibilityServiceInfo.FLAG_INCLUDE_NOT_IMPORTANT_VIEWS;
                    changed = true;
                }
                if (displayId > 0) {
                    info.flags |= AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS;
                    changed = true;
                }
                if (changed) {
                    ua.setServiceInfo(info);
                }
            }
            tConn = (System.nanoTime() - t0) / 1_000_000L;
            long d0 = System.nanoTime();
            nodesJson.append('[');

            if (displayId == 0) {
                AccessibilityNodeInfo root = null;
                for (int r = 0; r < 15; r++) {
                    root = ua.getRootInActiveWindow();
                    if (root != null) break;
                    Thread.sleep(15);
                }
                if (root != null) {
                    CharSequence p = root.getPackageName();
                    rootPkg = p != null ? p.toString() : "";
                    serializeRec(root, nodesJson, count, 0, -1);
                }
            } else {
                List<AccessibilityWindowInfo> displayWins = null;
                for (int r = 0; r < 14; r++) {
                    SparseArray<List<AccessibilityWindowInfo>> all = ua.getWindowsOnAllDisplays();
                    if (all != null) {
                        List<AccessibilityWindowInfo> cands = all.get(displayId);
                        if (cands != null && !cands.isEmpty()) {
                            boolean hasRoot = false;
                            for (int i = 0; i < cands.size(); i++) {
                                AccessibilityWindowInfo w = cands.get(i);
                                if (w != null && w.getRoot() != null) {
                                    hasRoot = true;
                                    break;
                                }
                            }
                            if (hasRoot) {
                                displayWins = cands;
                                break;
                            }
                        }
                    }
                    Thread.sleep(15);
                }

                if (displayWins != null && !displayWins.isEmpty()) {
                    List<AccessibilityWindowInfo> appWins = new ArrayList<AccessibilityWindowInfo>();
                    List<AccessibilityWindowInfo> fallbackWins = new ArrayList<AccessibilityWindowInfo>();
                    for (int i = 0; i < displayWins.size(); i++) {
                        AccessibilityWindowInfo w = displayWins.get(i);
                        if (w == null || w.getRoot() == null) continue;
                        fallbackWins.add(w);
                        if (w.getType() == AccessibilityWindowInfo.TYPE_APPLICATION) {
                            appWins.add(w);
                        }
                    }
                    List<AccessibilityWindowInfo> selected = !appWins.isEmpty() ? appWins : fallbackWins;
                    Collections.sort(selected, new Comparator<AccessibilityWindowInfo>() {
                        @Override
                        public int compare(AccessibilityWindowInfo a, AccessibilityWindowInfo b) {
                            int fa = (a.isFocused() ? 2 : 0) + (a.isActive() ? 1 : 0);
                            int fb = (b.isFocused() ? 2 : 0) + (b.isActive() ? 1 : 0);
                            if (fa != fb) return fb - fa;
                            return Integer.compare(b.getLayer(), a.getLayer());
                        }
                    });
                    for (int i = 0; i < selected.size(); i++) {
                        AccessibilityNodeInfo root = selected.get(i).getRoot();
                        if (root == null) continue;
                        if (rootPkg.isEmpty()) {
                            CharSequence p = root.getPackageName();
                            if (p != null) rootPkg = p.toString();
                        }
                        serializeRec(root, nodesJson, count, 0, -1);
                    }
                }
            }

            nodesJson.append(']');
            tDump = (System.nanoTime() - d0) / 1_000_000L;
        } catch (Throwable t) {
            err = t.getClass().getSimpleName() + ": " + t.getMessage();
        } finally {
            long x0 = System.nanoTime();
            try { ua.disconnect(); } catch (Throwable ignored) {}
            try { ua.destroy(); } catch (Throwable ignored) {}
            tDisc = (System.nanoTime() - x0) / 1_000_000L;
        }
        long totalMs = (System.nanoTime() - t0) / 1_000_000L;
        if (err != null) {
            return "{\"ok\":false,\"uid\":" + Process.myUid()
                    + ",\"display_id\":" + displayId
                    + ",\"total_ms\":" + totalMs
                    + ",\"error\":" + MiniJson.quote(err) + "}";
        }
        StringBuilder out = new StringBuilder(nodesJson.length() + 256);
        out.append("{\"ok\":true,\"uid\":").append(Process.myUid())
           .append(",\"display_id\":").append(displayId)
           .append(",\"compressed\":").append(compressed)
           .append(",\"connect_ms\":").append(tConn)
           .append(",\"dump_ms\":").append(tDump)
           .append(",\"disconnect_ms\":").append(tDisc)
           .append(",\"total_ms\":").append(totalMs)
           .append(",\"pkg\":").append(MiniJson.quote(rootPkg))
           .append(",\"node_count\":").append(count[0])
           .append(",\"nodes\":").append(nodesJson)
           .append('}');
        return out.toString();
    }

    private static void serializeRec(AccessibilityNodeInfo n, StringBuilder sb, int[] count, int depth, int parentIdx) {
        if (n == null || count[0] >= MAX_NODES || depth > MAX_DEPTH) return;
        int myIdx = count[0];
        if (myIdx > 0) sb.append(',');
        count[0]++;
        Rect r = new Rect();
        n.getBoundsInScreen(r);
        sb.append("{\"c\":").append(MiniJson.quote(cs(n.getClassName())))
          .append(",\"t\":").append(MiniJson.quote(cs(n.getText())))
          .append(",\"d\":").append(MiniJson.quote(cs(n.getContentDescription())))
          .append(",\"id\":").append(MiniJson.quote(n.getViewIdResourceName()))
          .append(",\"b\":[").append(r.left).append(',').append(r.top).append(',').append(r.right).append(',').append(r.bottom).append(']')
          .append(",\"clk\":").append(n.isClickable())
          .append(",\"scr\":").append(n.isScrollable())
          .append(",\"ed\":").append(n.isEditable())
          .append(",\"chk\":").append(n.isChecked())
          .append(",\"en\":").append(n.isEnabled())
          .append(",\"vis\":").append(n.isVisibleToUser())
          .append(",\"depth\":").append(depth)
          .append(",\"parent\":").append(parentIdx)
          .append('}');
        int cc = n.getChildCount();
        for (int i = 0; i < cc; i++) {
            serializeRec(n.getChild(i), sb, count, depth + 1, myIdx);
        }
    }

    // ------------------------------------------------------------------
    // Clipboard & Multi-Display CJK Paste (SDK 37 4-arg IClipboard)
    // ------------------------------------------------------------------

    private static boolean isDeviceKeyguardLocked() {
        try {
            IBinder wb = ServiceManager.getService("window");
            if (wb != null) {
                IWindowManager wm = IWindowManager.Stub.asInterface(wb);
                if (wm != null) {
                    return wm.isKeyguardLocked();
                }
            }
        } catch (Throwable ignored) {}
        return false;
    }

    private static String runClipGet() {
        boolean locked = isDeviceKeyguardLocked();
        if (locked) {
            return "{\"ok\":true,\"uid\":" + Process.myUid()
                    + ",\"locked\":true,\"has_clip\":false,\"sensitive\":false,\"source\":null,\"mime_types\":[],\"text\":null}";
        }
        IClipboard cb = IClipboard.Stub.asInterface(ServiceManager.getService("clipboard"));
        if (cb == null) return errJson("no_clipboard_service");
        try {
            boolean has = cb.hasPrimaryClip(CALLING_PKG, null, 0, 0);
            if (!has) {
                return "{\"ok\":true,\"uid\":" + Process.myUid()
                        + ",\"locked\":false,\"has_clip\":false,\"sensitive\":false,\"source\":null,\"mime_types\":[],\"text\":null}";
            }
            ClipDescription desc = cb.getPrimaryClipDescription(CALLING_PKG, null, 0, 0);
            String source = cb.getPrimaryClipSource(CALLING_PKG, null, 0, 0);
            boolean sensitive = isSensitive(desc);
            StringBuilder mimes = new StringBuilder("[");
            if (desc != null) {
                int mc = desc.getMimeTypeCount();
                for (int i = 0; i < mc; i++) {
                    if (i > 0) mimes.append(',');
                    mimes.append(MiniJson.quote(desc.getMimeType(i)));
                }
            }
            mimes.append(']');

            String text = null;
            if (!sensitive) {
                ClipData clip = cb.getPrimaryClip(CALLING_PKG, null, 0, 0);
                if (clip != null && clip.getItemCount() > 0) {
                    CharSequence t = clip.getItemAt(0).getText();
                    text = t != null ? t.toString() : null;
                }
            }
            return "{\"ok\":true,\"uid\":" + Process.myUid()
                    + ",\"locked\":false,\"has_clip\":true,\"sensitive\":" + sensitive
                    + ",\"source\":" + MiniJson.quote(source)
                    + ",\"mime_types\":" + mimes
                    + ",\"text\":" + MiniJson.quote(text) + "}";
        } catch (Throwable t) {
            return errJson(t.getClass().getSimpleName() + ": " + t.getMessage());
        }
    }

    private static String runClipSet(String text, boolean sensitive) {
        IClipboard cb = IClipboard.Stub.asInterface(ServiceManager.getService("clipboard"));
        if (cb == null) return errJson("no_clipboard_service");
        try {
            ClipData clip = ClipData.newPlainText("local-bridge", text);
            if (sensitive && clip.getDescription() != null) {
                PersistableBundle extras = new PersistableBundle();
                extras.putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true);
                clip.getDescription().setExtras(extras);
            }
            cb.setPrimaryClip(clip, CALLING_PKG, null, 0, 0);
            return "{\"ok\":true,\"uid\":" + Process.myUid() + "}";
        } catch (Throwable t) {
            return errJson(t.getClass().getSimpleName() + ": " + t.getMessage());
        }
    }

    private static String runClipPaste(String text, int displayId) {
        if (displayId < 0) {
            return errJson("invalid_display_id");
        }
        // Fail-closed BEFORE touching IClipboard when Keyguard is locked:
        // On Android 17, IClipboard.hasPrimaryClip() returns false while locked even when a
        // user clip/password exists; mutating & clearing would permanently wipe it.
        if (isDeviceKeyguardLocked()) {
            if (displayId == 0) {
                return "{\"ok\":false,\"uid\":" + Process.myUid()
                        + ",\"display_id\":0,\"restored\":false,\"error\":\"DEVICE_LOCKED\"}";
            }
            boolean allowLock;
            synchronized (VD_LOCK) {
                VdEntry e = sVds.get(displayId);
                allowLock = (e != null && !e.closed && e.allowLockscreen);
            }
            String errCode = allowLock ? "DEVICE_LOCKED_CLIPBOARD_PROTECTED" : "LOCKSCREEN_VD_DISABLED";
            return "{\"ok\":false,\"uid\":" + Process.myUid()
                    + ",\"display_id\":" + displayId
                    + ",\"restored\":false,\"error\":" + MiniJson.quote(errCode) + "}";
        }
        IClipboard cb = IClipboard.Stub.asInterface(ServiceManager.getService("clipboard"));
        if (cb == null) return errJson("no_clipboard_service");
        ClipData orig = null;
        boolean hadOrig = false;
        boolean origSensitive = false;
        boolean mutated = false;
        boolean restored = false;
        try {
            hadOrig = cb.hasPrimaryClip(CALLING_PKG, null, 0, 0);
            if (hadOrig) {
                ClipDescription origDesc = cb.getPrimaryClipDescription(CALLING_PKG, null, 0, 0);
                origSensitive = isSensitive(origDesc);
                orig = cb.getPrimaryClip(CALLING_PKG, null, 0, 0);
                if (orig == null) {
                    return "{\"ok\":false,\"uid\":" + Process.myUid()
                            + ",\"display_id\":" + displayId
                            + ",\"had_orig\":true,\"orig_sensitive\":" + origSensitive
                            + ",\"restored\":false,\"error\":"
                            + MiniJson.quote(origSensitive ? "ORIGINAL_CLIPBOARD_SENSITIVE" : "ORIGINAL_CLIPBOARD_UNREADABLE")
                            + "}";
                }
                if (origSensitive) {
                    ensureSensitiveFlag(orig);
                }
            }
            ClipData clip = ClipData.newPlainText("local-bridge-paste", text);
            cb.setPrimaryClip(clip, CALLING_PKG, null, 0, 0);
            mutated = true;
            Thread.sleep(30);
            ProcessBuilder pb = displayId > 0
                    ? new ProcessBuilder("/system/bin/input", "-d", String.valueOf(displayId), "keyevent", "279")
                    : new ProcessBuilder("/system/bin/input", "keyevent", "279");
            java.lang.Process p = pb.start();
            int rc = p.waitFor();
            Thread.sleep(120);
            restoreClipboard(cb, hadOrig, orig, origSensitive);
            restored = true;
            if (rc != 0) {
                return "{\"ok\":false,\"uid\":" + Process.myUid()
                        + ",\"display_id\":" + displayId
                        + ",\"had_orig\":" + hadOrig
                        + ",\"orig_sensitive\":" + origSensitive
                        + ",\"restored\":true,\"error\":\"input_keyevent_rc_" + rc + "\"}";
            }
            return "{\"ok\":true,\"uid\":" + Process.myUid()
                    + ",\"display_id\":" + displayId
                    + ",\"had_orig\":" + hadOrig
                    + ",\"orig_sensitive\":" + origSensitive
                    + ",\"restored\":true}";
        } catch (Throwable t) {
            return errJson(t.getClass().getSimpleName() + ": " + t.getMessage());
        } finally {
            if (mutated && !restored) {
                try {
                    restoreClipboard(cb, hadOrig, orig, origSensitive);
                } catch (Throwable ignored) {}
            }
        }
    }

    private static void ensureSensitiveFlag(ClipData clip) {
        if (clip == null) return;
        ClipDescription desc = clip.getDescription();
        if (desc == null) return;
        PersistableBundle extras = desc.getExtras();
        if (extras == null) {
            extras = new PersistableBundle();
        }
        if (!extras.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE, false)) {
            extras.putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true);
            desc.setExtras(extras);
        }
    }

    private static void restoreClipboard(IClipboard cb, boolean hadOrig, ClipData orig, boolean origSensitive) throws Exception {
        if (hadOrig && orig != null) {
            if (origSensitive) {
                ensureSensitiveFlag(orig);
            }
            cb.setPrimaryClip(orig, CALLING_PKG, null, 0, 0);
        } else {
            cb.clearPrimaryClip(CALLING_PKG, null, 0, 0);
        }
    }

    private static boolean isSensitive(ClipDescription d) {
        if (d == null) return false;
        PersistableBundle b = d.getExtras();
        return b != null && b.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE, false);
    }

    private static String cs(CharSequence c) { return c == null ? null : c.toString(); }

    private static String errJson(String msg) {
        return "{\"ok\":false,\"uid\":" + Process.myUid() + ",\"error\":" + MiniJson.quote(msg) + "}";
    }
}
