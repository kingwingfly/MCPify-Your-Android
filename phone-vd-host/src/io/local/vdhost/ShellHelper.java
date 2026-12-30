package io.local.vdhost;

import android.accessibilityservice.AccessibilityServiceInfo;
import android.app.ActivityManager;
import android.app.ITaskStackListener;
import android.app.TaskStackListener;
import android.app.UiAutomation;
import android.app.UiAutomationConnection;
import android.content.AttributionSource;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ComponentName;
import android.content.Context;
import android.content.ContextWrapper;
import android.content.IClipboard;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.PixelFormat;
import android.graphics.Rect;
import android.graphics.drawable.AdaptiveIconDrawable;
import android.graphics.drawable.Drawable;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaFormat;
import android.net.Credentials;
import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.os.Binder;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.os.Looper;
import android.os.Parcel;
import android.os.PersistableBundle;
import android.os.Process;
import android.os.RemoteException;
import android.os.ServiceManager;
import android.os.SystemClock;
import android.util.Base64;
import android.util.SparseArray;
import android.view.Display;
import android.view.IWindowManager;
import android.view.InputDevice;
import android.view.InputEvent;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.Surface;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;

import java.io.BufferedOutputStream;
import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Bundled in io.local.vdhost base.apk AND standalone read-only shell_helper.dex (0444).
 * Invoked by phone-mcpd as UID 2000 (u:r:shell:s0) via:
 *   CLASSPATH=<base.apk|shell_helper.dex> app_process64 /system/bin io.local.vdhost.ShellHelper worker
 *
 * Phase 3D capabilities on Android 17 (SDK 37):
 * - 3-VD Pool (0x0001EDCB / 0x0001FDCB, always omits VIRTUAL_DISPLAY_FLAG_SECURE)
 * - 1-hop IVdSurface Binder pushed to io.local.vdhost.surface for zero-copy 60 FPS GPU SurfaceView,
 *   dynamic VirtualDisplay.resize(), monotonic attachToken detach handoff, and daemon-mediated input
 * - Per-display screenshots via IWindowManager.captureDisplay with
 *   containsSecureLayers() fail-closed FLAG_SECURE detection even while SurfaceView is attached
 * - Real-time ActivityTaskManager TaskStackListener for Desktop<->Bubble handoff (`vd_task_handoff`)
 *   plus targeted per-VD `removeTask()` on explicit Bubble dismiss/close (`vd-destroy remove_task=true`)
 * - Unmasked 162x162 adaptive app icon + localized label extractor (app-icon)
 * - Fast display-aware UiAutomation tree dump + SDK 37 4-arg IClipboard (clip-get / clip-set / clip-clear / clip-paste)
 */
public final class ShellHelper {
    private static final String CALLING_PKG = "com.android.shell";
    private static final int MAX_NODES = 2000;
    private static final int MAX_DEPTH = 48;

    private static final int MAX_VIRTUAL_DISPLAYS = 3;
    // Phase 4B: VIRTUAL_DISPLAY_FLAG_PUBLIC (0x1) dropped across all VD modes (verified 100% safe on SDK 37);
    // third-party apps can no longer enumerate our private VDs via DisplayManager.getDisplays().
    private static final int VD_FLAGS_LOCKSCREEN_OFF = 0x0001EDCA;
    // VDM lockscreen VD: DEVICE_DISPLAY_GROUP (0x8000) SET, OWN_DISPLAY_GROUP (0x800) CLEARED,
    // PUBLIC (0x1) & SECURE (0x4) OMITTED; keeps ALWAYS_UNLOCKED (0x1000) + OWN_FOCUS (0x4000) + STEAL_TOP_FOCUS_DISABLED (0x10000)
    // so Android 17 LogicalDisplayMapper routes to an independent DisplayGroup >= 1 / PowerGroup >= 1.
    private static final int VD_FLAGS_LOCKSCREEN_VDM = 0x0001F5CA;
    // On-demand mirror VD flags for simultaneous Phone Bubble + Desktop hardware MediaCodec streaming
    private static final int VD_FLAGS_MIRROR_VDM = 0x00008010; // DEVICE_DISPLAY_GROUP | AUTO_MIRROR
    private static final int VD_FLAGS_MIRROR_DM = 0x00000010;  // AUTO_MIRROR
    private static final String VDM_PROFILE_APP_STREAMING = "android.app.role.COMPANION_DEVICE_APP_STREAMING";
    private static final String VDM_MAC_ADDR = "02:00:00:56:44:01";
    private static final int POWER_SCREEN_BRIGHT_WAKE_LOCK = 0x0000000a;
    private static final int POWER_WAKE_REASON_APPLICATION = 2;
    private static final int VD_DEFAULT_WIDTH = 1080;
    private static final int VD_DEFAULT_HEIGHT = 2340;
    private static final int VD_DEFAULT_DPI = 440;
    private static final String VD_DEFAULT_NAME = "default";
    private static final int VD_MIN_DIM = 240;
    private static final int VD_MAX_WIDTH = 2160;
    private static final int VD_MAX_DIM = 4096;
    private static final int VD_MIN_DPI = 120;
    private static final int VD_MAX_DPI = 640;
    private static final int INJECT_INPUT_EVENT_MODE_ASYNC = 0;

    // Phase 4B: PMV1 hardware MediaCodec binary UDS video stream protocol
    private static final byte[] PMV1_MAGIC = new byte[] { 'P', 'M', 'V', '1' };
    private static final int STREAM_CODEC_H264 = 1;
    private static final int STREAM_CODEC_HEVC = 2;
    private static final int STREAM_HDR_FLAG_FULL_RANGE = 0x01;
    private static final int STREAM_PKT_FLAG_CONFIG = 0x01;
    private static final int STREAM_PKT_FLAG_KEYFRAME = 0x02;
    private static final int STREAM_PKT_FLAG_DIMENSION_CHANGE = 0x04;
    private static final int STREAM_MIN_BITRATE = 500_000;
    private static final int STREAM_MAX_BITRATE = 20_000_000;
    private static final int STREAM_DEFAULT_BITRATE = 6_000_000;
    private static final int STREAM_MIN_FPS = 10;
    private static final int STREAM_MAX_FPS = 60;
    private static final int STREAM_DEFAULT_FPS = 60;
    private static final int STREAM_ACCEPT_TIMEOUT_MS = 10_000;
    private static final int STREAM_TOKEN_READ_TIMEOUT_MS = 3_000;
    private static final int STREAM_MAX_PAYLOAD_BYTES = 4 * 1024 * 1024;
    private static final AtomicLong sStreamSeq = new AtomicLong(1L);

    // Shared IVdSurface 1-hop Binder protocol (mirrors VdSurfaceProvider without compile-time coupling)
    private static final String IVD_SURFACE_DESC = "io.local.vdhost.IVdSurface";
    private static final String DEFAULT_SURFACE_AUTHORITY = "io.local.vdhost.surface";
    private static final String DEFAULT_SURFACE_PKG = "io.local.vdhost";
    private static final String METHOD_REGISTER_BINDER = "register_binder";
    private static final String EXTRA_VD_BINDER = "vd_binder";
    private static final String EXTRA_CLIENT_TOKEN = "client_token";
    private static final int TX_ATTACH_SURFACE = IBinder.FIRST_CALL_TRANSACTION;
    private static final int TX_DETACH_SURFACE = IBinder.FIRST_CALL_TRANSACTION + 1;
    private static final int TX_IS_FOCUSED_EDITABLE = IBinder.FIRST_CALL_TRANSACTION + 5;
    private static final int MAX_COMMIT_TEXT_LEN = 4096;

    private static final Object OUT_LOCK = new Object();
    private static final Object VD_LOCK = new Object();
    private static final Object INPUT_LOCK = new Object();
    private static final Object SURFACE_HOST_LOCK = new Object();
    private static final Object UIA_LOCK = new Object();
    private static final Object CLIP_LOCK = new Object();

    private static HandlerThread sUiaHt = null;

    private static volatile boolean sWorkerMode = false;
    private static volatile int sExpectedVdHostUid = -1;
    private static final VdSurfaceBinder sVdSurfaceBinder = new VdSurfaceBinder();
    private static IBinder sClientTokenBinder = null;
    private static IBinder.DeathRecipient sClientDeathRecipient = null;

    private static Context sFakeShellContext = null;
    private static HandlerThread sVdImgHt = null;
    private static Handler sVdImgHandler = null;
    private static final LinkedHashMap<Integer, VdEntry> sVds = new LinkedHashMap<Integer, VdEntry>();
    // Shared VirtualDeviceManager VirtualDevice for allow_lockscreen=true VDs (guarded by VD_LOCK)
    private static Object sLockscreenVirtualDevice = null;
    private static volatile int sVdmAssociationId = -1;

    // Real-time TaskStackListener state (taskId -> vdDisplayId)
    private static final ConcurrentHashMap<Integer, Integer> sTaskToVd = new ConcurrentHashMap<Integer, Integer>();
    // Actively-destroying VD display IDs so deliberate teardown never emits vd_app_exited
    private static final Set<Integer> sDestroyingVds =
            Collections.newSetFromMap(new ConcurrentHashMap<Integer, Boolean>());
    private static volatile Object sAtmService = null;
    private static volatile TaskStackListener sTaskStackListener = null;
    private static boolean sTopCheckPending = false; // guarded by VD_LOCK

    // Cached reflection handles for sub-millisecond Android 17 InputManagerGlobal injection
    private static Object sInputManagerInstance = null;
    private static Method sInjectInputEventMethod = null;
    private static Method sSetDisplayIdMethod = null;
    private static final HashMap<Integer, Long> sTouchDownTimeMs = new HashMap<Integer, Long>();

    private static final class VdEntry {
        final int displayId;
        final String name;
        int width;
        int height;
        int dpi;
        final boolean allowLockscreen;
        final boolean usesVdm;
        int displayGroupId = 0;
        IBinder wakeLockToken = null;
        final VirtualDisplay vd;
        ImageReader reader;
        Surface attachedSurface = null;
        long currentAttachToken = 0L;
        TaskInset inset;
        boolean insetDetached;
        // The task owns its top source even when no Bubble is attached.
        final List<?> topInsetPackages;
        TaskInset topInset;
        int topWidth;
        StreamSession activeStream = null;
        String lastReportedPkg = null;
        volatile boolean destroying = false;
        volatile boolean closed = false;

        VdEntry(int displayId, String name, int width, int height, int dpi, boolean allowLockscreen,
                boolean usesVdm, int displayGroupId, IBinder wakeLockToken,
                VirtualDisplay vd, ImageReader reader, List<?> topInsetPackages) {
            this.displayId = displayId;
            this.name = name;
            this.width = width;
            this.height = height;
            this.dpi = dpi;
            this.allowLockscreen = allowLockscreen;
            this.usesVdm = usesVdm;
            this.displayGroupId = displayGroupId;
            this.wakeLockToken = wakeLockToken;
            this.vd = vd;
            this.reader = reader;
            this.topInsetPackages = topInsetPackages;
        }

        // Binder callbacks publish a request. Only the daemon orders the
        // actual removal against gesture cancellation and layout changes.
        void detachInsetLocked() {
            if (inset == null || insetDetached || sVdImgHandler == null) return;
            insetDetached = true;
            long token = inset.attachment;
            sVdImgHandler.post(() -> emitEvent("{\"event\":\"vd_inset_detached\",\"display_id\":"
                    + displayId + ",\"attach_token\":" + token + "}"));
        }

        void removeInset() throws ReflectiveOperationException {
            if (inset != null) inset.remove();
            inset = null;
            insetDetached = false;
        }

        boolean needsTopUpdate(TaskInset task) {
            return task == null ? topInset != null : !task.sameTask(topInset) || topWidth != width;
        }

        void removeTopInset() throws ReflectiveOperationException {
            if (topInset != null) topInset.removeTop();
            topInset = null;
            topWidth = 0;
        }

        void closeQuietly() {
            destroying = true;
            closed = true;
            try { removeInset(); } catch (Exception ignored) {}
            try { removeTopInset(); } catch (Exception ignored) {}
            IBinder wl = wakeLockToken;
            wakeLockToken = null;
            if (wl != null) {
                releaseDisplayWakeLockQuietly(wl);
            }
            if (vd != null) {
                try { vd.release(); } catch (Throwable ignored) {}
            }
            Surface s = attachedSurface;
            attachedSurface = null;
            currentAttachToken = 0L;
            if (s != null) {
                try { s.release(); } catch (Throwable ignored) {}
            }
            ImageReader r = reader;
            reader = null;
            if (r != null) {
                try { r.close(); } catch (Throwable ignored) {}
            }
        }
    }

    private ShellHelper() {}

    private static void emitLine(String json) {
        if (json == null) return;
        synchronized (OUT_LOCK) {
            System.out.println(json);
            System.out.flush();
        }
    }

    private static void emitEvent(String json) {
        if (!sWorkerMode || json == null) return;
        emitLine(json);
    }

    public static void main(String[] args) throws Exception {
        Looper.prepareMainLooper();
        Runtime.getRuntime().addShutdownHook(new Thread(new Runnable() {
            @Override
            public void run() {
                unregisterTaskStackListenerQuietly();
                cleanupAllVirtualDisplaysQuietly();
            }
        }, "VdHostShellCleanup"));

        String cmd = args.length > 0 ? args[0] : "dump";

        HandlerThread ht = new HandlerThread("VdHostShellHelper");
        ht.start();
        synchronized (UIA_LOCK) {
            sUiaHt = ht;
        }
        try {
            if ("worker".equals(cmd)) {
                sWorkerMode = true;
                registerTaskStackListenerQuietly();
                emitLine("{\"ready\":true,\"uid\":" + Process.myUid() + ",\"pid\":" + Process.myPid() + "}");
                BufferedReader br = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
                String line;
                while ((line = br.readLine()) != null) {
                    line = line.trim();
                    if (line.isEmpty()) continue;
                    if ("quit".equals(line)) break;
                    String resp = dispatchLine(ht, line);
                    if (resp == null) break;
                    emitLine(resp);
                }
            } else {
                StringBuilder joined = new StringBuilder(cmd);
                for (int i = 1; i < args.length; i++) {
                    joined.append(' ').append(args[i]);
                }
                String resp = dispatchLine(ht, joined.toString());
                if (resp != null) {
                    emitLine(resp);
                }
            }
        } finally {
            sWorkerMode = false;
            unregisterTaskStackListenerQuietly();
            cleanupAllVirtualDisplaysQuietly();
            synchronized (VD_LOCK) {
                if (sVdImgHt != null) {
                    try { sVdImgHt.quitSafely(); } catch (Throwable ignored) {}
                    sVdImgHt = null;
                    sVdImgHandler = null;
                }
            }
            synchronized (UIA_LOCK) {
                closeEditorLocked();
                if (sUiaHt == ht) {
                    sUiaHt = null;
                }
            }
            ht.quitSafely();
        }
    }

    private static Looper ensureUiaLooperLocked() {
        if (sUiaHt == null || !sUiaHt.isAlive()) {
            sUiaHt = new HandlerThread("VdHostShellUia");
            sUiaHt.start();
        }
        return sUiaHt.getLooper();
    }

    private static String dispatchLine(HandlerThread ht, String line) {
        try {
            if (line.startsWith("{")) {
                Map<String, Object> req = MiniJson.parseObject(line);
                String c = MiniJson.getString(req, "cmd");
                if ("quit".equals(c)) return null;
                if ("register-surface-host".equals(c)) {
                    String authority = MiniJson.getString(req, "authority");
                    String pkg = MiniJson.getString(req, "package");
                    return runRegisterSurfaceHost(authority, pkg);
                }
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
                    return runVdCreate(w, h, dpi, name, allowLockscreen,
                            MiniJson.getList(req, "top_inset_packages"));
                }
                if ("vd-sync-top".equals(c)) {
                    return runVdSyncTop(MiniJson.getInt(req, "display_id", -1));
                }
                if ("vd-inset".equals(c)) {
                    return runVdInset(MiniJson.getInt(req, "display_id", -1),
                            MiniJson.getLong(req, "attach_token", 0L),
                            MiniJson.getInt(req, "width", 0), MiniJson.getInt(req, "height", 0),
                            MiniJson.getInt(req, "ime_bottom", -1), MiniJson.getString(req, "package"),
                            MiniJson.getBool(req, "detached_only", false));
                }
                if ("vd-resize".equals(c)) {
                    return runVdResize(MiniJson.getInt(req, "display_id", -1),
                            MiniJson.getLong(req, "attach_token", 0L),
                            MiniJson.getInt(req, "width", 0), MiniJson.getInt(req, "height", 0));
                }
                if ("vd-info".equals(c) || "vd-list".equals(c)) {
                    return runVdList();
                }
                if ("vd-destroy".equals(c)) {
                    boolean all = MiniJson.getBool(req, "all", false);
                    int displayId = MiniJson.getInt(req, "display_id", -1);
                    boolean removeTask = MiniJson.getBool(req, "remove_task", false);
                    return runVdDestroy(displayId, all, removeTask);
                }
                if ("vd-grab".equals(c)) {
                    int displayId = MiniJson.getInt(req, "display_id", -1);
                    String format = MiniJson.getString(req, "format");
                    int quality = MiniJson.getInt(req, "quality", -1);
                    int maxWidth = MiniJson.getInt(req, "max_width", -1);
                    String ifNoneMatch = MiniJson.getString(req, "if_none_match_hash");
                    return runVdGrab(displayId, format, quality, maxWidth, ifNoneMatch);
                }
                if ("inject-touch".equals(c)) {
                    int displayId = MiniJson.getInt(req, "display_id", -1);
                    String action = MiniJson.getString(req, "action");
                    float x = MiniJson.getFloat(req, "x", -1f);
                    float y = MiniJson.getFloat(req, "y", -1f);
                    return runInjectTouch(displayId, action, x, y);
                }
                if ("inject-scroll".equals(c)) {
                    int displayId = MiniJson.getInt(req, "display_id", -1);
                    float x = MiniJson.getFloat(req, "x", -1f);
                    float y = MiniJson.getFloat(req, "y", -1f);
                    float dx = MiniJson.getFloat(req, "dx", 0f);
                    float dy = MiniJson.getFloat(req, "dy", 0f);
                    return runInjectScroll(displayId, x, y, dx, dy);
                }
                if ("inject-key".equals(c)) {
                    int displayId = MiniJson.getInt(req, "display_id", -1);
                    int keycode = MiniJson.getInt(req, "keycode", -1);
                    return runInjectKey(displayId, keycode);
                }
                if ("vd-stream-start".equals(c)) {
                    int displayId = MiniJson.getInt(req, "display_id", -1);
                    String codec = MiniJson.getString(req, "codec");
                    int bitrate = MiniJson.getInt(req, "bitrate", STREAM_DEFAULT_BITRATE);
                    int fps = MiniJson.getInt(req, "fps", STREAM_DEFAULT_FPS);
                    String token = MiniJson.getString(req, "token");
                    return runVdStreamStart(displayId, codec, bitrate, fps, token);
                }
                if ("vd-stream-stop".equals(c)) {
                    int displayId = MiniJson.getInt(req, "display_id", -1);
                    return runVdStreamStop(displayId);
                }
                if ("vd-stream-sync".equals(c)) {
                    int displayId = MiniJson.getInt(req, "display_id", -1);
                    return runVdStreamSync(displayId);
                }
                if ("app-icon".equals(c)) {
                    String pkg = MiniJson.getString(req, "package");
                    return runAppIcon(pkg);
                }
                if ("clip-get".equals(c)) {
                    boolean includeSensitive = MiniJson.getBool(req, "include_sensitive", false);
                    return runClipGet(includeSensitive);
                }
                if ("clip-set".equals(c)) {
                    String text = MiniJson.getString(req, "text");
                    if (text == null) return errJson("missing_text");
                    boolean sens = MiniJson.getBool(req, "sensitive", false);
                    return runClipSet(text, sens);
                }
                if ("clip-clear".equals(c)) {
                    return runClipClear();
                }
                if ("clip-paste".equals(c)) {
                    String text = MiniJson.getString(req, "text");
                    if (text == null) return errJson("missing_text");
                    int displayId = MiniJson.getInt(req, "display_id", 0);
                    return runClipPaste(text, displayId);
                }
                if ("agent-edit".equals(c)) return agentEdit(req);
                if ("input-text".equals(c)) {
                    String text = MiniJson.getString(req, "text");
                    int displayId = MiniJson.getInt(req, "display_id", 0);
                    boolean clearFirst = MiniJson.getBool(req, "clear_first", false);
                    return runInputText(displayId, text, clearFirst);
                }
                return errJson("unknown_cmd");
            }

            if ("register-surface-host".equals(line)) {
                return runRegisterSurfaceHost(null, null);
            }
            if ("dump".equals(line) || line.startsWith("dump ")) {
                return runFastDump(ht, line.contains("--compressed"), 0);
            }
            if ("vd-info".equals(line) || "vd-list".equals(line)) {
                return runVdList();
            }
            if ("vd-destroy".equals(line)) {
                return runVdDestroy(-1, true, false);
            }
            if ("vd-grab".equals(line) || line.startsWith("vd-grab ")) {
                String[] parts = line.split("\\s+");
                int did = parts.length > 1 ? Integer.parseInt(parts[1]) : -1;
                int q = parts.length > 2 ? Integer.parseInt(parts[2]) : -1;
                int mw = parts.length > 3 ? Integer.parseInt(parts[3]) : -1;
                String hash = parts.length > 4 ? parts[4] : null;
                return runVdGrab(did, null, q, mw, hash);
            }
            if (line.startsWith("inject-touch ")) {
                String[] parts = line.split("\\s+");
                if (parts.length < 5) return errJson("usage: inject-touch <displayId> <down|move|up|cancel> <x> <y>");
                return runInjectTouch(Integer.parseInt(parts[1]), parts[2], Float.parseFloat(parts[3]), Float.parseFloat(parts[4]));
            }
            if (line.startsWith("inject-scroll ")) {
                String[] parts = line.split("\\s+");
                if (parts.length < 6) return errJson("usage: inject-scroll <displayId> <x> <y> <dx> <dy>");
                return runInjectScroll(Integer.parseInt(parts[1]), Float.parseFloat(parts[2]), Float.parseFloat(parts[3]), Float.parseFloat(parts[4]), Float.parseFloat(parts[5]));
            }
            if (line.startsWith("inject-key ")) {
                String[] parts = line.split("\\s+");
                if (parts.length < 3) return errJson("usage: inject-key <displayId> <keycode>");
                return runInjectKey(Integer.parseInt(parts[1]), Integer.parseInt(parts[2]));
            }
            if (line.startsWith("app-icon ")) {
                return runAppIcon(line.substring("app-icon ".length()).trim());
            }
            if ("clip-get".equals(line)) {
                return runClipGet(false);
            }
            if ("clip-clear".equals(line)) {
                return runClipClear();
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
    // Phase 3D: 1-Hop IVdSurface Binder & Host Registration
    // ------------------------------------------------------------------

    private static String runRegisterSurfaceHost(String rawAuthority, String rawPkg) {
        String authority = (rawAuthority != null && !rawAuthority.trim().isEmpty())
                ? rawAuthority.trim() : DEFAULT_SURFACE_AUTHORITY;
        String pkg = (rawPkg != null && !rawPkg.trim().isEmpty())
                ? rawPkg.trim() : DEFAULT_SURFACE_PKG;
        if (!isValidPackageName(pkg)) {
            return errJson("invalid_package_name");
        }
        if (authority.length() > 160 || authority.contains(" ") || !authority.contains(".")) {
            return errJson("invalid_authority");
        }

        Object am = null;
        Binder token = new Binder();
        boolean acquired = false;
        try {
            Context fakeCtx;
            synchronized (VD_LOCK) {
                fakeCtx = getOrCreateFakeShellContextLocked();
            }
            PackageManager pm = fakeCtx.getPackageManager();
            if (pm == null) return errJson("package_manager_unavailable");

            int uid = pm.getPackageUid(pkg, 0);
            if (uid <= 0) return errJson("invalid_vdhost_uid");
            sExpectedVdHostUid = uid;

            IBinder amBinder = ServiceManager.getService("activity");
            if (amBinder == null) return errJson("activity_service_unavailable");
            Class<?> iamStub = Class.forName("android.app.IActivityManager$Stub");
            am = iamStub.getMethod("asInterface", IBinder.class).invoke(null, amBinder);
            if (am == null) return errJson("activity_manager_unavailable");

            Method getCp = am.getClass().getMethod(
                    "getContentProviderExternal", String.class, int.class, IBinder.class, String.class);
            Object holder = getCp.invoke(am, authority, Integer.valueOf(0), token, "*vdhost*");
            if (holder == null) {
                return errJson("surface_provider_unavailable");
            }
            acquired = true;
            Object provider = holder.getClass().getField("provider").get(holder);
            if (provider == null) {
                return errJson("surface_provider_null");
            }

            Bundle extras = new Bundle();
            extras.putBinder(EXTRA_VD_BINDER, sVdSurfaceBinder);
            Method callMethod = provider.getClass().getMethod(
                    "call", AttributionSource.class, String.class, String.class, String.class, Bundle.class);
            Object replyObj = callMethod.invoke(
                    provider, fakeCtx.getAttributionSource(), authority, METHOD_REGISTER_BINDER, null, extras);

            if (replyObj instanceof Bundle) {
                IBinder clientToken = ((Bundle) replyObj).getBinder(EXTRA_CLIENT_TOKEN);
                if (clientToken != null && clientToken.isBinderAlive()) {
                    installClientDeathMonitor(clientToken);
                }
            }
            return "{\"ok\":true,\"registered\":true,\"vdhost_uid\":" + uid + "}";
        } catch (Throwable t) {
            Throwable cause = t.getCause() != null ? t.getCause() : t;
            return errJson("register_surface_host_failed: " + cause.getClass().getSimpleName() + ": " + cause.getMessage());
        } finally {
            if (acquired && am != null) {
                try {
                    Method rmCp = am.getClass().getMethod(
                            "removeContentProviderExternalAsUser", String.class, IBinder.class, int.class);
                    rmCp.invoke(am, authority, token, Integer.valueOf(0));
                } catch (Throwable ignored) {}
            }
        }
    }

    private static void installClientDeathMonitor(final IBinder clientToken) {
        synchronized (SURFACE_HOST_LOCK) {
            if (sClientTokenBinder != null && sClientDeathRecipient != null) {
                try { sClientTokenBinder.unlinkToDeath(sClientDeathRecipient, 0); } catch (Throwable ignored) {}
            }
            final IBinder.DeathRecipient recipient = new IBinder.DeathRecipient() {
                @Override
                public void binderDied() {
                    synchronized (SURFACE_HOST_LOCK) {
                        if (sClientTokenBinder == clientToken) {
                            sClientTokenBinder = null;
                            sClientDeathRecipient = null;
                        }
                    }
                    restoreOffscreenReadersForAllAttachedVds();
                }
            };
            try {
                clientToken.linkToDeath(recipient, 0);
                sClientTokenBinder = clientToken;
                sClientDeathRecipient = recipient;
            } catch (Throwable ignored) {}
        }
    }

    private static void restoreOffscreenReadersForAllAttachedVds() {
        List<Surface> surfacesToRelease = new ArrayList<Surface>();
        List<ImageReader> readersToClose = new ArrayList<ImageReader>();
        synchronized (VD_LOCK) {
            for (VdEntry e : sVds.values()) {
                if (e.closed || e.destroying || e.attachedSurface == null) continue;
                try {
                    Object[] old = reattachOffscreenReaderLocked(e);
                    if (old[0] instanceof Surface) surfacesToRelease.add((Surface) old[0]);
                    if (old[1] instanceof ImageReader) readersToClose.add((ImageReader) old[1]);
                } catch (Throwable ignored) {}
            }
        }
        for (int i = 0; i < surfacesToRelease.size(); i++) {
            try { surfacesToRelease.get(i).release(); } catch (Throwable ignored) {}
        }
        for (int i = 0; i < readersToClose.size(); i++) {
            try { readersToClose.get(i).close(); } catch (Throwable ignored) {}
        }
    }

    private static ImageReader createOffscreenReaderLocked(int width, int height) {
        ensureVdImgThreadLocked();
        ImageReader reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 3);
        // Drain the offscreen surface without retaining pixels outside the capture gate.
        reader.setOnImageAvailableListener(r -> {
            try {
                Image img = r.acquireLatestImage();
                if (img != null) img.close();
            } catch (Throwable ignored) {}
        }, sVdImgHandler);
        return reader;
    }

    /** Must hold VD_LOCK. Returns {oldAttachedSurface, oldImageReader} to close outside lock. */
    private static Object[] reattachOffscreenReaderLocked(VdEntry entry) {
        ImageReader newReader = createOffscreenReaderLocked(entry.width, entry.height);
        entry.vd.setSurface(newReader.getSurface());
        Surface oldAttached = entry.attachedSurface;
        ImageReader oldReader = entry.reader;
        entry.attachedSurface = null;
        entry.detachInsetLocked();
        entry.currentAttachToken = 0L;
        entry.reader = newReader;
        return new Object[] { oldAttached, oldReader };
    }

    private static final class VdSurfaceBinder extends Binder {
        @Override
        protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws RemoteException {
            if (code < TX_ATTACH_SURFACE || code > TX_IS_FOCUSED_EDITABLE) {
                return super.onTransact(code, data, reply, flags);
            }
            data.enforceInterface(IVD_SURFACE_DESC);
            int expectedUid = sExpectedVdHostUid;
            int callerUid = Binder.getCallingUid();
            if (expectedUid <= 0 || callerUid != expectedUid) {
                throw new SecurityException("unauthorized_vdhost_uid:" + callerUid);
            }

            long ident = Binder.clearCallingIdentity();
            try {
                if (code == TX_ATTACH_SURFACE) {
                    handleAttachSurface(data, reply);
                    return true;
                }
                if (code == TX_DETACH_SURFACE) {
                    handleDetachSurface(data, reply);
                    return true;
                }
                if (code == TX_IS_FOCUSED_EDITABLE) {
                    handleIsFocusedEditable(data, reply);
                    return true;
                }
                return false;
            } finally {
                Binder.restoreCallingIdentity(ident);
            }
        }

        private void handleAttachSurface(Parcel data, Parcel reply) {
            int displayId = data.readInt();
            int reqW = data.readInt();
            int reqH = data.readInt();
            int reqDpi = data.readInt();
            long attachToken = data.readLong();
            int hasSurface = data.readInt();
            Surface surface = (hasSurface != 0) ? Surface.CREATOR.createFromParcel(data) : null;

            boolean ok = false;
            int actualW = 0;
            int actualH = 0;
            int actualDpi = 0;
            Surface oldAttached = null;
            ImageReader oldReader = null;
            boolean releaseIncoming = false;

            if (displayId <= 0 || attachToken <= 0L || surface == null || !surface.isValid()
                    || reqW != 0 || reqH != 0 || reqDpi != 0) {
                releaseIncoming = (surface != null);
            } else {
                synchronized (VD_LOCK) {
                    VdEntry entry = sVds.get(Integer.valueOf(displayId));
                    if (entry == null || entry.closed || entry.destroying) {
                        releaseIncoming = true;
                    } else {
                        try {
                            entry.vd.setSurface(surface);
                            oldAttached = entry.attachedSurface;
                            oldReader = entry.reader;
                            entry.attachedSurface = surface;
                            if (entry.currentAttachToken != attachToken) entry.detachInsetLocked();
                            entry.currentAttachToken = attachToken;
                            entry.reader = null;
                            if (entry.activeStream != null && !entry.activeStream.stopRequested) {
                                int ew = alignEvenDim(entry.width);
                                int eh = alignEvenDim(entry.height);
                                boolean sizeChanged = (ew != entry.activeStream.targetWidth
                                        || eh != entry.activeStream.targetHeight);
                                entry.activeStream.targetWidth = ew;
                                entry.activeStream.targetHeight = eh;
                                if (!entry.activeStream.usingMirror) {
                                    // Bubble/PiP took entry.vd directly; upgrade Desktop stream to on-demand mirror VD
                                    entry.activeStream.needMirrorUpgrade = true;
                                } else if (sizeChanged) {
                                    entry.activeStream.pendingReconfig = true;
                                }
                            }
                            actualW = entry.width;
                            actualH = entry.height;
                            actualDpi = entry.dpi;
                            ok = true;
                        } catch (Throwable t) {
                            releaseIncoming = true;
                        }
                    }
                }
            }

            if (releaseIncoming && surface != null) {
                try { surface.release(); } catch (Throwable ignored) {}
            }
            if (oldAttached != null && oldAttached != surface) {
                try { oldAttached.release(); } catch (Throwable ignored) {}
            }
            if (oldReader != null) {
                try { oldReader.close(); } catch (Throwable ignored) {}
            }

            if (reply != null) {
                reply.writeNoException();
                reply.writeInt(ok ? 1 : 0);
                reply.writeInt(actualW);
                reply.writeInt(actualH);
                reply.writeInt(actualDpi);
            }
        }

        private void handleDetachSurface(Parcel data, Parcel reply) {
            int displayId = data.readInt();
            long attachToken = data.readLong();
            boolean detached = false;
            Surface oldAttached = null;
            ImageReader oldReader = null;

            if (displayId > 0 && attachToken > 0L) {
                synchronized (VD_LOCK) {
                    VdEntry entry = sVds.get(Integer.valueOf(displayId));
                    if (entry != null && !entry.closed && !entry.destroying
                            && entry.currentAttachToken == attachToken) {
                        try {
                            Object[] old = reattachOffscreenReaderLocked(entry);
                            oldAttached = (Surface) old[0];
                            oldReader = (ImageReader) old[1];
                            detached = true;
                        } catch (Throwable ignored) {}
                    }
                }
            }

            if (oldAttached != null) {
                try { oldAttached.release(); } catch (Throwable ignored) {}
            }
            if (oldReader != null) {
                try { oldReader.close(); } catch (Throwable ignored) {}
            }

            if (reply != null) {
                reply.writeNoException();
                reply.writeInt(detached ? 1 : 0);
            }
        }

        private void handleIsFocusedEditable(Parcel data, Parcel reply) {
            int displayId = data.readInt();
            boolean editable = false;
            if (displayId > 0 && isActiveVd(displayId)) {
                editable = isFocusedEditableOnDisplay(displayId);
            }
            if (reply != null) {
                reply.writeNoException();
                reply.writeInt(editable ? 1 : 0);
            }
        }
    }

    private static final class CommitResult {
        final boolean ok;
        final String method;
        final String error;

        private CommitResult(boolean ok, String method, String error) {
            this.ok = ok;
            this.method = method;
            this.error = error;
        }

        static CommitResult ok(String method) {
            return new CommitResult(true, method, null);
        }

        static CommitResult err(String error) {
            return new CommitResult(false, null, error);
        }
    }

    private static String runInputText(int displayId, String text, boolean clearFirst) {
        if (displayId < 0) {
            return "{\"ok\":false,\"display_id\":" + displayId + ",\"error\":\"invalid_display_id\"}";
        }
        if (text == null || (text.isEmpty() && !clearFirst)) {
            return "{\"ok\":false,\"display_id\":" + displayId + ",\"error\":\"missing_text\"}";
        }
        if (text.length() > MAX_COMMIT_TEXT_LEN) {
            return "{\"ok\":false,\"display_id\":" + displayId + ",\"error\":\"text_too_long\"}";
        }
        if (displayId > 0 && !isActiveVd(displayId)) {
            return "{\"ok\":false,\"display_id\":" + displayId + ",\"error\":\"no_active_virtual_display\"}";
        }
        CommitResult res = commitTextUnified(displayId, text, clearFirst);
        if (res.ok) {
            return "{\"ok\":true,\"display_id\":" + displayId
                    + ",\"method\":" + MiniJson.quote(res.method) + "}";
        }
        return "{\"ok\":false,\"display_id\":" + displayId
                + ",\"error\":" + MiniJson.quote(res.error != null ? res.error : "input_text_failed") + "}";
    }

    /**
     * Manual text entry for the Bubble keyboard and desktop viewer.
     * MCP input_text uses a separate, node-bound EditSession.
     * - Tier 1 (`key_events`): !clearFirst && pure printable ASCII/\n/\t -> KeyCharacterMap (~1ms/char, zero clipboard, lockscreen-safe).
     * - Tier 2 (`action_set_text`): transient UiAutomation ACTION_SET_TEXT + cursor splice + ACTION_SET_SELECTION
     *   (zero clipboard CJK/Emoji & atomic clearFirst, skips password fields, respects isShowingHintText(), lockscreen-safe).
     * - Tier 3 (`clip_paste_fallback`): only when Tier 2 permits fallback -> CLIP_LOCK fail-closed lockscreen + EXTRA_IS_SENSITIVE=true
     *   temp clip + 1-hop KEYCODE_PASTE (279) + atomic restore.
     */
    private static CommitResult commitTextUnified(int displayId, String text, boolean clearFirst) {
        boolean locked = isDeviceKeyguardLocked();
        if (locked) {
            if (displayId == 0) {
                return CommitResult.err("DEVICE_LOCKED");
            }
            boolean allowLock = false;
            synchronized (VD_LOCK) {
                VdEntry e = sVds.get(Integer.valueOf(displayId));
                allowLock = (e != null && !e.closed && !e.destroying && e.allowLockscreen);
            }
            if (!allowLock) {
                return CommitResult.err("LOCKSCREEN_VD_DISABLED");
            }
        }

        // Tier 1: Zero-clipboard, zero-UiAutomation fast KeyCharacterMap events for pure ASCII (when not clearing)
        if (!clearFirst && !text.isEmpty() && isPurePrintableAsciiOrControl(text)) {
            if (injectAsciiTextInternal(displayId, text)) {
                return CommitResult.ok("key_events");
            }
        }

        // Tier 2: Zero-clipboard CJK/Emoji/clearFirst via transient UiAutomation ACTION_SET_TEXT
        CommitResult edit = commitTextViaActionSetText(displayId, text, clearFirst);
        if (edit != null) return edit;

        // Tier 3: Sensitive-marked atomic clipboard paste fallback (fails closed if device is locked!)
        synchronized (CLIP_LOCK) {
            return commitTextViaClipboardLocked(displayId, text, clearFirst);
        }
    }

    private static boolean isPurePrintableAsciiOrControl(String text) {
        for (int i = 0; i < text.length(); i++) {
            char c = text.charAt(i);
            boolean ok = (c >= 0x20 && c <= 0x7E) || c == '\n' || c == '\t';
            if (!ok) return false;
        }
        return true;
    }

    private static boolean injectAsciiTextInternal(int displayId, String text) {
        try {
            KeyCharacterMap kcm = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD);
            if (kcm == null) return false;
            synchronized (INPUT_LOCK) {
                ensureInputInjectorLocked();
                StringBuilder run = new StringBuilder();
                for (int i = 0; i < text.length(); i++) {
                    char c = text.charAt(i);
                    if (c == '\n' || c == '\t') {
                        if (run.length() > 0) {
                            if (!injectKcmRunLocked(displayId, kcm, run.toString())) return false;
                            run.setLength(0);
                        }
                        int kc = (c == '\n') ? KeyEvent.KEYCODE_ENTER : KeyEvent.KEYCODE_TAB;
                        if (!injectKeyLocked(displayId, kc, 0)) return false;
                    } else {
                        run.append(c);
                    }
                }
                if (run.length() > 0) {
                    if (!injectKcmRunLocked(displayId, kcm, run.toString())) return false;
                }
                return true;
            }
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static boolean injectKcmRunLocked(int displayId, KeyCharacterMap kcm, String run) throws Exception {
        KeyEvent[] events = kcm.getEvents(run.toCharArray());
        if (events == null || events.length == 0) return false;
        for (int i = 0; i < events.length; i++) {
            KeyEvent raw = events[i];
            if (raw == null) continue;
            long now = SystemClock.uptimeMillis();
            KeyEvent ev = new KeyEvent(
                    now, now, raw.getAction(), raw.getKeyCode(), 0,
                    raw.getMetaState(), raw.getDeviceId(), raw.getScanCode(),
                    raw.getFlags(), InputDevice.SOURCE_KEYBOARD);
            sSetDisplayIdMethod.invoke(ev, Integer.valueOf(displayId));
            Object r = sInjectInputEventMethod.invoke(
                    sInputManagerInstance, ev, Integer.valueOf(INJECT_INPUT_EVENT_MODE_ASYNC));
            if (!(r instanceof Boolean) || !((Boolean) r).booleanValue()) {
                return false;
            }
        }
        return true;
    }

    private static AccessibilityNodeInfo findFocusedEditableNodeLocked(UiAutomation ua, int displayId) throws Exception {
        if (displayId == 0) {
            AccessibilityNodeInfo root = null;
            for (int r = 0; r < 6; r++) {
                root = ua.getRootInActiveWindow();
                if (root != null) break;
                Thread.sleep(10);
            }
            if (root != null) {
                AccessibilityNodeInfo foc = root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
                if (foc != null && isNodeEditable(foc)) return foc;
                int[] budget = new int[] { 500 };
                AccessibilityNodeInfo rec = findFocusedEditableNodeRec(root, 0, budget);
                if (rec != null) return rec;
            }
            return null;
        }

        AccessibilityNodeInfo root = awaitApplicationRoot(ua, displayId, true);
        if (root == null || root.getPackageName() == null) return null;
        AccessibilityNodeInfo node = EditorTarget.keyboardTarget(root);
        if (node != null) return node;
        return EditorTarget.keyboardTarget(expandSameWindow(ua, root, displayId, true));
    }

    // Accessibility window IDs can change on every connect. Keep one short-lived
    // connection while the daemon rechecks policy between focus, write and submit.
    // Only the exact request can consume it. No cached node is used for an action.
    private static final java.util.Timer EDIT_TIMEOUT = new java.util.Timer("EditorTimeout", true);
    private static EditSession sEdit; // guarded by UIA_LOCK

    private static final class EditSession extends java.util.TimerTask {
        final UiAutomation ua = new UiAutomation(ensureUiaLooperLocked(), new UiAutomationConnection());
        final String token = java.util.UUID.randomUUID().toString();
        final int display;
        final String pkg;
        EditorTarget target;
        boolean written;
        long deadline;

        EditSession(int display, String pkg) {
            this.display = display;
            this.pkg = pkg;
        }

        @Override public void run() {
            synchronized (UIA_LOCK) {
                if (sEdit == this) closeEditorLocked();
            }
        }
    }

    private static void closeEditorLocked() {
        EditSession edit = sEdit;
        if (edit == null) return;
        sEdit = null;
        edit.cancel();
        try { edit.ua.disconnect(); } catch (Throwable ignored) {}
        try { edit.ua.destroy(); } catch (Throwable ignored) {}
    }

    private static boolean editorAllowed(int displayId) {
        if (displayId < 0 || (displayId > 0 && !isActiveVd(displayId))) return false;
        if (!isDeviceKeyguardLocked()) return true;
        synchronized (VD_LOCK) {
            VdEntry vd = sVds.get(Integer.valueOf(displayId));
            return displayId > 0 && vd != null && vd.allowLockscreen && !vd.closed && !vd.destroying;
        }
    }

    private static String agentEdit(Map<String, Object> req) {
        int displayId = MiniJson.getInt(req, "display_id", -1);
        String pkg = MiniJson.getString(req, "package");
        String op = MiniJson.getString(req, "op");
        boolean check = "check".equals(op);
        boolean focus = "focus".equals(op);
        boolean acquire = check || focus;
        // A read-only probe can never select a target, acquire focus, or
        // borrow an existing edit. A later write starts its own acquisition.
        if (check && (displayId <= 0 || req.containsKey("left") || req.containsKey("editor")
                || req.containsKey("text"))) return errJson("INVALID_EDIT_TARGET");
        if (pkg == null || pkg.isEmpty() || displayId < 0 || (displayId > 0 && !isActiveVd(displayId))) {
            return errJson("INVALID_EDIT_TARGET");
        }
        synchronized (UIA_LOCK) {
            if (sEdit != null && SystemClock.uptimeMillis() >= sEdit.deadline) closeEditorLocked();
            if (acquire) {
                if (sEdit != null) return errJson("EDITOR_BUSY");
                sEdit = new EditSession(displayId, pkg);
            } else if (sEdit == null || sEdit.display != displayId || !sEdit.pkg.equals(pkg)
                    || !sEdit.token.equals(MiniJson.getString(req, "editor"))) {
                return errJson("EDITOR_CHANGED");
            }
            EditSession edit = sEdit;
            boolean keep = false;
            try {
                if (!editorAllowed(displayId)) return errJson("LOCKSCREEN_VD_DISABLED");
                if (acquire) {
                    edit.ua.connect();
                    AccessibilityServiceInfo info = edit.ua.getServiceInfo();
                    info.flags |= AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS | 0x10;
                    info.flags &= ~AccessibilityServiceInfo.FLAG_INCLUDE_NOT_IMPORTANT_VIEWS;
                    edit.ua.setServiceInfo(info);
                } else {
                    refreshAutomation(edit.ua);
                }
                AccessibilityNodeInfo root = awaitApplicationRoot(edit.ua, displayId, true);
                Map<String, Object> target = focus && req.containsKey("left") ? req : null;
                AccessibilityNodeInfo node = EditorTarget.resolve(root, pkg, target);
                // Expand only during target acquisition. Never switch trees
                // between focus, write and submit or repeat a dispatched action.
                if (acquire && node == null && root != null) {
                    if (!pkg.equals(cs(root.getPackageName()))) return errJson("EDITOR_CHANGED");
                    root = expandSameWindow(edit.ua, root, displayId, true);
                    if (root == null) return errJson("EDITOR_CHANGED");
                    node = EditorTarget.resolve(root, pkg, target);
                }
                if (node == null) return errJson(acquire ? EditorTarget.acquisitionFailure(root) : "EDITOR_CHANGED");
                if (!editorAllowed(displayId)) return errJson("LOCKSCREEN_VD_DISABLED");
                if (check) return "{\"ok\":true,\"focused\":true}";
                if (focus) {
                    edit.target = new EditorTarget(node);
                    if (!node.isFocused() && !node.performAction(AccessibilityNodeInfo.ACTION_FOCUS, null)) {
                        return errJson("EDITOR_FOCUS_FAILED");
                    }
                    edit.deadline = SystemClock.uptimeMillis() + 3000;
                    EDIT_TIMEOUT.schedule(edit, 3000);
                    keep = true;
                    return "{\"ok\":true,\"editor\":" + MiniJson.quote(edit.token) + "}";
                }
                if (!edit.target.matches(node) || SystemClock.uptimeMillis() >= edit.deadline) {
                    return errJson("EDITOR_CHANGED");
                }
                if ("write".equals(op) && !edit.written) {
                    String text = MiniJson.getString(req, "text");
                    if (text == null || text.length() > MAX_COMMIT_TEXT_LEN
                            || !setEditorText(node, text, MiniJson.getBool(req, "clear_first", false))) {
                        return errJson("EDITOR_WRITE_FAILED");
                    }
                    edit.written = true;
                    keep = MiniJson.getBool(req, "submit", false);
                    return "{\"ok\":true,\"method\":\"action_set_text\"}";
                }
                if ("submit".equals(op) && edit.written
                        && node.performAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_IME_ENTER.getId(), null)) {
                    return "{\"ok\":true}";
                }
                return errJson("submit".equals(op) && edit.written ? "EDITOR_SUBMIT_FAILED" : "EDITOR_CHANGED");
            } catch (Throwable ignored) {
                return errJson("EDITOR_CHECK_FAILED");
            } finally {
                if (!keep) closeEditorLocked();
            }
        }
    }

    private static boolean setEditorText(AccessibilityNodeInfo node, String text, boolean clearFirst) {
        // Both the local keyboard and MCP use this path. Never splice a password.
        if (EditorTarget.isPassword(node)) return false;
        boolean isHint = false;
        try {
            isHint = node.isShowingHintText();
        } catch (Throwable ignored) {}

        String existing = (!isHint && node.getText() != null) ? node.getText().toString() : "";
        final String newText;
        final int newCursor;
        if (clearFirst) {
            newText = text;
            newCursor = newText.length();
        } else {
            int selStart = -1;
            int selEnd = -1;
            try {
                selStart = node.getTextSelectionStart();
                selEnd = node.getTextSelectionEnd();
            } catch (Throwable ignored) {}
            if (selStart < 0 || selStart > existing.length()
                    || selEnd < 0 || selEnd > existing.length()) {
                selStart = existing.length();
                selEnd = existing.length();
            }
            int lo = Math.min(selStart, selEnd);
            int hi = Math.max(selStart, selEnd);
            newText = existing.substring(0, lo) + text + existing.substring(hi);
            newCursor = lo + text.length();
        }

        Bundle setArgs = new Bundle();
        setArgs.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, newText);
        boolean setOk = node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, setArgs);
        if (!setOk) {
            return false;
        }

        try {
            Bundle selArgs = new Bundle();
            selArgs.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, newCursor);
            selArgs.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, newCursor);
            node.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, selArgs);
        } catch (Throwable ignored) {}
        return true;
    }

    /** A null result allows the manual fallback. A known password must never reach it. */
    private static CommitResult commitTextViaActionSetText(int displayId, String text, boolean clearFirst) {
        synchronized (UIA_LOCK) {
            closeEditorLocked();
            UiAutomation ua = new UiAutomation(ensureUiaLooperLocked(), new UiAutomationConnection());
            try {
                ua.connect();
                AccessibilityServiceInfo info = ua.getServiceInfo();
                if (info != null) {
                    info.flags &= ~AccessibilityServiceInfo.FLAG_INCLUDE_NOT_IMPORTANT_VIEWS;
                    if (displayId > 0) {
                        info.flags |= AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS;
                    }
                    ua.setServiceInfo(info);
                }
                AccessibilityNodeInfo node = findFocusedEditableNodeLocked(ua, displayId);
                if (node == null) return null;
                if (EditorTarget.isPassword(node)) return CommitResult.err("PASSWORD_CLIPBOARD_PROTECTED");
                return setEditorText(node, text, clearFirst) ? CommitResult.ok("action_set_text") : null;
            } catch (Throwable ignored) {
                return null;
            } finally {
                try { ua.disconnect(); } catch (Throwable ignored) {}
                try { ua.destroy(); } catch (Throwable ignored) {}
            }
        }
    }

    /** Must hold CLIP_LOCK. Tier 3 fallback: EXTRA_IS_SENSITIVE=true temp clip + 1-hop KEYCODE_PASTE + atomic restore. */
    private static CommitResult commitTextViaClipboardLocked(int displayId, String text, boolean clearFirst) {
        if (isDeviceKeyguardLocked()) {
            return CommitResult.err(displayId == 0 ? "DEVICE_LOCKED" : "DEVICE_LOCKED_CLIPBOARD_PROTECTED");
        }
        if (clearFirst && text.isEmpty()) {
            boolean selOk = injectKeyWithMetaInternal(
                    displayId, KeyEvent.KEYCODE_A, KeyEvent.META_CTRL_ON | KeyEvent.META_CTRL_LEFT_ON);
            try { Thread.sleep(15); } catch (InterruptedException ignored) {}
            boolean delOk = injectKeyInternal(displayId, KeyEvent.KEYCODE_DEL);
            return (selOk && delOk) ? CommitResult.ok("clip_paste_fallback") : CommitResult.err("clear_key_failed");
        }
        IClipboard cb = IClipboard.Stub.asInterface(ServiceManager.getService("clipboard"));
        if (cb == null) return CommitResult.err("no_clipboard_service");
        ClipData orig = null;
        boolean hadOrig = false;
        boolean origSensitive = false;
        boolean mutated = false;
        try {
            hadOrig = cb.hasPrimaryClip(CALLING_PKG, null, 0, 0);
            if (hadOrig) {
                ClipDescription origDesc = cb.getPrimaryClipDescription(CALLING_PKG, null, 0, 0);
                origSensitive = isSensitive(origDesc);
                orig = cb.getPrimaryClip(CALLING_PKG, null, 0, 0);
                if (orig == null) {
                    // Fail closed: never clobber an unreadable / restricted sensitive clipboard
                    return CommitResult.err(origSensitive ? "ORIGINAL_CLIPBOARD_SENSITIVE" : "ORIGINAL_CLIPBOARD_UNREADABLE");
                }
                if (origSensitive) {
                    ensureSensitiveFlag(orig);
                }
            }
            ClipData clip = ClipData.newPlainText("vdhost-ime", text);
            ensureSensitiveFlag(clip); // Suppress Android 13-17 plaintext paste toast/preview
            cb.setPrimaryClip(clip, CALLING_PKG, null, 0, 0);
            mutated = true;
            Thread.sleep(15);
            if (clearFirst) {
                injectKeyWithMetaInternal(
                        displayId, KeyEvent.KEYCODE_A, KeyEvent.META_CTRL_ON | KeyEvent.META_CTRL_LEFT_ON);
                Thread.sleep(15);
            }
            boolean pasted = injectKeyInternal(displayId, KeyEvent.KEYCODE_PASTE);
            Thread.sleep(45);
            return pasted ? CommitResult.ok("clip_paste_fallback") : CommitResult.err("paste_key_failed");
        } catch (Throwable t) {
            return CommitResult.err(t.getClass().getSimpleName() + ": " + t.getMessage());
        } finally {
            if (mutated) {
                try {
                    restoreClipboard(cb, hadOrig, orig, origSensitive);
                } catch (Throwable ignored) {}
            }
        }
    }

    private static boolean isNodeEditable(AccessibilityNodeInfo n) {
        if (n == null) return false;
        if (n.isEditable()) return true;
        CharSequence cls = n.getClassName();
        return cls != null && cls.toString().contains("EditText");
    }

    private static AccessibilityNodeInfo findFocusedEditableNodeRec(AccessibilityNodeInfo n, int depth, int[] budget) {
        if (n == null || depth > 24 || budget[0] <= 0) return null;
        budget[0]--;
        if (n.isFocused() && isNodeEditable(n)) return n;
        int cc = n.getChildCount();
        for (int i = 0; i < cc; i++) {
            AccessibilityNodeInfo found = findFocusedEditableNodeRec(n.getChild(i), depth + 1, budget);
            if (found != null) return found;
        }
        return null;
    }

    private static boolean isFocusedEditableOnDisplay(int displayId) {
        synchronized (UIA_LOCK) {
            // The delayed Bubble probe may run between agent focus and write.
            // Borrow the open session without changing flags or closing it.
            boolean borrowed = sEdit != null;
            UiAutomation ua = borrowed ? sEdit.ua :
                    new UiAutomation(ensureUiaLooperLocked(), new UiAutomationConnection());
            try {
                if (borrowed) {
                    refreshAutomation(ua);
                } else {
                    ua.connect();
                    AccessibilityServiceInfo info = ua.getServiceInfo();
                    if (info == null) return false;
                    info.flags |= AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS
                            | AccessibilityServiceInfo.FLAG_INCLUDE_NOT_IMPORTANT_VIEWS;
                    ua.setServiceInfo(info);
                }
                // The Bubble already schedules a bounded follow-up. Do not
                // sleep with a transient UiAutomation open across rotation:
                // its disconnect restores the original rotation lock.
                return EditorTarget.needsKeyboard(applicationRoot(ua, displayId, true));
            } catch (Throwable ignored) {
                return false;
            } finally {
                if (!borrowed) {
                    try { ua.disconnect(); } catch (Throwable ignored) {}
                    try { ua.destroy(); } catch (Throwable ignored) {}
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Phase 3D: Real-Time TaskStackListener & Targeted Per-VD removeTask
    // ------------------------------------------------------------------

    private static Object getActivityTaskManagerService() {
        Object cur = sAtmService;
        if (cur != null) return cur;
        try {
            Class<?> atmCls = Class.forName("android.app.ActivityTaskManager");
            Object svc = atmCls.getMethod("getService").invoke(null);
            if (svc != null) {
                sAtmService = svc;
                return svc;
            }
        } catch (Throwable ignored) {}
        return null;
    }

    private static int readIntField(Object obj, String fieldName, int def) {
        if (obj == null) return def;
        try {
            Field f = obj.getClass().getField(fieldName);
            return f.getInt(obj);
        } catch (Throwable ignored) {}
        Class<?> c = obj.getClass();
        while (c != null) {
            try {
                Field f = c.getDeclaredField(fieldName);
                f.setAccessible(true);
                return f.getInt(obj);
            } catch (Throwable ignored) {
                c = c.getSuperclass();
            }
        }
        return def;
    }

    private static Object readObjectField(Object obj, String fieldName) {
        if (obj == null) return null;
        try {
            Field f = obj.getClass().getField(fieldName);
            return f.get(obj);
        } catch (Throwable ignored) {}
        Class<?> c = obj.getClass();
        while (c != null) {
            try {
                Field f = c.getDeclaredField(fieldName);
                f.setAccessible(true);
                return f.get(obj);
            } catch (Throwable ignored) {
                c = c.getSuperclass();
            }
        }
        return null;
    }

    private static String extractPackageFromTaskInfo(Object info) {
        if (info == null) return null;
        String[] fields = new String[] { "topActivity", "baseActivity", "realActivity", "origActivity" };
        for (int i = 0; i < fields.length; i++) {
            Object val = readObjectField(info, fields[i]);
            if (val instanceof ComponentName) {
                String pkg = ((ComponentName) val).getPackageName();
                if (pkg != null && !pkg.isEmpty()) {
                    return pkg;
                }
            }
        }
        return null;
    }

    private static String getTopPackageOnDisplay(int displayId, int preferredTaskId) {
        if (displayId <= 0) return null;
        try {
            Object atm = getActivityTaskManagerService();
            if (atm == null) return null;
            Method m = atm.getClass().getMethod("getAllRootTaskInfosOnDisplay", int.class);
            Object res = m.invoke(atm, Integer.valueOf(displayId));
            if (!(res instanceof List)) return null;
            List<?> list = (List<?>) res;
            String firstPkg = null;
            for (int i = 0; i < list.size(); i++) {
                Object info = list.get(i);
                String pkg = extractPackageFromTaskInfo(info);
                if (pkg == null || pkg.isEmpty()) continue;
                if (firstPkg == null) {
                    firstPkg = pkg;
                }
                if (preferredTaskId > 0 && readIntField(info, "taskId", -1) == preferredTaskId) {
                    return pkg;
                }
            }
            return firstPkg;
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static void maybeEmitVdAppReady(int displayId, String pkg) {
        if (displayId <= 0 || pkg == null || pkg.isEmpty()) return;
        boolean shouldEmit = false;
        synchronized (VD_LOCK) {
            VdEntry e = sVds.get(Integer.valueOf(displayId));
            if (e != null && !e.closed && !e.destroying) {
                if (!pkg.equals(e.lastReportedPkg)) {
                    if (e.inset != null && !pkg.equals(e.inset.pkg)) e.detachInsetLocked();
                    e.lastReportedPkg = pkg;
                    shouldEmit = true;
                }
            }
        }
        // Strictly emit outside VD_LOCK (OUT_LOCK only) to maintain lock DAG
        if (shouldEmit) {
            emitEvent("{\"event\":\"vd_app_ready\",\"display_id\":" + displayId
                    + ",\"package\":" + MiniJson.quote(pkg) + "}");
        }
    }

    private static void clearLastReportedPkg(int displayId) {
        if (displayId <= 0) return;
        synchronized (VD_LOCK) {
            VdEntry e = sVds.get(Integer.valueOf(displayId));
            if (e != null) {
                e.lastReportedPkg = null;
            }
        }
    }

    private static List<Integer> getRootTaskIdsOnDisplay(int displayId) {
        List<Integer> ids = new ArrayList<Integer>();
        if (displayId <= 0) return ids;
        try {
            Object atm = getActivityTaskManagerService();
            if (atm == null) return ids;
            Method m = atm.getClass().getMethod("getAllRootTaskInfosOnDisplay", int.class);
            Object res = m.invoke(atm, Integer.valueOf(displayId));
            if (res instanceof List) {
                List<?> list = (List<?>) res;
                for (int i = 0; i < list.size(); i++) {
                    Object info = list.get(i);
                    int tid = readIntField(info, "taskId", -1);
                    if (tid > 0) {
                        ids.add(Integer.valueOf(tid));
                    }
                }
            }
        } catch (Throwable ignored) {}
        return ids;
    }

    private static boolean removeTaskById(int taskId) {
        if (taskId <= 0) return false;
        try {
            Object atm = getActivityTaskManagerService();
            if (atm == null) return false;
            Method m = atm.getClass().getMethod("removeTask", int.class);
            Object res = m.invoke(atm, Integer.valueOf(taskId));
            return (res instanceof Boolean) && ((Boolean) res).booleanValue();
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static boolean isActiveVd(int displayId) {
        if (displayId <= 0) return false;
        synchronized (VD_LOCK) {
            VdEntry e = sVds.get(Integer.valueOf(displayId));
            return e != null && !e.closed && !e.destroying;
        }
    }

    private static List<Integer> snapshotActiveVdIds() {
        synchronized (VD_LOCK) {
            List<Integer> ids = new ArrayList<Integer>(sVds.size());
            for (VdEntry e : sVds.values()) {
                if (!e.closed && !e.destroying) {
                    ids.add(Integer.valueOf(e.displayId));
                }
            }
            return ids;
        }
    }

    private static void syncTasksForAllActiveVds() {
        List<Integer> vdIds = snapshotActiveVdIds();
        for (int i = 0; i < vdIds.size(); i++) {
            int vid = vdIds.get(i).intValue();
            List<Integer> tids = getRootTaskIdsOnDisplay(vid);
            for (int j = 0; j < tids.size(); j++) {
                sTaskToVd.put(tids.get(j), Integer.valueOf(vid));
            }
        }
    }

    private static void maybeEmitTaskHandoff(int vdDisplayId, int taskId, int newDisplayId) {
        if (vdDisplayId <= 0 || newDisplayId != 0) return;
        if (!isActiveVd(vdDisplayId)) return;
        List<Integer> remaining = getRootTaskIdsOnDisplay(vdDisplayId);
        if (remaining.isEmpty()) {
            clearLastReportedPkg(vdDisplayId);
            emitEvent("{\"event\":\"vd_task_handoff\",\"display_id\":" + vdDisplayId
                    + ",\"task_id\":" + taskId
                    + ",\"new_display_id\":0}");
        }
    }

    private static void checkInsetTask(int taskId, int displayId) {
        scheduleTopCheck();
        synchronized (VD_LOCK) {
            for (VdEntry entry : sVds.values()) {
                if (entry.inset != null && entry.inset.taskId == taskId && entry.displayId != displayId) {
                    entry.detachInsetLocked();
                }
            }
        }
    }

    // Task callbacks can arrive in bursts or before the task is visible.
    // Only notify the daemon. Its serialized command rechecks the live token.
    private static void scheduleTopCheck() {
        synchronized (VD_LOCK) {
            if (sVdImgHandler == null || sVds.isEmpty() || sTopCheckPending) return;
            sTopCheckPending = sVdImgHandler.postDelayed(() -> {
                synchronized (VD_LOCK) { sTopCheckPending = false; }
                for (int id : snapshotActiveVdIds()) {
                    VdEntry entry;
                    synchronized (VD_LOCK) { entry = sVds.get(id); }
                    if (entry == null || entry.topInsetPackages == null) continue;
                    try {
                        TaskInset task = TaskInset.topTarget(getActivityTaskManagerService(), id,
                                entry.topInsetPackages);
                        synchronized (VD_LOCK) {
                            if (sVds.get(id) != entry || entry.closed || entry.destroying
                                    || !entry.needsTopUpdate(task)) continue;
                        }
                        emitEvent("{\"event\":\"vd_top_inset_needed\",\"display_id\":" + id + "}");
                    } catch (ReflectiveOperationException ignored) {}
                }
            }, 60);
        }
    }

    private static void registerTaskStackListenerQuietly() {
        if (sTaskStackListener != null) return;
        try {
            Object atm = getActivityTaskManagerService();
            if (atm == null) return;
            TaskStackListener listener = new TaskStackListener() {
                @Override
                public void onTaskStackChanged() { scheduleTopCheck(); }

                @Override
                public void onTaskCreated(int taskId, ComponentName componentName) {
                    scheduleTopCheck();
                    try {
                        syncTasksForAllActiveVds();
                        Integer vid = sTaskToVd.get(Integer.valueOf(taskId));
                        if (vid != null && isActiveVd(vid.intValue())) {
                            String pkg = componentName != null ? componentName.getPackageName() : null;
                            if (pkg == null || pkg.isEmpty()) {
                                pkg = getTopPackageOnDisplay(vid.intValue(), taskId);
                            }
                            maybeEmitVdAppReady(vid.intValue(), pkg);
                        }
                    } catch (Throwable ignored) {}
                }

                @Override
                public void onTaskDisplayChanged(int taskId, int newDisplayId) {
                    try {
                        checkInsetTask(taskId, newDisplayId);
                        if (newDisplayId > 0 && isActiveVd(newDisplayId)) {
                            Integer prevVd = sTaskToVd.put(Integer.valueOf(taskId), Integer.valueOf(newDisplayId));
                            if (prevVd != null && prevVd.intValue() != newDisplayId && isActiveVd(prevVd.intValue())) {
                                if (getRootTaskIdsOnDisplay(prevVd.intValue()).isEmpty()) {
                                    clearLastReportedPkg(prevVd.intValue());
                                }
                            }
                            String pkg = getTopPackageOnDisplay(newDisplayId, taskId);
                            maybeEmitVdAppReady(newDisplayId, pkg);
                        } else if (newDisplayId == 0) {
                            Integer prevVd = sTaskToVd.remove(Integer.valueOf(taskId));
                            if (prevVd != null) {
                                maybeEmitTaskHandoff(prevVd.intValue(), taskId, 0);
                            }
                        } else {
                            Integer prevVd = sTaskToVd.remove(Integer.valueOf(taskId));
                            if (prevVd != null && isActiveVd(prevVd.intValue())) {
                                if (getRootTaskIdsOnDisplay(prevVd.intValue()).isEmpty()) {
                                    clearLastReportedPkg(prevVd.intValue());
                                }
                            }
                        }
                    } catch (Throwable ignored) {}
                }

                @Override
                public void onTaskMovedToFront(ActivityManager.RunningTaskInfo taskInfo) {
                    if (taskInfo == null) return;
                    try {
                        int tid = readIntField(taskInfo, "taskId", -1);
                        int did = readIntField(taskInfo, "displayId", -1);
                        if (tid <= 0) return;
                        checkInsetTask(tid, did);
                        if (did > 0 && isActiveVd(did)) {
                            Integer prevVd = sTaskToVd.put(Integer.valueOf(tid), Integer.valueOf(did));
                            if (prevVd != null && prevVd.intValue() != did && isActiveVd(prevVd.intValue())) {
                                if (getRootTaskIdsOnDisplay(prevVd.intValue()).isEmpty()) {
                                    clearLastReportedPkg(prevVd.intValue());
                                }
                            }
                            String pkg = extractPackageFromTaskInfo(taskInfo);
                            if (pkg == null || pkg.isEmpty()) {
                                pkg = getTopPackageOnDisplay(did, tid);
                            }
                            maybeEmitVdAppReady(did, pkg);
                        } else if (did == 0) {
                            Integer prevVd = sTaskToVd.remove(Integer.valueOf(tid));
                            if (prevVd != null) {
                                maybeEmitTaskHandoff(prevVd.intValue(), tid, 0);
                            }
                        }
                    } catch (Throwable ignored) {}
                }

                @Override
                public void onTaskRemoved(int taskId) {
                    try {
                        checkInsetTask(taskId, -1);
                        Integer prevVd = sTaskToVd.remove(Integer.valueOf(taskId));
                        if (prevVd != null && isActiveVd(prevVd.intValue()) && !sDestroyingVds.contains(prevVd)) {
                            if (getRootTaskIdsOnDisplay(prevVd.intValue()).isEmpty()) {
                                clearLastReportedPkg(prevVd.intValue());
                                emitEvent("{\"event\":\"vd_app_exited\",\"display_id\":" + prevVd.intValue() + "}");
                            }
                        }
                    } catch (Throwable ignored) {}
                }
            };
            Method reg = atm.getClass().getMethod("registerTaskStackListener", ITaskStackListener.class);
            reg.invoke(atm, listener);
            sTaskStackListener = listener;
        } catch (Throwable ignored) {}
    }

    private static void unregisterTaskStackListenerQuietly() {
        TaskStackListener listener = sTaskStackListener;
        sTaskStackListener = null;
        if (listener == null) return;
        try {
            Object atm = getActivityTaskManagerService();
            if (atm != null) {
                Method unreg = atm.getClass().getMethod("unregisterTaskStackListener", ITaskStackListener.class);
                unreg.invoke(atm, listener);
            }
        } catch (Throwable ignored) {}
    }

    private static void clearTrackedTasksForVd(int displayId) {
        Iterator<Map.Entry<Integer, Integer>> it = sTaskToVd.entrySet().iterator();
        while (it.hasNext()) {
            Map.Entry<Integer, Integer> e = it.next();
            if (e.getValue() != null && e.getValue().intValue() == displayId) {
                it.remove();
            }
        }
    }

    // ------------------------------------------------------------------
    // Sub-Millisecond Android 17 InputManagerGlobal Touch & Key Injection
    // ------------------------------------------------------------------

    private static void ensureInputInjectorLocked() throws Exception {
        if (sInputManagerInstance != null && sInjectInputEventMethod != null && sSetDisplayIdMethod != null) {
            return;
        }
        sSetDisplayIdMethod = InputEvent.class.getMethod("setDisplayId", int.class);
        try {
            Class<?> imgClass = Class.forName("android.hardware.input.InputManagerGlobal");
            Method getInst = imgClass.getMethod("getInstance");
            Object inst = getInst.invoke(null);
            if (inst != null) {
                Method inject = imgClass.getMethod("injectInputEvent", InputEvent.class, int.class);
                sInputManagerInstance = inst;
                sInjectInputEventMethod = inject;
                return;
            }
        } catch (Throwable ignored) {}

        Context ctx;
        synchronized (VD_LOCK) {
            ctx = getOrCreateFakeShellContextLocked();
        }
        Object im = ctx.getSystemService("input");
        if (im == null) {
            throw new IllegalStateException("input_service_unavailable");
        }
        sInputManagerInstance = im;
        sInjectInputEventMethod = im.getClass().getMethod("injectInputEvent", InputEvent.class, int.class);
    }

    private static boolean injectTouchInternal(int displayId, int action, float x, float y) {
        MotionEvent ev = null;
        try {
            synchronized (INPUT_LOCK) {
                ensureInputInjectorLocked();
                long now = SystemClock.uptimeMillis();
                long downTime;
                if (action == MotionEvent.ACTION_DOWN) {
                    downTime = now;
                    sTouchDownTimeMs.put(Integer.valueOf(displayId), Long.valueOf(now));
                } else {
                    Long stored = sTouchDownTimeMs.get(Integer.valueOf(displayId));
                    if (stored == null) return false;
                    downTime = stored.longValue();
                    if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
                        sTouchDownTimeMs.remove(Integer.valueOf(displayId));
                    }
                }
                ev = MotionEvent.obtain(downTime, now, action, x, y, 0);
                ev.setSource(InputDevice.SOURCE_TOUCHSCREEN);
                sSetDisplayIdMethod.invoke(ev, Integer.valueOf(displayId));
                Object res = sInjectInputEventMethod.invoke(
                        sInputManagerInstance, ev, Integer.valueOf(INJECT_INPUT_EVENT_MODE_ASYNC));
                return (res instanceof Boolean) && ((Boolean) res).booleanValue();
            }
        } catch (Throwable ignored) {
            return false;
        } finally {
            if (ev != null) {
                try { ev.recycle(); } catch (Throwable ignored) {}
            }
        }
    }

    private static boolean injectKeyLocked(int displayId, int keycode, int metaState) throws Exception {
        long now = SystemClock.uptimeMillis();
        KeyEvent down = new KeyEvent(now, now, KeyEvent.ACTION_DOWN, keycode, 0, metaState, -1, 0, 0, InputDevice.SOURCE_KEYBOARD);
        KeyEvent up = new KeyEvent(now, now + 10L, KeyEvent.ACTION_UP, keycode, 0, metaState, -1, 0, 0, InputDevice.SOURCE_KEYBOARD);
        sSetDisplayIdMethod.invoke(down, Integer.valueOf(displayId));
        sSetDisplayIdMethod.invoke(up, Integer.valueOf(displayId));
        Object r1 = sInjectInputEventMethod.invoke(sInputManagerInstance, down, Integer.valueOf(INJECT_INPUT_EVENT_MODE_ASYNC));
        Object r2 = sInjectInputEventMethod.invoke(sInputManagerInstance, up, Integer.valueOf(INJECT_INPUT_EVENT_MODE_ASYNC));
        return (r1 instanceof Boolean && ((Boolean) r1).booleanValue())
                && (r2 instanceof Boolean && ((Boolean) r2).booleanValue());
    }

    private static boolean injectKeyInternal(int displayId, int keycode) {
        return injectKeyWithMetaInternal(displayId, keycode, 0);
    }

    private static boolean injectKeyWithMetaInternal(int displayId, int keycode, int metaState) {
        try {
            synchronized (INPUT_LOCK) {
                ensureInputInjectorLocked();
                return injectKeyLocked(displayId, keycode, metaState);
            }
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static String runInjectTouch(int displayId, String actionStr, float x, float y) {
        if (displayId < 0) return errJson("invalid_display_id");
        if (actionStr == null || !Float.isFinite(x) || !Float.isFinite(y) || x < 0f || y < 0f) {
            return errJson("invalid_touch_args");
        }
        int action;
        if ("down".equals(actionStr)) {
            action = MotionEvent.ACTION_DOWN;
        } else if ("move".equals(actionStr)) {
            action = MotionEvent.ACTION_MOVE;
        } else if ("up".equals(actionStr)) {
            action = MotionEvent.ACTION_UP;
        } else if ("cancel".equals(actionStr)) {
            action = MotionEvent.ACTION_CANCEL;
        } else {
            return errJson("invalid_touch_action");
        }
        if (!injectTouchInternal(displayId, action, x, y)) {
            return errJson("inject_touch_returned_false");
        }
        return "{\"ok\":true}";
    }

    private static boolean injectScrollInternal(int displayId, float x, float y, float dx, float dy) {
        MotionEvent ev = null;
        try {
            synchronized (INPUT_LOCK) {
                ensureInputInjectorLocked();
                long now = SystemClock.uptimeMillis();
                MotionEvent.PointerProperties pp = new MotionEvent.PointerProperties();
                pp.id = 0;
                pp.toolType = MotionEvent.TOOL_TYPE_MOUSE;
                MotionEvent.PointerCoords pc = new MotionEvent.PointerCoords();
                pc.x = x;
                pc.y = y;
                pc.setAxisValue(MotionEvent.AXIS_VSCROLL, dy);
                pc.setAxisValue(MotionEvent.AXIS_HSCROLL, dx);
                ev = MotionEvent.obtain(
                        now, now,
                        MotionEvent.ACTION_SCROLL,
                        1,
                        new MotionEvent.PointerProperties[] { pp },
                        new MotionEvent.PointerCoords[] { pc },
                        0, 0, 1.0f, 1.0f,
                        0, 0,
                        InputDevice.SOURCE_MOUSE,
                        0);
                if (ev == null) return false;
                sSetDisplayIdMethod.invoke(ev, Integer.valueOf(displayId));
                Object res = sInjectInputEventMethod.invoke(
                        sInputManagerInstance, ev, Integer.valueOf(INJECT_INPUT_EVENT_MODE_ASYNC));
                return (res instanceof Boolean) && ((Boolean) res).booleanValue();
            }
        } catch (Throwable ignored) {
            return false;
        } finally {
            if (ev != null) {
                try { ev.recycle(); } catch (Throwable ignored) {}
            }
        }
    }

    private static String runInjectScroll(int displayId, float x, float y, float dx, float dy) {
        // Strictly gated to active managed VDs, never display 0
        if (displayId <= 0 || !isActiveVd(displayId)) {
            return errJson("no_active_virtual_display");
        }
        if (!Float.isFinite(x) || !Float.isFinite(y) || x < 0f || y < 0f
                || !Float.isFinite(dx) || !Float.isFinite(dy)) {
            return errJson("invalid_scroll_args");
        }
        float clampedDx = Math.max(-100f, Math.min(100f, dx));
        float clampedDy = Math.max(-100f, Math.min(100f, dy));
        if (!injectScrollInternal(displayId, x, y, clampedDx, clampedDy)) {
            return errJson("inject_scroll_returned_false");
        }
        return "{\"ok\":true}";
    }

    private static String runInjectKey(int displayId, int keycode) {
        if (displayId < 0) return errJson("invalid_display_id");
        if (keycode <= 0 || keycode > 1000) return errJson("invalid_keycode");
        if (!injectKeyInternal(displayId, keycode)) {
            return errJson("inject_key_returned_false");
        }
        return "{\"ok\":true}";
    }

    // ------------------------------------------------------------------
    // Target App Unmasked 162x162 Adaptive Icon & Label Extractor
    // ------------------------------------------------------------------

    private static boolean isValidPackageName(String pkg) {
        if (pkg == null || pkg.isEmpty() || pkg.length() > 200) return false;
        if (pkg.charAt(0) == '.' || pkg.charAt(pkg.length() - 1) == '.' || pkg.contains("..")) return false;
        boolean hasDot = false;
        for (int i = 0; i < pkg.length(); i++) {
            char c = pkg.charAt(i);
            if (c == '.') {
                hasDot = true;
            } else {
                boolean ok = (c >= 'a' && c <= 'z')
                        || (c >= 'A' && c <= 'Z')
                        || (c >= '0' && c <= '9')
                        || c == '_';
                if (!ok) return false;
            }
        }
        return hasDot;
    }

    private static String runAppIcon(String pkg) {
        if (pkg == null) return errJson("missing_package");
        pkg = pkg.trim();
        if (!isValidPackageName(pkg)) {
            return errJson("invalid_package_name");
        }
        Bitmap bmp = null;
        try {
            Context ctx;
            synchronized (VD_LOCK) {
                ctx = getOrCreateFakeShellContextLocked();
            }
            PackageManager pm = ctx.getPackageManager();
            if (pm == null) return errJson("package_manager_unavailable");

            ApplicationInfo ai = pm.getApplicationInfo(pkg, 0);
            CharSequence labelCs = pm.getApplicationLabel(ai);
            String label = (labelCs != null && labelCs.length() > 0) ? labelCs.toString() : pkg;

            Drawable d = pm.getApplicationIcon(ai);
            final int size = 162;
            bmp = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888);
            Canvas c = new Canvas(bmp);
            if (d instanceof AdaptiveIconDrawable) {
                AdaptiveIconDrawable ad = (AdaptiveIconDrawable) d;
                Drawable bgD = ad.getBackground();
                Drawable fgD = ad.getForeground();
                if (bgD != null) {
                    bgD.setBounds(0, 0, size, size);
                    bgD.draw(c);
                }
                if (fgD != null) {
                    fgD.setBounds(0, 0, size, size);
                    fgD.draw(c);
                }
                if (bgD == null && fgD == null) {
                    d.setBounds(0, 0, size, size);
                    d.draw(c);
                }
            } else if (d != null) {
                c.drawColor(0xFF111827);
                int pad = 27;
                d.setBounds(pad, pad, size - pad, size - pad);
                d.draw(c);
            } else {
                c.drawColor(0xFF0E1526);
            }

            ByteArrayOutputStream bos = new ByteArrayOutputStream(8192);
            if (!bmp.compress(Bitmap.CompressFormat.PNG, 100, bos)) {
                return errJson("icon_png_compress_failed");
            }
            byte[] png = bos.toByteArray();
            String sha = sha256Hex(png);
            String b64 = Base64.encodeToString(png, Base64.NO_WRAP);
            return "{\"ok\":true,\"package\":" + MiniJson.quote(pkg)
                    + ",\"label\":" + MiniJson.quote(label)
                    + ",\"icon_sha256\":" + MiniJson.quote(sha)
                    + ",\"icon_png_b64\":" + MiniJson.quote(b64) + "}";
        } catch (Throwable t) {
            Throwable cause = t.getCause() != null ? t.getCause() : t;
            return errJson("app_icon_failed: " + cause.getClass().getSimpleName() + ": " + cause.getMessage());
        } finally {
            if (bmp != null && !bmp.isRecycled()) {
                bmp.recycle();
            }
        }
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
            sVdImgHt = new HandlerThread("VdHostImgThread");
            sVdImgHt.start();
            sVdImgHandler = new Handler(sVdImgHt.getLooper());
        }
    }

    private static void cleanupAllVirtualDisplaysQuietly() {
        List<VdEntry> toClose;
        List<StreamSession> streamsToStop = new ArrayList<StreamSession>();
        Object vdmToClose;
        synchronized (VD_LOCK) {
            toClose = new ArrayList<VdEntry>(sVds.values());
            for (int i = 0; i < toClose.size(); i++) {
                VdEntry e = toClose.get(i);
                e.destroying = true;
                sDestroyingVds.add(Integer.valueOf(e.displayId));
                if (e.activeStream != null) {
                    streamsToStop.add(e.activeStream);
                    e.activeStream = null;
                }
            }
            sVds.clear();
            vdmToClose = sLockscreenVirtualDevice;
            sLockscreenVirtualDevice = null;
        }
        try {
            for (int i = 0; i < streamsToStop.size(); i++) {
                streamsToStop.get(i).stopAndJoin(1500L);
            }
            for (int i = 0; i < toClose.size(); i++) {
                toClose.get(i).closeQuietly();
            }
            closeVirtualDeviceQuietly(vdmToClose);
            sTaskToVd.clear();
            synchronized (INPUT_LOCK) {
                sTouchDownTimeMs.clear();
            }
        } finally {
            for (int i = 0; i < toClose.size(); i++) {
                sDestroyingVds.remove(Integer.valueOf(toClose.get(i).displayId));
            }
        }
    }

    // ------------------------------------------------------------------
    // Android 14-17 VirtualDeviceManager (Independent PowerGroup >= 1)
    // ------------------------------------------------------------------

    private static void closeVirtualDeviceQuietly(Object vdDev) {
        if (vdDev == null) return;
        try {
            vdDev.getClass().getMethod("close").invoke(vdDev);
        } catch (Throwable ignored) {}
    }

    private static Object popUnusedLockscreenVirtualDeviceLocked() {
        if (sLockscreenVirtualDevice == null) return null;
        for (VdEntry e : sVds.values()) {
            if (e.usesVdm && !e.closed && !e.destroying) {
                return null;
            }
        }
        Object dev = sLockscreenVirtualDevice;
        sLockscreenVirtualDevice = null;
        return dev;
    }

    private static int findExistingVdmAssociationId() {
        try {
            IBinder b = ServiceManager.getService("companiondevice");
            if (b == null) return -1;
            Class<?> stubCls = Class.forName("android.companion.ICompanionDeviceManager$Stub");
            Object icdm = stubCls.getMethod("asInterface", IBinder.class).invoke(null, b);
            if (icdm == null) return -1;
            Object res = icdm.getClass().getMethod("getAssociations", String.class, int.class)
                    .invoke(icdm, CALLING_PKG, Integer.valueOf(0));
            if (!(res instanceof List)) return -1;
            List<?> list = (List<?>) res;
            int fallbackId = -1;
            for (int i = 0; i < list.size(); i++) {
                Object ai = list.get(i);
                if (ai == null) continue;
                try {
                    boolean revoked = ((Boolean) ai.getClass().getMethod("isRevoked").invoke(ai)).booleanValue();
                    if (revoked) continue;
                    boolean selfManaged = ((Boolean) ai.getClass().getMethod("isSelfManaged").invoke(ai)).booleanValue();
                    String profile = (String) ai.getClass().getMethod("getDeviceProfile").invoke(ai);
                    if (!selfManaged || !VDM_PROFILE_APP_STREAMING.equals(profile)) continue;
                    int id = ((Integer) ai.getClass().getMethod("getId").invoke(ai)).intValue();
                    if (id <= 0) continue;
                    String mac = null;
                    try {
                        mac = (String) ai.getClass().getMethod("getDeviceMacAddressAsString").invoke(ai);
                    } catch (Throwable ignored) {}
                    if (VDM_MAC_ADDR.equalsIgnoreCase(mac)) {
                        return id;
                    }
                    if (fallbackId < 0) {
                        fallbackId = id;
                    }
                } catch (Throwable ignored) {}
            }
            return fallbackId;
        } catch (Throwable ignored) {
            return -1;
        }
    }

    private static int ensureVdmAssociationId() {
        int cached = sVdmAssociationId;
        if (cached > 0) {
            // Confirm cached ID is still active (user might have disassociated)
            int cur = findExistingVdmAssociationId();
            if (cur > 0) {
                sVdmAssociationId = cur;
                return cur;
            }
            sVdmAssociationId = -1;
        }
        int existing = findExistingVdmAssociationId();
        if (existing > 0) {
            sVdmAssociationId = existing;
            return existing;
        }
        // Idempotently create a single self-managed APP_STREAMING association for com.android.shell (UID 2000)
        try {
            ProcessBuilder pb = new ProcessBuilder(
                    "/system/bin/cmd", "companiondevice", "associate",
                    "0", CALLING_PKG, VDM_MAC_ADDR, VDM_PROFILE_APP_STREAMING, "true");
            pb.redirectErrorStream(true);
            java.lang.Process p = pb.start();
            try (java.io.InputStream is = p.getInputStream()) {
                byte[] buf = new byte[512];
                while (is.read(buf) != -1) {}
            } catch (Throwable ignored) {}
            p.waitFor();
        } catch (Throwable ignored) {}
        int created = findExistingVdmAssociationId();
        for (int attempt = 0; attempt < 15 && created <= 0; attempt++) {
            try { Thread.sleep(50); } catch (InterruptedException ignored) {}
            created = findExistingVdmAssociationId();
        }
        if (created > 0) {
            sVdmAssociationId = created;
        }
        return created;
    }

    private static Object createLockscreenVirtualDevice(Context fakeCtx, int assocId) throws Exception {
        IBinder vdmBinder = ServiceManager.getService("virtualdevice");
        if (vdmBinder == null) {
            throw new IllegalStateException("virtualdevice_service_unavailable");
        }
        Class<?> ivdmStubCls = Class.forName("android.companion.virtual.IVirtualDeviceManager$Stub");
        Object ivdm = ivdmStubCls.getMethod("asInterface", IBinder.class).invoke(null, vdmBinder);
        if (ivdm == null) {
            throw new IllegalStateException("ivirtualdevicemanager_null");
        }
        Class<?> ivdmCls = Class.forName("android.companion.virtual.IVirtualDeviceManager");
        Class<?> vdmCls = Class.forName("android.companion.virtual.VirtualDeviceManager");
        Constructor<?> vdmCtor = vdmCls.getDeclaredConstructor(ivdmCls, Context.class);
        vdmCtor.setAccessible(true);
        Object vdm = vdmCtor.newInstance(ivdm, fakeCtx);

        Class<?> paramsCls = Class.forName("android.companion.virtual.VirtualDeviceParams");
        int lockStateAlwaysUnlocked = 1;
        try {
            lockStateAlwaysUnlocked = paramsCls.getField("LOCK_STATE_ALWAYS_UNLOCKED").getInt(null);
        } catch (Throwable ignored) {}

        Class<?> builderCls = Class.forName("android.companion.virtual.VirtualDeviceParams$Builder");
        Object builder = builderCls.getDeclaredConstructor().newInstance();
        builderCls.getMethod("setName", String.class).invoke(builder, "vdhost_lockscreen");
        builderCls.getMethod("setLockState", int.class).invoke(builder, Integer.valueOf(lockStateAlwaysUnlocked));
        Object params = builderCls.getMethod("build").invoke(builder);

        return vdmCls.getMethod("createVirtualDevice", int.class, paramsCls)
                .invoke(vdm, Integer.valueOf(assocId), params);
    }

    private static VirtualDisplay createVirtualDisplayViaVdm(
            Object vdDev, String osVdName, int width, int height, int dpi, Surface surface, int flags) throws Exception {
        return createVirtualDisplayViaVdm(vdDev, osVdName, width, height, dpi, surface, flags, -1);
    }

    private static VirtualDisplay createVirtualDisplayViaVdm(
            Object vdDev, String osVdName, int width, int height, int dpi, Surface surface, int flags,
            int displayIdToMirror) throws Exception {
        Class<?> cfgBuilderCls = Class.forName("android.hardware.display.VirtualDisplayConfig$Builder");
        Constructor<?> ctor = cfgBuilderCls.getConstructor(String.class, int.class, int.class, int.class);
        Object builder = ctor.newInstance(osVdName, Integer.valueOf(width), Integer.valueOf(height), Integer.valueOf(dpi));
        cfgBuilderCls.getMethod("setSurface", Surface.class).invoke(builder, surface);
        cfgBuilderCls.getMethod("setFlags", int.class).invoke(builder, Integer.valueOf(flags));
        if (displayIdToMirror >= 0) {
            cfgBuilderCls.getMethod("setDisplayIdToMirror", int.class).invoke(builder, Integer.valueOf(displayIdToMirror));
        }
        Object cfg = cfgBuilderCls.getMethod("build").invoke(builder);

        Class<?> cfgCls = Class.forName("android.hardware.display.VirtualDisplayConfig");
        Class<?> execCls = Class.forName("java.util.concurrent.Executor");
        Class<?> cbCls = Class.forName("android.hardware.display.VirtualDisplay$Callback");
        Method createM = vdDev.getClass().getMethod("createVirtualDisplay", cfgCls, execCls, cbCls);
        return (VirtualDisplay) createM.invoke(vdDev, cfg, null, null);
    }

    private static VirtualDisplay createMirrorVirtualDisplayViaDm(
            Context fakeCtx, String osVdName, int width, int height, int dpi, Surface surface,
            int flags, int displayIdToMirror) throws Exception {
        Class<?> cfgBuilderCls = Class.forName("android.hardware.display.VirtualDisplayConfig$Builder");
        Constructor<?> ctor = cfgBuilderCls.getConstructor(String.class, int.class, int.class, int.class);
        Object builder = ctor.newInstance(osVdName, Integer.valueOf(width), Integer.valueOf(height), Integer.valueOf(dpi));
        cfgBuilderCls.getMethod("setSurface", Surface.class).invoke(builder, surface);
        cfgBuilderCls.getMethod("setFlags", int.class).invoke(builder, Integer.valueOf(flags));
        cfgBuilderCls.getMethod("setDisplayIdToMirror", int.class).invoke(builder, Integer.valueOf(displayIdToMirror));
        Object cfg = cfgBuilderCls.getMethod("build").invoke(builder);

        Constructor<DisplayManager> dmCtor = DisplayManager.class.getDeclaredConstructor(Context.class);
        dmCtor.setAccessible(true);
        DisplayManager dm = dmCtor.newInstance(fakeCtx);
        Class<?> cfgCls = Class.forName("android.hardware.display.VirtualDisplayConfig");
        Method createM = DisplayManager.class.getMethod("createVirtualDisplay", cfgCls);
        return (VirtualDisplay) createM.invoke(dm, cfg);
    }

    private static int queryDisplayGroupId(int displayId) {
        if (displayId <= 0) return 0;
        try {
            IBinder db = ServiceManager.getService("display");
            if (db == null) return 0;
            Class<?> idmStub = Class.forName("android.hardware.display.IDisplayManager$Stub");
            Object idm = idmStub.getMethod("asInterface", IBinder.class).invoke(null, db);
            if (idm == null) return 0;
            Object info = idm.getClass().getMethod("getDisplayInfo", int.class)
                    .invoke(idm, Integer.valueOf(displayId));
            return readIntField(info, "displayGroupId", 0);
        } catch (Throwable ignored) {
            return 0;
        }
    }

    private static int queryDisplayGroupIdWithRetry(int displayId) {
        int gid = queryDisplayGroupId(displayId);
        for (int i = 0; i < 5 && gid <= 0; i++) {
            try { Thread.sleep(10); } catch (InterruptedException ignored) {}
            gid = queryDisplayGroupId(displayId);
        }
        return gid;
    }

    private static Object getPowerManagerService() {
        try {
            IBinder pb = ServiceManager.getService("power");
            if (pb == null) return null;
            Class<?> stubCls = Class.forName("android.os.IPowerManager$Stub");
            return stubCls.getMethod("asInterface", IBinder.class).invoke(null, pb);
        } catch (Throwable ignored) {
            return null;
        }
    }

    /**
     * Wakes ONLY an independent PowerGroup (>= 1) for a VDM VirtualDisplay.
     * Caller MUST verify displayGroupId > 0 before calling so physical Display 0 (PowerGroup 0) is NEVER woken.
     */
    private static void wakeIndependentDisplayGroupQuietly(int displayId, int displayGroupId) {
        if (displayId <= 0 || displayGroupId <= 0) return;
        try {
            Object ipm = getPowerManagerService();
            if (ipm == null) return;
            Method m = ipm.getClass().getMethod("wakeUpWithDisplayId",
                    long.class, int.class, String.class, String.class, int.class);
            m.invoke(ipm, Long.valueOf(SystemClock.uptimeMillis()),
                    Integer.valueOf(POWER_WAKE_REASON_APPLICATION),
                    "vdhost:lockscreen_vd", CALLING_PKG, Integer.valueOf(displayId));
        } catch (Throwable ignored) {}
    }

    /**
     * Acquires a per-display SCREEN_BRIGHT_WAKE_LOCK scoped exclusively to displayId's PowerGroup (>= 1).
     * Uses a dedicated Binder token so kernel binder death auto-releases on crash / kill -9.
     * Caller MUST verify displayGroupId > 0 so Display 0 (PowerGroup 0) is NEVER kept awake.
     */
    private static IBinder acquireIndependentDisplayWakeLockQuietly(int displayId, int displayGroupId) {
        if (displayId <= 0 || displayGroupId <= 0) return null;
        try {
            Object ipm = getPowerManagerService();
            if (ipm == null) return null;
            Binder token = new Binder();
            Class<?> wsCls = Class.forName("android.os.WorkSource");
            Class<?> cbCls = Class.forName("android.os.IWakeLockCallback");
            Method acq = ipm.getClass().getMethod("acquireWakeLock",
                    IBinder.class, int.class, String.class, String.class, wsCls, String.class, int.class, cbCls);
            acq.invoke(ipm, token, Integer.valueOf(POWER_SCREEN_BRIGHT_WAKE_LOCK),
                    "vdhost:vd_" + displayId, CALLING_PKG, null, null, Integer.valueOf(displayId), null);
            return token;
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static void releaseDisplayWakeLockQuietly(IBinder token) {
        if (token == null) return;
        try {
            Object ipm = getPowerManagerService();
            if (ipm == null) return;
            ipm.getClass().getMethod("releaseWakeLock", IBinder.class, int.class)
                    .invoke(ipm, token, Integer.valueOf(0));
        } catch (Throwable ignored) {}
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

    private static String runVdCreate(int width, int height, int dpi, String rawName,
            boolean allowLockscreen, List<?> topInsetPackages) {
        if (width < VD_MIN_DIM || width > VD_MAX_DIM
                || height < VD_MIN_DIM || height > VD_MAX_DIM
                || dpi < VD_MIN_DPI || dpi > VD_MAX_DPI) {
            return errJson("invalid_vd_dimensions");
        }
        String name = (rawName == null || rawName.trim().isEmpty()) ? VD_DEFAULT_NAME : rawName.trim();
        if (name.length() > 48) {
            name = name.substring(0, 48);
        }

        Object vdmToCloseAfterReplace = null;
        VdEntry replacedEntry = null;
        StreamSession replacedStream = null;
        String earlyResp = null;
        int wakeExistingDisplayId = -1;
        int wakeExistingGroupId = 0;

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
                    if (existingByName.allowLockscreen && existingByName.usesVdm && existingByName.displayGroupId > 0) {
                        wakeExistingDisplayId = existingByName.displayId;
                        wakeExistingGroupId = existingByName.displayGroupId;
                    }
                    earlyResp = "{\"ok\":true,\"display_id\":" + existingByName.displayId
                            + ",\"name\":" + MiniJson.quote(existingByName.name)
                            + ",\"width\":" + existingByName.width
                            + ",\"height\":" + existingByName.height
                            + ",\"dpi\":" + existingByName.dpi
                            + ",\"allow_lockscreen\":" + existingByName.allowLockscreen
                            + ",\"display_group_id\":" + existingByName.displayGroupId
                            + ",\"vdm\":" + existingByName.usesVdm
                            + ",\"created\":false}";
                } else {
                    sVds.remove(Integer.valueOf(existingByName.displayId));
                    clearTrackedTasksForVd(existingByName.displayId);
                    existingByName.destroying = true;
                    replacedStream = existingByName.activeStream;
                    existingByName.activeStream = null;
                    replacedEntry = existingByName;
                    if (!allowLockscreen) {
                        vdmToCloseAfterReplace = popUnusedLockscreenVirtualDeviceLocked();
                    }
                }
            } else if (sVds.size() >= MAX_VIRTUAL_DISPLAYS) {
                return errJson("MAX_VIRTUAL_DISPLAYS_REACHED");
            }
        }

        if (earlyResp != null) {
            if (wakeExistingDisplayId > 0 && wakeExistingGroupId > 0) {
                wakeIndependentDisplayGroupQuietly(wakeExistingDisplayId, wakeExistingGroupId);
            }
            return earlyResp;
        }
        if (replacedStream != null) {
            replacedStream.stopAndJoin(1500L);
        }
        if (replacedEntry != null) {
            replacedEntry.closeQuietly();
        }
        closeVirtualDeviceQuietly(vdmToCloseAfterReplace);

        // Resolve/ensure idempotent CompanionDevice association outside VD_LOCK when lockscreen VD is requested
        int vdmAssocId = allowLockscreen ? ensureVdmAssociationId() : -1;

        synchronized (VD_LOCK) {
            if (sVds.size() >= MAX_VIRTUAL_DISPLAYS) {
                return errJson("MAX_VIRTUAL_DISPLAYS_REACHED");
            }

            ImageReader reader = null;
            VirtualDisplay vd = null;
            boolean usesVdm = false;
            int displayGroupId = 0;
            IBinder wakeLockToken = null;
            try {
                Context fakeCtx = getOrCreateFakeShellContextLocked();
                reader = createOffscreenReaderLocked(width, height);

                String osVdName = "vdhost_vd_" + name;

                if (allowLockscreen && vdmAssocId > 0) {
                    // Android 14-17 independent PowerGroup >= 1 path via VirtualDeviceManager (UID 2000)
                    for (int attempt = 0; attempt < 2 && vd == null; attempt++) {
                        try {
                            if (sLockscreenVirtualDevice == null) {
                                sLockscreenVirtualDevice = createLockscreenVirtualDevice(fakeCtx, vdmAssocId);
                            }
                            vd = createVirtualDisplayViaVdm(
                                    sLockscreenVirtualDevice, osVdName, width, height, dpi,
                                    reader.getSurface(), VD_FLAGS_LOCKSCREEN_VDM);
                            if (vd != null) {
                                usesVdm = true;
                            }
                        } catch (Throwable vdmErr) {
                            vd = null;
                            usesVdm = false;
                            Object unused = popUnusedLockscreenVirtualDeviceLocked();
                            if (unused == null) {
                                break; // Another live VDM VD still owns sLockscreenVirtualDevice; never close it
                            }
                            closeVirtualDeviceQuietly(unused);
                        }
                    }
                }

                if (vd == null) {
                    // ALWAYS_UNLOCKED is only safe on a verified independent VDM group.
                    if (allowLockscreen) {
                        throw new IllegalStateException("LOCKSCREEN_VD_ISOLATION_UNAVAILABLE");
                    }
                    int dmFlags = VD_FLAGS_LOCKSCREEN_OFF;
                    Constructor<DisplayManager> dmCtor = DisplayManager.class.getDeclaredConstructor(Context.class);
                    dmCtor.setAccessible(true);
                    DisplayManager dm = dmCtor.newInstance(fakeCtx);
                    vd = dm.createVirtualDisplay(osVdName, width, height, dpi, reader.getSurface(), dmFlags);
                }

                if (vd == null || vd.getDisplay() == null) {
                    try { reader.close(); } catch (Throwable ignored) {}
                    closeVirtualDeviceQuietly(popUnusedLockscreenVirtualDeviceLocked());
                    return errJson("create_virtual_display_returned_null");
                }
                Display disp = vd.getDisplay();
                int displayId = disp.getDisplayId();
                if (displayId <= 0) {
                    try { vd.release(); } catch (Throwable ignored) {}
                    try { reader.close(); } catch (Throwable ignored) {}
                    closeVirtualDeviceQuietly(popUnusedLockscreenVirtualDeviceLocked());
                    return errJson("invalid_virtual_display_id");
                }

                if (allowLockscreen && usesVdm) {
                    displayGroupId = queryDisplayGroupIdWithRetry(displayId);
                    // STRICT SAFETY GUARD: NEVER wake or wakelock DisplayGroup 0 (physical Display 0)!
                    if (displayGroupId <= 0) {
                        throw new IllegalStateException("LOCKSCREEN_VD_ISOLATION_UNAVAILABLE");
                    }
                    wakeIndependentDisplayGroupQuietly(displayId, displayGroupId);
                    wakeLockToken = acquireIndependentDisplayWakeLockQuietly(displayId, displayGroupId);
                }

                VdEntry entry = new VdEntry(
                        displayId, name, width, height, dpi, allowLockscreen,
                        usesVdm, displayGroupId, wakeLockToken, vd, reader, topInsetPackages);
                sVds.put(Integer.valueOf(displayId), entry);

                setDisplayImePolicyQuietly(displayId, 0);

                return "{\"ok\":true,\"display_id\":" + displayId
                        + ",\"name\":" + MiniJson.quote(name)
                        + ",\"width\":" + width
                        + ",\"height\":" + height
                        + ",\"dpi\":" + dpi
                        + ",\"allow_lockscreen\":" + allowLockscreen
                        + ",\"display_group_id\":" + displayGroupId
                        + ",\"vdm\":" + usesVdm
                        + ",\"created\":true}";
            } catch (Throwable t) {
                if (wakeLockToken != null) {
                    releaseDisplayWakeLockQuietly(wakeLockToken);
                }
                if (vd != null) {
                    try { vd.release(); } catch (Throwable ignored) {}
                }
                if (reader != null) {
                    try { reader.close(); } catch (Throwable ignored) {}
                }
                closeVirtualDeviceQuietly(popUnusedLockscreenVirtualDeviceLocked());
                Throwable cause = t.getCause() != null ? t.getCause() : t;
                return errJson("vd_create_failed: " + cause.getClass().getSimpleName() + ": " + cause.getMessage());
            }
        }
    }

    private static boolean cancelDrag(int id) {
        synchronized (INPUT_LOCK) {
            return !sTouchDownTimeMs.containsKey(Integer.valueOf(id))
                    || injectTouchInternal(id, MotionEvent.ACTION_CANCEL, 0f, 0f);
        }
    }

    private static String runVdSyncTop(int id) {
        final String changed = "{\"ok\":true,\"changed\":true}";
        synchronized (VD_LOCK) {
            VdEntry e = sVds.get(id);
            if (id <= 0 || e == null || e.closed || e.destroying) return errJson("stale_display");
            TaskInset old = e.topInset;
            boolean applied = false;
            try {
                Object atm = getActivityTaskManagerService();
                TaskInset next = sTaskStackListener == null ? null
                        : TaskInset.topTarget(atm, id, e.topInsetPackages);
                if (!e.needsTopUpdate(next)) return "{\"ok\":true,\"changed\":false}";
                if (!cancelDrag(id)) return errJson("cancel_failed");
                if (next != null && next.sameTask(old)) next = old;
                else if (old != null) e.removeTopInset();
                if (next == null) return changed;
                next.applyTop(e.width, 1);
                applied = true;
                e.topInset = next;
                e.topWidth = e.width;
                // A task can leave the display while Android applies the transaction.
                boolean valid = false;
                try {
                    valid = next.sameTask(TaskInset.topTarget(atm, id, e.topInsetPackages));
                } finally {
                    if (!valid) {
                        scheduleTopCheck();
                        e.removeTopInset();
                    }
                }
                return changed;
            } catch (Exception unavailable) {
                return applied || old != e.topInset ? changed : errJson("insets_unavailable");
            }
        }
    }

    private static String runVdInset(int id, long token, int w, int h, int bottom, String pkg,
            boolean detachedOnly) {
        if (id <= 0 || token <= 0 || bottom < 0) return errJson("invalid_viewport");
        final String unchanged = "{\"ok\":true,\"changed\":false}";
        final String changed = "{\"ok\":true,\"changed\":true}";
        synchronized (VD_LOCK) {
            VdEntry e = sVds.get(Integer.valueOf(id));
            if (e == null || e.closed || e.destroying) return errJson("stale_surface");
            TaskInset old = e.inset;
            try {
                if (bottom == 0) {
                    // A delayed death callback must not clear a replacement
                    // source, even when the new task reused the same Surface.
                    if (old == null || old.attachment != token || (detachedOnly && !e.insetDetached)) {
                        return unchanged;
                    }
                    if (!cancelDrag(id)) return errJson("cancel_failed");
                    e.removeInset();
                    return changed;
                }
                if (detachedOnly || sTaskStackListener == null || e.currentAttachToken != token
                        || w != e.width || h != e.height || bottom > h - VD_MIN_DIM
                        || e.attachedSurface == null || !e.attachedSurface.isValid()) {
                    return errJson("stale_surface");
                }
                Object atm = getActivityTaskManagerService();
                TaskInset next = TaskInset.target(atm, id, pkg, token, bottom);
                if (next == null) return errJson("stale_task");
                boolean update = next.sameTask(old) && old.attachment == token && !e.insetDetached;
                if (update && old.bottom == bottom) return unchanged;
                if (!cancelDrag(id)) return errJson("cancel_failed");
                if (update) next = old.withBottom(bottom);
                else if (old != null) e.removeInset();
                next.apply(w, h);
                e.inset = next;
                e.insetDetached = false;
                // Android can move tasks independently of VD_LOCK. Remove
                // only this source if the task migrated during the transaction.
                boolean valid = false;
                try {
                    valid = next.sameTask(TaskInset.target(atm, id, pkg, token, bottom));
                } finally {
                    if (!valid) e.detachInsetLocked();
                }
                return changed;
            } catch (Exception unavailable) {
                // If an earlier source already changed, retire the coordinates.
                return old != e.inset ? changed : errJson("insets_unavailable");
            }
        }
    }

    // Called only on the daemon's command FIFO. Surface callbacks can replace
    // an attachment while a resize waits behind input, including a switch to PiP.
    @SuppressWarnings("deprecation")
    private static String runVdResize(int id, long token, int w, int h) {
        if (id <= 0 || token <= 0 || w < VD_MIN_DIM || w > VD_MAX_WIDTH
                || h < VD_MIN_DIM || h > VD_MAX_DIM || ((w | h) & 1) != 0) {
            return errJson("invalid_viewport");
        }
        VirtualDisplay vd;
        synchronized (VD_LOCK) {
            VdEntry entry = sVds.get(Integer.valueOf(id));
            if (entry == null || entry.closed || entry.destroying || entry.currentAttachToken != token
                    || entry.attachedSurface == null || !entry.attachedSurface.isValid()) {
                return errJson("stale_surface");
            }
            if (entry.width == w && entry.height == h) return "{\"ok\":true}";
            if (!cancelDrag(id)) return errJson("cancel_failed");
            try { entry.removeInset(); }
            catch (Exception unavailable) { return errJson("insets_unavailable"); }
            vd = entry.vd;
            vd.resize(w, h, entry.dpi);
            entry.width = w;
            entry.height = h;
            if (entry.topInset != null) scheduleTopCheck();
            if (entry.activeStream != null && !entry.activeStream.stopRequested) {
                entry.activeStream.targetWidth = w;
                entry.activeStream.targetHeight = h;
                entry.activeStream.pendingReconfig = true;
            }
        }
        // DisplayManager publishes the new logical size asynchronously. Wait
        // outside VD_LOCK so SurfaceFlinger can finish a pending attachment.
        // Once resize succeeded the daemon must always retire old coordinates.
        try {
            Display display = vd.getDisplay();
            android.util.DisplayMetrics metrics = new android.util.DisplayMetrics();
            for (int i = 0; i < 20; i++) {
                display.getRealMetrics(metrics);
                if (metrics.widthPixels == w && metrics.heightPixels == h) break;
                Thread.sleep(10);
            }
        } catch (Exception ignored) {}
        return "{\"ok\":true}";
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

    private static int removeTasksOnVdBeforeRelease(int vdDisplayId) {
        if (vdDisplayId <= 0) return 0;
        int removedCount = 0;
        List<Integer> taskIds = getRootTaskIdsOnDisplay(vdDisplayId);
        for (int i = 0; i < taskIds.size(); i++) {
            int tid = taskIds.get(i).intValue();
            if (removeTaskById(tid)) {
                removedCount++;
            }
        }
        return removedCount;
    }

    private static String runVdDestroy(int displayId, boolean all, boolean removeTask) {
        List<VdEntry> targets = new ArrayList<VdEntry>();
        List<StreamSession> streamsToStop = new ArrayList<StreamSession>();
        boolean singleRequest = false;

        synchronized (VD_LOCK) {
            if (all) {
                for (VdEntry e : sVds.values()) {
                    e.destroying = true;
                    sDestroyingVds.add(Integer.valueOf(e.displayId));
                    if (e.activeStream != null) {
                        streamsToStop.add(e.activeStream);
                        e.activeStream = null;
                    }
                    targets.add(e);
                }
                sVds.clear();
                synchronized (INPUT_LOCK) {
                    sTouchDownTimeMs.clear();
                }
            } else if (displayId > 0) {
                singleRequest = true;
                VdEntry removed = sVds.remove(Integer.valueOf(displayId));
                synchronized (INPUT_LOCK) {
                    sTouchDownTimeMs.remove(Integer.valueOf(displayId));
                }
                if (removed != null) {
                    removed.destroying = true;
                    sDestroyingVds.add(Integer.valueOf(removed.displayId));
                    if (removed.activeStream != null) {
                        streamsToStop.add(removed.activeStream);
                        removed.activeStream = null;
                    }
                    targets.add(removed);
                }
            } else if (sVds.isEmpty()) {
                return "{\"ok\":true,\"destroyed\":false,\"destroyed_count\":0,\"destroyed_ids\":[],\"removed_tasks\":0}";
            } else if (sVds.size() == 1) {
                singleRequest = true;
                VdEntry only = sVds.values().iterator().next();
                sVds.remove(Integer.valueOf(only.displayId));
                synchronized (INPUT_LOCK) {
                    sTouchDownTimeMs.remove(Integer.valueOf(only.displayId));
                }
                only.destroying = true;
                sDestroyingVds.add(Integer.valueOf(only.displayId));
                if (only.activeStream != null) {
                    streamsToStop.add(only.activeStream);
                    only.activeStream = null;
                }
                targets.add(only);
                displayId = only.displayId;
            } else {
                return errJson("multiple_vds_specify_display_id_or_all");
            }
        }

        int removedTasks = 0;
        StringBuilder ids = new StringBuilder("[");
        try {
            // Stop & join any active MediaCodec streams BEFORE releasing VDs or closing sLockscreenVirtualDevice
            for (int i = 0; i < streamsToStop.size(); i++) {
                streamsToStop.get(i).stopAndJoin(1500L);
            }

            for (int i = 0; i < targets.size(); i++) {
                VdEntry e = targets.get(i);
                if (i > 0) ids.append(',');
                ids.append(e.displayId);
                clearTrackedTasksForVd(e.displayId);
                if (removeTask) {
                    removedTasks += removeTasksOnVdBeforeRelease(e.displayId);
                }
                e.closeQuietly();
            }
        } finally {
            for (int i = 0; i < targets.size(); i++) {
                sDestroyingVds.remove(Integer.valueOf(targets.get(i).displayId));
            }
        }
        ids.append(']');

        Object unusedVdm;
        synchronized (VD_LOCK) {
            unusedVdm = popUnusedLockscreenVirtualDeviceLocked();
        }
        closeVirtualDeviceQuietly(unusedVdm);

        int count = targets.size();
        if (singleRequest) {
            return "{\"ok\":true,\"destroyed\":" + (count > 0)
                    + ",\"display_id\":" + displayId
                    + ",\"destroyed_count\":" + count
                    + ",\"destroyed_ids\":" + ids
                    + ",\"removed_tasks\":" + removedTasks + "}";
        }
        return "{\"ok\":true,\"destroyed\":" + (count > 0)
                + ",\"destroyed_count\":" + count
                + ",\"destroyed_ids\":" + ids
                + ",\"removed_tasks\":" + removedTasks + "}";
    }

    // ------------------------------------------------------------------
    // Phase 4B: Hardware MediaCodec Binary UDS Video Stream (PMV1)
    // ------------------------------------------------------------------

    private static int alignEvenDim(int dim) {
        int clamped = Math.max(VD_MIN_DIM, Math.min(VD_MAX_DIM, dim));
        return Math.max(VD_MIN_DIM, clamped & ~1);
    }

    private static byte[] parseHexToken32(String hex) {
        if (hex == null || hex.length() != 64) return null;
        byte[] out = new byte[32];
        for (int i = 0; i < 32; i++) {
            int hi = Character.digit(hex.charAt(i * 2), 16);
            int lo = Character.digit(hex.charAt(i * 2 + 1), 16);
            if (hi < 0 || lo < 0) return null;
            out[i] = (byte) ((hi << 4) | lo);
        }
        return out;
    }

    private static String runVdStreamStart(int displayId, String rawCodec, int rawBitrate, int rawFps, String tokenHex) {
        if (displayId <= 0) {
            return errJson("invalid_display_id");
        }
        String codecStr = (rawCodec == null || rawCodec.trim().isEmpty()) ? "h264" : rawCodec.trim().toLowerCase();
        final String mime;
        final int codecId;
        if ("h264".equals(codecStr)) {
            mime = "video/avc";
            codecId = STREAM_CODEC_H264;
        } else if ("hevc".equals(codecStr)) {
            mime = "video/hevc";
            codecId = STREAM_CODEC_HEVC;
        } else {
            return errJson("unsupported_codec");
        }
        byte[] expectedToken = parseHexToken32(tokenHex);
        if (expectedToken == null) {
            return errJson("invalid_stream_token");
        }
        int bitrate = Math.max(STREAM_MIN_BITRATE, Math.min(STREAM_MAX_BITRATE, rawBitrate));
        int fps = Math.max(STREAM_MIN_FPS, Math.min(STREAM_MAX_FPS, rawFps));

        // Stop any prior stream on this VD cleanly before binding a new session
        StreamSession prior = null;
        synchronized (VD_LOCK) {
            VdEntry entry = sVds.get(Integer.valueOf(displayId));
            if (entry == null || entry.closed || entry.destroying) {
                return errJson("no_active_virtual_display");
            }
            if (entry.activeStream != null) {
                prior = entry.activeStream;
                entry.activeStream = null;
            }
        }
        if (prior != null) {
            prior.stopAndJoin(1500L);
        }

        // Bind Linux abstract-namespace Unix socket synchronously BEFORE returning socket_path
        // (no filesystem sock_file -> permitted under u:r:shell:s0 SELinux & auto-cleaned on kill -9)
        long seq = sStreamSeq.getAndIncrement();
        String abstractName = "pmcp_stream_" + Process.myPid() + "_" + seq;
        String socketPath = "@" + abstractName;
        LocalServerSocket serverSock = null;
        try {
            serverSock = new LocalServerSocket(abstractName);
        } catch (Throwable t) {
            closeQuietly(serverSock);
            return errJson("stream_socket_bind_failed: " + t.getClass().getSimpleName() + ": " + t.getMessage());
        }

        StreamSession session;
        int initW;
        int initH;
        synchronized (VD_LOCK) {
            VdEntry entry = sVds.get(Integer.valueOf(displayId));
            if (entry == null || entry.closed || entry.destroying) {
                closeQuietly(serverSock);
                return errJson("no_active_virtual_display");
            }
            if (entry.activeStream != null) {
                // Another concurrent vd-stream-start raced; abort cleanly
                closeQuietly(serverSock);
                return errJson("stream_start_race");
            }
            initW = alignEvenDim(entry.width);
            initH = alignEvenDim(entry.height);
            session = new StreamSession(
                    entry, codecStr, mime, codecId, bitrate, fps,
                    initW, initH, expectedToken, serverSock);
            entry.activeStream = session;
        }

        session.startThreads();
        return "{\"ok\":true,\"socket_path\":" + MiniJson.quote(socketPath)
                + ",\"codec\":" + MiniJson.quote(codecStr)
                + ",\"width\":" + initW
                + ",\"height\":" + initH + "}";
    }

    private static String runVdStreamStop(int displayId) {
        if (displayId <= 0) {
            return errJson("invalid_display_id");
        }
        StreamSession session = null;
        synchronized (VD_LOCK) {
            VdEntry entry = sVds.get(Integer.valueOf(displayId));
            if (entry != null && entry.activeStream != null) {
                session = entry.activeStream;
                entry.activeStream = null;
            }
        }
        if (session != null) {
            session.stopAndJoin(1500L);
        }
        return "{\"ok\":true,\"stopped\":" + (session != null) + ",\"display_id\":" + displayId + "}";
    }

    private static String runVdStreamSync(int displayId) {
        if (displayId <= 0) {
            return errJson("invalid_display_id");
        }
        StreamSession session;
        synchronized (VD_LOCK) {
            VdEntry entry = sVds.get(Integer.valueOf(displayId));
            session = (entry != null && !entry.closed && !entry.destroying) ? entry.activeStream : null;
        }
        if (session == null || session.stopRequested) {
            return errJson("no_active_stream");
        }
        boolean ok = session.requestSyncFrame();
        return ok ? ("{\"ok\":true,\"display_id\":" + displayId + "}")
                  : errJson("stream_sync_failed");
    }

    private static void closeQuietly(java.io.Closeable c) {
        if (c != null) {
            try { c.close(); } catch (Throwable ignored) {}
        }
    }

    private static void putU16BE(byte[] b, int off, int v) {
        b[off]     = (byte) ((v >>> 8) & 0xFF);
        b[off + 1] = (byte) (v & 0xFF);
    }

    private static void putU32BE(byte[] b, int off, int v) {
        b[off]     = (byte) ((v >>> 24) & 0xFF);
        b[off + 1] = (byte) ((v >>> 16) & 0xFF);
        b[off + 2] = (byte) ((v >>> 8) & 0xFF);
        b[off + 3] = (byte) (v & 0xFF);
    }

    private static void putU64BE(byte[] b, int off, long v) {
        b[off]     = (byte) ((v >>> 56) & 0xFF);
        b[off + 1] = (byte) ((v >>> 48) & 0xFF);
        b[off + 2] = (byte) ((v >>> 40) & 0xFF);
        b[off + 3] = (byte) ((v >>> 32) & 0xFF);
        b[off + 4] = (byte) ((v >>> 24) & 0xFF);
        b[off + 5] = (byte) ((v >>> 16) & 0xFF);
        b[off + 6] = (byte) ((v >>> 8) & 0xFF);
        b[off + 7] = (byte) (v & 0xFF);
    }

    private static final class StreamSession {
        final VdEntry entry;
        final String codecStr;
        final String mime;
        final int codecId;
        final int bitrate;
        final int fps;
        final byte[] expectedToken;

        final Object acceptLock = new Object();
        final Object codecParamLock = new Object();

        volatile boolean stopRequested = false;
        volatile boolean accepted = false;
        volatile boolean usingMirror = false;
        volatile boolean attachedDirectlyToVd = false;
        volatile boolean needMirrorUpgrade = false;
        volatile boolean pendingReconfig = false;
        volatile int targetWidth;
        volatile int targetHeight;

        volatile LocalServerSocket serverSock;
        volatile LocalSocket clientSock;
        volatile MediaCodec currentCodec = null;
        volatile Surface encoderSurface = null;

        private VirtualDisplay mirrorVd = null;
        private IBinder mirrorWakeLock = null;
        private Thread workerThread = null;
        private Thread watchdogThread = null;

        StreamSession(VdEntry entry, String codecStr, String mime, int codecId, int bitrate, int fps,
                      int initW, int initH, byte[] expectedToken, LocalServerSocket serverSock) {
            this.entry = entry;
            this.codecStr = codecStr;
            this.mime = mime;
            this.codecId = codecId;
            this.bitrate = bitrate;
            this.fps = fps;
            this.targetWidth = initW;
            this.targetHeight = initH;
            this.expectedToken = expectedToken;
            this.serverSock = serverSock;
        }

        void startThreads() {
            Thread w = new Thread(new Runnable() {
                @Override
                public void run() {
                    runLoop();
                }
            }, "VdStream-" + entry.displayId);
            w.setDaemon(true);
            workerThread = w;

            Thread wd = new Thread(new Runnable() {
                @Override
                public void run() {
                    synchronized (acceptLock) {
                        if (!accepted && !stopRequested) {
                            try {
                                acceptLock.wait(STREAM_ACCEPT_TIMEOUT_MS);
                            } catch (InterruptedException ignored) {}
                        }
                        if (!accepted && !stopRequested) {
                            stopRequested = true;
                            closeServerSockets();
                        }
                    }
                }
            }, "VdStreamAcceptWd-" + entry.displayId);
            wd.setDaemon(true);
            watchdogThread = wd;

            w.start();
            wd.start();
        }

        void requestStop() {
            stopRequested = true;
            synchronized (acceptLock) {
                acceptLock.notifyAll();
            }
            closeServerSockets();
            LocalSocket cs = clientSock;
            clientSock = null;
            closeQuietly(cs);
        }

        void stopAndJoin(long timeoutMs) {
            requestStop();
            Thread t = workerThread;
            if (t != null && t != Thread.currentThread()) {
                try {
                    t.join(timeoutMs);
                } catch (InterruptedException ignored) {}
            }
        }

        boolean requestSyncFrame() {
            synchronized (codecParamLock) {
                MediaCodec c = currentCodec;
                if (c == null || stopRequested) return false;
                try {
                    Bundle b = new Bundle();
                    b.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0);
                    c.setParameters(b);
                    return true;
                } catch (Throwable ignored) {
                    return false;
                }
            }
        }

        private void closeServerSockets() {
            LocalServerSocket ss = serverSock;
            serverSock = null;
            closeQuietly(ss);
        }

        private boolean readExact(InputStream is, byte[] dst) throws IOException {
            int off = 0;
            while (off < dst.length) {
                int n = is.read(dst, off, dst.length - off);
                if (n < 0) return false;
                off += n;
            }
            return true;
        }

        private static final class StartedCodec {
            final MediaCodec codec;
            final Surface surface;
            final boolean fullColorRange;
            StartedCodec(MediaCodec codec, Surface surface, boolean fullColorRange) {
                this.codec = codec;
                this.surface = surface;
                this.fullColorRange = fullColorRange;
            }
        }

        private MediaFormat buildFormat(int w, int h, boolean withFullRange, boolean withVendorHints) {
            MediaFormat f = MediaFormat.createVideoFormat(mime, w, h);
            f.setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
            f.setInteger(MediaFormat.KEY_BIT_RATE, bitrate);
            f.setInteger(MediaFormat.KEY_FRAME_RATE, fps);
            f.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2);
            f.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000L);
            f.setInteger(MediaFormat.KEY_PRIORITY, 0);
            if (withFullRange) {
                f.setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_FULL);
            }
            if (withVendorHints) {
                f.setInteger(MediaFormat.KEY_LATENCY, 1);
                f.setInteger("prepend-sps-pps-to-idr-frames", 1);
            }
            return f;
        }

        private StartedCodec startCodec(int w, int h) throws Exception {
            boolean[][] attempts = new boolean[][] {
                    { true, true },
                    { true, false },
                    { false, false },
            };
            Throwable lastErr = null;
            for (int i = 0; i < attempts.length; i++) {
                boolean reqFull = attempts[i][0];
                boolean reqHints = attempts[i][1];
                MediaCodec c = null;
                Surface s = null;
                try {
                    c = MediaCodec.createEncoderByType(mime);
                    MediaFormat fmt = buildFormat(w, h, reqFull, reqHints);
                    c.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
                    s = c.createInputSurface();
                    c.start();
                    boolean actualFull = reqFull;
                    try {
                        MediaFormat outFmt = c.getOutputFormat();
                        if (outFmt != null && outFmt.containsKey(MediaFormat.KEY_COLOR_RANGE)) {
                            actualFull = (outFmt.getInteger(MediaFormat.KEY_COLOR_RANGE) == MediaFormat.COLOR_RANGE_FULL);
                        }
                    } catch (Throwable ignored) {}
                    return new StartedCodec(c, s, actualFull);
                } catch (Throwable t) {
                    lastErr = t;
                    if (c != null) {
                        try { c.stop(); } catch (Throwable ignored) {}
                        try { c.release(); } catch (Throwable ignored) {}
                    }
                    if (s != null) {
                        try { s.release(); } catch (Throwable ignored) {}
                    }
                }
            }
            throw (lastErr instanceof Exception) ? (Exception) lastErr : new RuntimeException(lastErr);
        }

        private void releaseMirrorQuietly() {
            IBinder wl = mirrorWakeLock;
            mirrorWakeLock = null;
            if (wl != null) {
                releaseDisplayWakeLockQuietly(wl);
            }
            VirtualDisplay mvd = mirrorVd;
            mirrorVd = null;
            if (mvd != null) {
                try { mvd.release(); } catch (Throwable ignored) {}
            }
        }

        private void releaseCodecAndSurfaceQuietly() {
            MediaCodec c;
            synchronized (codecParamLock) {
                c = currentCodec;
                currentCodec = null;
            }
            if (c != null) {
                try { c.stop(); } catch (Throwable ignored) {}
                try { c.release(); } catch (Throwable ignored) {}
            }
            Surface s = encoderSurface;
            encoderSurface = null;
            if (s != null) {
                try { s.release(); } catch (Throwable ignored) {}
            }
        }

        private boolean attachEncoderSurface(Surface surf, int w, int h, boolean forceMirror) throws Exception {
            boolean shouldMirror;
            boolean usesVdm;
            int dpi;
            Object vdmDev;
            Context fakeCtx;
            ImageReader oldReaderToClose = null;

            synchronized (VD_LOCK) {
                if (stopRequested || entry.closed || entry.destroying || entry.activeStream != this) {
                    return false;
                }
                shouldMirror = forceMirror || (entry.attachedSurface != null);
                usesVdm = entry.usesVdm;
                dpi = entry.dpi;
                vdmDev = sLockscreenVirtualDevice;
                fakeCtx = getOrCreateFakeShellContextLocked();
                if (!shouldMirror) {
                    // Direct zero-copy GPU surface attachment to primary VD (zero extra mirror display)
                    entry.vd.setSurface(surf);
                    oldReaderToClose = entry.reader;
                    entry.reader = null;
                    usingMirror = false;
                    attachedDirectlyToVd = true;
                } else {
                    usingMirror = true;
                    attachedDirectlyToVd = false;
                }
                if (w == targetWidth && h == targetHeight) {
                    pendingReconfig = false;
                    if (shouldMirror || entry.attachedSurface == null) {
                        needMirrorUpgrade = false;
                    }
                }
            }

            if (oldReaderToClose != null) {
                try { oldReaderToClose.close(); } catch (Throwable ignored) {}
            }

            if (!shouldMirror) {
                return true;
            }

            // Simultaneous Phone Bubble/PiP + Desktop: create on-demand mirror VirtualDisplay
            String mName = "vdhost_mirror_" + entry.displayId;
            VirtualDisplay mvd;
            if (usesVdm && vdmDev != null) {
                mvd = createVirtualDisplayViaVdm(
                        vdmDev, mName, w, h, dpi, surf, VD_FLAGS_MIRROR_VDM, entry.displayId);
            } else {
                mvd = createMirrorVirtualDisplayViaDm(
                        fakeCtx, mName, w, h, dpi, surf, VD_FLAGS_MIRROR_DM, entry.displayId);
            }
            if (mvd == null || mvd.getDisplay() == null) {
                if (mvd != null) {
                    try { mvd.release(); } catch (Throwable ignored) {}
                }
                return false;
            }
            int mirrorDisplayId = mvd.getDisplay().getDisplayId();
            IBinder mWl = null;
            if (usesVdm && mirrorDisplayId > 0) {
                int mGid = queryDisplayGroupIdWithRetry(mirrorDisplayId);
                if (mGid > 0) {
                    wakeIndependentDisplayGroupQuietly(mirrorDisplayId, mGid);
                    mWl = acquireIndependentDisplayWakeLockQuietly(mirrorDisplayId, mGid);
                }
            }
            if (stopRequested || entry.closed || entry.destroying) {
                if (mWl != null) releaseDisplayWakeLockQuietly(mWl);
                try { mvd.release(); } catch (Throwable ignored) {}
                return false;
            }
            mirrorVd = mvd;
            mirrorWakeLock = mWl;
            return true;
        }

        private void runLoop() {
            BufferedOutputStream bos = null;
            try {
                LocalServerSocket ss = serverSock;
                if (ss == null || stopRequested) return;
                LocalSocket client = ss.accept();
                synchronized (acceptLock) {
                    accepted = true;
                    acceptLock.notifyAll();
                }
                // Single-accept: immediately close listening abstract socket
                closeServerSockets();

                if (stopRequested || client == null) {
                    closeQuietly(client);
                    return;
                }
                clientSock = client;

                // Authenticate peer UID (root=0 or shell=2000) via SO_PEERCRED
                Credentials cred = client.getPeerCredentials();
                int peerUid = (cred != null) ? cred.getUid() : -1;
                if (peerUid != 0 && peerUid != 2000) {
                    return;
                }

                // Read 32-byte raw token within 3s and verify constant-time equality
                client.setSoTimeout(STREAM_TOKEN_READ_TIMEOUT_MS);
                byte[] recvToken = new byte[32];
                if (!readExact(client.getInputStream(), recvToken)) {
                    return;
                }
                if (!MessageDigest.isEqual(recvToken, expectedToken)) {
                    return;
                }
                client.setSoTimeout(0);

                bos = new BufferedOutputStream(client.getOutputStream(), 65536);

                // Start initial encoder at current even-aligned VD size
                int curW = targetWidth;
                int curH = targetHeight;
                needMirrorUpgrade = false;
                pendingReconfig = false;

                StartedCodec sc = startCodec(curW, curH);
                synchronized (codecParamLock) {
                    currentCodec = sc.codec;
                }
                encoderSurface = sc.surface;
                if (!attachEncoderSurface(sc.surface, curW, curH, false)) {
                    return;
                }

                // Write 16-byte PMV1 Stream Header:
                //   "PMV1" (4) | codec_id (u8) | flags (u8: 0x01=full range) | reserved (u16=0) | width (u32) | height (u32)
                byte[] streamHdr = new byte[16];
                System.arraycopy(PMV1_MAGIC, 0, streamHdr, 0, 4);
                streamHdr[4] = (byte) (codecId & 0xFF);
                streamHdr[5] = (byte) (sc.fullColorRange ? STREAM_HDR_FLAG_FULL_RANGE : 0);
                putU16BE(streamHdr, 6, 0);
                putU32BE(streamHdr, 8, curW);
                putU32BE(streamHdr, 12, curH);
                bos.write(streamHdr);
                bos.flush();

                MediaCodec.BufferInfo bi = new MediaCodec.BufferInfo();
                byte[] pktHdr = new byte[20];
                byte[] pktBuf = new byte[65536];

                while (!stopRequested && !entry.closed && !entry.destroying) {
                    // Handle Bubble/PiP surface upgrade or dynamic VD resize cleanly
                    if (needMirrorUpgrade || pendingReconfig) {
                        needMirrorUpgrade = false;
                        pendingReconfig = false;

                        int newW = targetWidth;
                        int newH = targetHeight;
                        boolean dimChanged = (newW != curW || newH != curH);
                        boolean bubbleCurrentlyAttached;
                        synchronized (VD_LOCK) {
                            bubbleCurrentlyAttached = (entry.attachedSurface != null);
                        }
                        boolean forceMirror = bubbleCurrentlyAttached || usingMirror;

                        if (dimChanged) {
                            curW = newW;
                            curH = newH;
                            byte[] dimPayload = new byte[8];
                            putU32BE(dimPayload, 0, curW);
                            putU32BE(dimPayload, 4, curH);
                            putU64BE(pktHdr, 0, 0L);
                            putU32BE(pktHdr, 8, STREAM_PKT_FLAG_DIMENSION_CHANGE);
                            putU32BE(pktHdr, 12, curW);
                            putU32BE(pktHdr, 16, 8);
                            bos.write(pktHdr);
                            bos.write(dimPayload);
                            bos.flush();
                        }

                        // Tear down old mirror VD + codec cleanly before starting fresh surface/codec
                        releaseMirrorQuietly();
                        releaseCodecAndSurfaceQuietly();

                        StartedCodec nextSc = startCodec(curW, curH);
                        synchronized (codecParamLock) {
                            currentCodec = nextSc.codec;
                        }
                        encoderSurface = nextSc.surface;
                        if (!attachEncoderSurface(nextSc.surface, curW, curH, forceMirror)) {
                            break;
                        }
                        continue;
                    }

                    MediaCodec activeCodec = currentCodec;
                    if (activeCodec == null) break;

                    int idx;
                    try {
                        idx = activeCodec.dequeueOutputBuffer(bi, 15_000L);
                    } catch (IllegalStateException ise) {
                        break;
                    }
                    if (idx < 0) {
                        continue;
                    }

                    int sz = bi.size;
                    long ptsUs = bi.presentationTimeUs;
                    int cFlags = bi.flags;
                    boolean validPkt = (sz > 0 && sz <= STREAM_MAX_PAYLOAD_BYTES);
                    if (validPkt) {
                        if (pktBuf.length < sz) {
                            pktBuf = new byte[Math.min(STREAM_MAX_PAYLOAD_BYTES, Math.max(sz, pktBuf.length * 2))];
                        }
                        ByteBuffer ob = activeCodec.getOutputBuffer(idx);
                        if (ob != null) {
                            ob.position(bi.offset);
                            ob.limit(bi.offset + sz);
                            ob.get(pktBuf, 0, sz);
                        } else {
                            validPkt = false;
                        }
                    }
                    activeCodec.releaseOutputBuffer(idx, false);

                    if (!validPkt) continue;

                    int pmvFlags = 0;
                    if ((cFlags & MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0) {
                        pmvFlags |= STREAM_PKT_FLAG_CONFIG;
                    }
                    if ((cFlags & MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0) {
                        pmvFlags |= STREAM_PKT_FLAG_KEYFRAME;
                    }

                    putU64BE(pktHdr, 0, ptsUs);
                    putU32BE(pktHdr, 8, pmvFlags);
                    putU32BE(pktHdr, 12, curW);
                    putU32BE(pktHdr, 16, sz);
                    bos.write(pktHdr);
                    bos.write(pktBuf, 0, sz);
                    bos.flush();
                }
            } catch (Throwable ignored) {
                // Client EOF / broken pipe / socket close on stop / accept timeout
            } finally {
                stopRequested = true;
                synchronized (acceptLock) {
                    acceptLock.notifyAll();
                }
                closeServerSockets();
                closeQuietly(bos);
                LocalSocket cs = clientSock;
                clientSock = null;
                closeQuietly(cs);

                // Restore offscreen ImageReader BEFORE releasing encoderSurface if we owned entry.vd directly
                ImageReader oldReaderToClose = null;
                synchronized (VD_LOCK) {
                    if (entry.activeStream == this) {
                        entry.activeStream = null;
                    }
                    if (attachedDirectlyToVd && entry.activeStream == null
                            && !entry.closed && !entry.destroying && entry.attachedSurface == null) {
                        try {
                            ImageReader newReader = createOffscreenReaderLocked(entry.width, entry.height);
                            entry.vd.setSurface(newReader.getSurface());
                            oldReaderToClose = entry.reader;
                            entry.reader = newReader;
                            attachedDirectlyToVd = false;
                        } catch (Throwable ignored) {}
                    }
                }
                if (oldReaderToClose != null) {
                    try { oldReaderToClose.close(); } catch (Throwable ignored) {}
                }

                releaseMirrorQuietly();
                releaseCodecAndSurfaceQuietly();
            }
        }
    }

    // ------------------------------------------------------------------
    // VirtualDisplay screenshot capture (Android 16 and 17)
    // ------------------------------------------------------------------

    private static final class ScreenCaptureOutcome {
        final Bitmap bitmap;
        final boolean secure;
        ScreenCaptureOutcome(Bitmap bitmap, boolean secure) {
            this.bitmap = bitmap;
            this.secure = secure;
        }
    }

    /**
     * Capture a specific display through IWindowManager on SDK 36 and 37.
     * Works seamlessly even while a SurfaceView is attached to the VirtualDisplay, and reports
     * containsSecureLayers() so FLAG_SECURE windows fail closed!
     */
    private static ScreenCaptureOutcome captureDisplayViaWindowManager(int displayId) {
        try {
            IBinder wb = ServiceManager.getService("window");
            if (wb == null) return null;
            IWindowManager wm = IWindowManager.Stub.asInterface(wb);
            if (wm == null) return null;

            // Resolve the API before submitting the one capture. Never switch
            // methods after a secure, failed or inconclusive capture.
            Class<?> capture;
            try {
                capture = Class.forName("android.window.ScreenCaptureInternal");
            } catch (ClassNotFoundException sdk36) {
                capture = Class.forName("android.window.ScreenCapture");
            }
            String prefix = capture.getName();
            Class<?> argsCls = Class.forName(prefix + "$CaptureArgs");
            Class<?> builderCls = Class.forName(prefix + "$CaptureArgs$Builder");
            Class<?> listenerCls = Class.forName(prefix + "$ScreenCaptureListener");

            Object builder = builderCls.getDeclaredConstructor().newInstance();
            Object args = builderCls.getMethod("build").invoke(builder);
            Method factory = capture.getMethod("createSyncCaptureListener");
            Object syncListener = factory.invoke(null);

            Method capMethod = IWindowManager.class.getMethod("captureDisplay", int.class, argsCls, listenerCls);
            capMethod.invoke(wm, Integer.valueOf(displayId), args, syncListener);

            Object shb = factory.getReturnType().getMethod("getBuffer").invoke(syncListener);
            if (shb == null) return null;

            Bitmap hwBmp = null;
            try {
                if (!CaptureGuard.safe(shb)) return new ScreenCaptureOutcome(null, true);
                hwBmp = (Bitmap) shb.getClass().getMethod("asBitmap").invoke(shb);
                if (hwBmp == null) return null;
                Bitmap swBmp = hwBmp.copy(Bitmap.Config.ARGB_8888, false);
                return swBmp != null ? new ScreenCaptureOutcome(swBmp, false) : null;
            } finally {
                if (hwBmp != null) {
                    try { hwBmp.recycle(); } catch (Throwable ignored) {}
                }
                closeHardwareBufferQuietly(shb);
            }
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static void closeHardwareBufferQuietly(Object shb) {
        try {
            Object hb = shb.getClass().getMethod("getHardwareBuffer").invoke(shb);
            if (hb instanceof AutoCloseable) {
                ((AutoCloseable) hb).close();
            }
        } catch (Throwable ignored) {}
    }

    private static String hashBitmap(Bitmap bmp) throws Exception {
        int bytes = bmp.getWidth() * bmp.getHeight() * 4;
        ByteBuffer bb = ByteBuffer.allocate(bytes);
        bmp.copyPixelsToBuffer(bb);
        return sha256Hex(bb.array());
    }

    private static String runVdGrab(int requestedDisplayId, String format,
                                    int quality, int maxWidth, String ifNoneMatchHash) {
        long t0 = System.nanoTime();
        VdEntry entry;
        synchronized (VD_LOCK) {
            if (requestedDisplayId > 0) {
                entry = sVds.get(Integer.valueOf(requestedDisplayId));
            } else {
                entry = sVds.isEmpty() ? null : sVds.values().iterator().next();
            }
        }
        if (entry == null || entry.closed) {
            return errJson("no_active_virtual_display");
        }
        int displayId = entry.displayId;
        boolean wantJpeg = "jpeg".equalsIgnoreCase(format)
                || (format == null && (quality > 0 || maxWidth > 0));

        Bitmap targetBmp = null;
        try {
            // IWindowManager works with an attached SurfaceView and reports secure layers.
            ScreenCaptureOutcome cap = captureDisplayViaWindowManager(displayId);
            if (cap != null) {
                if (cap.secure) {
                    return "{\"ok\":false,\"display_id\":" + displayId
                            + ",\"secure\":true,\"error\":\"FLAG_SECURE\"}";
                }
                if (cap.bitmap != null) {
                    targetBmp = cap.bitmap;
                }
            }

            // An unavailable or unverified capture must never return an older frame.
            if (targetBmp == null) {
                return errJson("secure_layer_check_unavailable");
            }
            String frameHash = hashBitmap(targetBmp);

            int srcW = targetBmp.getWidth();
            int srcH = targetBmp.getHeight();
            if (ifNoneMatchHash != null && !ifNoneMatchHash.isEmpty() && ifNoneMatchHash.equals(frameHash)) {
                long ms = (System.nanoTime() - t0) / 1_000_000L;
                return "{\"ok\":true,\"display_id\":" + displayId
                        + ",\"unchanged\":true"
                        + ",\"frame_hash\":" + MiniJson.quote(frameHash)
                        + ",\"width\":" + srcW
                        + ",\"height\":" + srcH
                        + ",\"ms\":" + ms + "}";
            }

            Bitmap encodeBmp = targetBmp;
            boolean scaledOwned = false;
            int outW = srcW;
            int outH = srcH;
            byte[] encodedBytes;
            try {
                if (wantJpeg && maxWidth > 0 && srcW > maxWidth) {
                    outW = Math.max(64, maxWidth);
                    outH = Math.max(64, Math.round(srcH * (outW / (float) srcW)));
                    encodeBmp = Bitmap.createScaledBitmap(targetBmp, outW, outH, true);
                    scaledOwned = (encodeBmp != targetBmp);
                }
                ByteArrayOutputStream bos = new ByteArrayOutputStream(wantJpeg ? 32768 : 65536);
                if (wantJpeg) {
                    int q = quality > 0 ? Math.max(30, Math.min(95, quality)) : 68;
                    if (!encodeBmp.compress(Bitmap.CompressFormat.JPEG, q, bos)) {
                        return errJson("jpeg_compress_failed");
                    }
                } else {
                    if (!encodeBmp.compress(Bitmap.CompressFormat.PNG, 100, bos)) {
                        return errJson("png_compress_failed");
                    }
                }
                encodedBytes = bos.toByteArray();
            } finally {
                if (scaledOwned && encodeBmp != null && !encodeBmp.isRecycled()) {
                    encodeBmp.recycle();
                }
            }

            long ms = (System.nanoTime() - t0) / 1_000_000L;
            String b64 = Base64.encodeToString(encodedBytes, Base64.NO_WRAP);
            String field = wantJpeg ? "jpeg_base64" : "png_base64";
            return "{\"ok\":true,\"display_id\":" + displayId
                    + ",\"unchanged\":false"
                    + ",\"frame_hash\":" + MiniJson.quote(frameHash)
                    + ",\"width\":" + outW
                    + ",\"height\":" + outH
                    + ",\"" + field + "\":" + MiniJson.quote(b64)
                    + ",\"ms\":" + ms + "}";
        } catch (Throwable t) {
            return errJson("vd_grab_failed: " + t.getClass().getSimpleName() + ": " + t.getMessage());
        } finally {
            if (targetBmp != null && !targetBmp.isRecycled()) {
                targetBmp.recycle();
            }
        }
    }

    // ------------------------------------------------------------------
    // Multi-Display UiAutomation Tree Dump (display 0 fast path + display >0)
    // ------------------------------------------------------------------

    private static String runFastDump(HandlerThread ht, boolean compressed, int displayId) {
        if (displayId < 0) {
            return errJson("invalid_display_id");
        }
        synchronized (UIA_LOCK) {
            if (!compressed) closeEditorLocked();
            return runFastDumpLocked(ht, compressed, displayId);
        }
    }

    private static void refreshAutomation(UiAutomation ua) {
        try {
            if (ua.clearCache()) return;
        } catch (NoSuchMethodError unavailable) {}
        // Older Android versions invalidate the cache on setServiceInfo.
        ua.setServiceInfo(ua.getServiceInfo());
    }

    private static AccessibilityNodeInfo applicationRoot(UiAutomation ua, int displayId, boolean forInput) {
        if (displayId == 0 && !forInput) return ua.getRootInActiveWindow();
        SparseArray<List<AccessibilityWindowInfo>> all = ua.getWindowsOnAllDisplays();
        return EditorTarget.appRoot(all == null ? null : all.get(displayId), displayId, forInput);
    }

    private static AccessibilityNodeInfo awaitApplicationRoot(UiAutomation ua, int displayId,
                                                               boolean forInput) throws InterruptedException {
        for (int r = 0; r < 15; r++) {
            if (r > 0) Thread.sleep(15);
            AccessibilityNodeInfo root = applicationRoot(ua, displayId, forInput);
            if (root != null) return root;
        }
        return null;
    }

    // Android's compressed tree can contain only layout wrappers, even
    // when a real editor is visible. Keep the original display and window.
    private static AccessibilityNodeInfo expandSameWindow(UiAutomation ua, AccessibilityNodeInfo before,
                                                           int displayId, boolean forInput) throws InterruptedException {
        AccessibilityServiceInfo info = ua.getServiceInfo();
        if (info == null) return null;
        info.flags |= AccessibilityServiceInfo.FLAG_INCLUDE_NOT_IMPORTANT_VIEWS;
        ua.setServiceInfo(info);
        refreshAutomation(ua);
        AccessibilityNodeInfo after = awaitApplicationRoot(ua, displayId, forInput);
        return EditorTarget.sameRoot(before, after) ? after : null;
    }

    private static String runFastDumpLocked(HandlerThread ht, boolean compressed, int displayId) {
        long t0 = System.nanoTime();
        // A readonly observation between the two Act calls must not reset the
        // editor window IDs. Leave the active editor's service flags untouched.
        boolean borrowed = sEdit != null;
        UiAutomation ua = borrowed ? sEdit.ua : new UiAutomation(ht.getLooper(), new UiAutomationConnection());
        long tConn = 0, tDump = 0, tDisc = 0;
        StringBuilder nodesJson = new StringBuilder(8192);
        int[] count = new int[] { 0, 0 }; // visited, visible and useful
        boolean truncated = false;
        String rootPkg = "";
        String err = null;
        try {
            if (borrowed) refreshAutomation(ua);
            else ua.connect();
            AccessibilityServiceInfo info = borrowed ? null : ua.getServiceInfo();
            if (info != null) {
                // Selectors and stale-target checks need the same view IDs as agent-edit.
                info.flags |= 0x10; // FLAG_REPORT_VIEW_IDS
                if (compressed) {
                    info.flags &= ~AccessibilityServiceInfo.FLAG_INCLUDE_NOT_IMPORTANT_VIEWS;
                } else {
                    info.flags |= AccessibilityServiceInfo.FLAG_INCLUDE_NOT_IMPORTANT_VIEWS;
                }
                if (displayId > 0) {
                    info.flags |= AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS;
                }
                ua.setServiceInfo(info);
            }
            tConn = (System.nanoTime() - t0) / 1_000_000L;
            long d0 = System.nanoTime();
            nodesJson.append('[');

            AccessibilityNodeInfo root = awaitApplicationRoot(ua, displayId, false);
            if (root != null) {
                CharSequence p = root.getPackageName();
                rootPkg = p != null ? p.toString() : "";
                if (!rootPkg.isEmpty()) {
                    truncated = serializeRec(root, nodesJson, count, 0, -1, rootPkg);
                    if (compressed && !borrowed && !truncated && count[1] == 0) {
                        AccessibilityNodeInfo expanded = expandSameWindow(ua, root, displayId, false);
                        if (expanded == null) return errJson("SNAPSHOT_FOREGROUND_CHANGED");
                        nodesJson.setLength(1);
                        count[0] = 0;
                        compressed = false;
                        truncated = serializeRec(expanded, nodesJson, count, 0, -1, rootPkg);
                    }
                }
            }

            nodesJson.append(']');
            tDump = (System.nanoTime() - d0) / 1_000_000L;
        } catch (Throwable t) {
            err = t.getClass().getSimpleName() + ": " + t.getMessage();
        } finally {
            long x0 = System.nanoTime();
            if (!borrowed) {
                try { ua.disconnect(); } catch (Throwable ignored) {}
                try { ua.destroy(); } catch (Throwable ignored) {}
            }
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
           .append(",\"truncated\":").append(truncated)
           .append(",\"node_count\":").append(count[0])
           .append(",\"nodes\":").append(nodesJson)
           .append('}');
        return out.toString();
    }

    // Report partial traversal even when the omitted children would have
    // disappeared during pruning. They could contain a second matching node.
    private static boolean serializeRec(AccessibilityNodeInfo n, StringBuilder sb, int[] count,
                                        int depth, int parentIdx, String rootPkg) {
        int myIdx = count[0];
        if (myIdx > 0) sb.append(',');
        count[0]++;
        Rect r = new Rect();
        n.getBoundsInScreen(r);
        boolean visible = n.isVisibleToUser() && r.right > r.left && r.bottom > r.top;
        boolean expose = visible && !EditorTarget.isPassword(n);
        String text = expose ? cs(n.getText()) : null;
        String description = expose ? cs(n.getContentDescription()) : null;
        if (visible && (n.isEditable() || n.isClickable() || n.isScrollable()
                || (text != null && !text.isEmpty()) || (description != null && !description.isEmpty()))) count[1]++;
        sb.append("{\"c\":").append(MiniJson.quote(cs(n.getClassName())))
          .append(",\"t\":").append(MiniJson.quote(text))
          .append(",\"d\":").append(MiniJson.quote(description))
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
        boolean truncated = false;
        int cc = n.getChildCount();
        for (int i = 0; i < cc; i++) {
            if (count[0] >= MAX_NODES || depth >= MAX_DEPTH) return true;
            AccessibilityNodeInfo child = n.getChild(i);
            if (child == null || child.getWindowId() != n.getWindowId()
                    || !rootPkg.equals(cs(child.getPackageName()))) {
                truncated = true;
                continue;
            }
            truncated |= serializeRec(child, sb, count, depth + 1, myIdx, rootPkg);
        }
        return truncated;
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

    private static String runClipGet(boolean includeSensitive) {
        synchronized (CLIP_LOCK) {
            return runClipGetLocked(includeSensitive);
        }
    }

    private static String runClipGetLocked(boolean includeSensitive) {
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
            if (!sensitive || includeSensitive) {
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
        synchronized (CLIP_LOCK) {
            return runClipSetLocked(text, sensitive);
        }
    }

    private static String runClipSetLocked(String text, boolean sensitive) {
        IClipboard cb = IClipboard.Stub.asInterface(ServiceManager.getService("clipboard"));
        if (cb == null) return errJson("no_clipboard_service");
        try {
            ClipData clip = ClipData.newPlainText("vdhost", text);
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

    private static String runClipClear() {
        synchronized (CLIP_LOCK) {
            return runClipClearLocked();
        }
    }

    private static String runClipClearLocked() {
        IClipboard cb = IClipboard.Stub.asInterface(ServiceManager.getService("clipboard"));
        if (cb == null) return errJson("no_clipboard_service");
        try {
            cb.clearPrimaryClip(CALLING_PKG, null, 0, 0);
            return "{\"ok\":true,\"uid\":" + Process.myUid() + "}";
        } catch (Throwable t) {
            return errJson(t.getClass().getSimpleName() + ": " + t.getMessage());
        }
    }

    private static String runClipPaste(String text, int displayId) {
        synchronized (CLIP_LOCK) {
            return runClipPasteLocked(text, displayId);
        }
    }

    private static String runClipPasteLocked(String text, int displayId) {
        if (displayId < 0) {
            return errJson("invalid_display_id");
        }
        if (isDeviceKeyguardLocked()) {
            if (displayId == 0) {
                return "{\"ok\":false,\"uid\":" + Process.myUid()
                        + ",\"display_id\":0,\"restored\":false,\"error\":\"DEVICE_LOCKED\"}";
            }
            boolean allowLock;
            synchronized (VD_LOCK) {
                VdEntry e = sVds.get(Integer.valueOf(displayId));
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
            ClipData clip = ClipData.newPlainText("vdhost-paste", text);
            ensureSensitiveFlag(clip);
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

    private static String sha256Hex(byte[] data) throws Exception {
        MessageDigest md = MessageDigest.getInstance("SHA-256");
        byte[] d = md.digest(data);
        char[] hex = "0123456789abcdef".toCharArray();
        char[] out = new char[d.length * 2];
        for (int i = 0; i < d.length; i++) {
            int v = d[i] & 0xFF;
            out[i * 2] = hex[v >>> 4];
            out[i * 2 + 1] = hex[v & 0x0F];
        }
        return new String(out);
    }

    private static String cs(CharSequence c) { return c == null ? null : c.toString(); }

    private static String errJson(String msg) {
        return "{\"ok\":false,\"uid\":" + Process.myUid() + ",\"error\":" + MiniJson.quote(msg) + "}";
    }
}
