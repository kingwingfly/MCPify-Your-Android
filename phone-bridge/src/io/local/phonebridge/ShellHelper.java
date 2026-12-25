package io.local.phonebridge;

import android.accessibilityservice.AccessibilityServiceInfo;
import android.app.UiAutomation;
import android.app.UiAutomationConnection;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.IClipboard;
import android.graphics.Rect;
import android.os.HandlerThread;
import android.os.IBinder;
import android.os.Looper;
import android.os.PersistableBundle;
import android.os.Process;
import android.os.ServiceManager;
import android.util.Base64;
import android.view.IWindowManager;
import android.view.accessibility.AccessibilityNodeInfo;

import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;
import java.util.Map;

/**
 * Bundled in phone-bridge's base.apk classes.dex (eliminating /data/local/tmp/*.dex).
 * Invoked by phone-mcpd as UID 2000 (u:r:shell:s0) via:
 *   CLASSPATH=<base.apk> app_process64 /system/bin io.local.phonebridge.ShellHelper worker
 *
 * Incorporates all verified Android 17 (SDK 37) Spike 3 invariants:
 * - Looper.prepareMainLooper() mandatory before UiAutomation.connect()
 * - Public 2-arg new UiAutomation(looper, new UiAutomationConnection())
 * - 15ms poll on getRootInActiveWindow() (resolves at #r1), immediate disconnect()+destroy() in finally
 * - SDK 37 4-arg IClipboard with EXTRA_IS_SENSITIVE & lockscreen detection
 */
public final class ShellHelper {
    private static final String CALLING_PKG = "com.android.shell";
    private static final int MAX_NODES = 2000;
    private static final int MAX_DEPTH = 48;

    private ShellHelper() {}

    public static void main(String[] args) throws Exception {
        Looper.prepareMainLooper();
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
                    return runFastDump(ht, compressed);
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
                    return runClipPaste(text);
                }
                return errJson("unknown_cmd");
            }

            if ("dump".equals(line) || line.startsWith("dump ")) {
                return runFastDump(ht, line.contains("--compressed"));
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
                return runClipPaste(text);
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

    private static String runFastDump(HandlerThread ht, boolean compressed) {
        long t0 = System.nanoTime();
        UiAutomation ua = new UiAutomation(ht.getLooper(), new UiAutomationConnection());
        long tConn = 0, tDump = 0, tDisc = 0;
        StringBuilder nodesJson = new StringBuilder(8192);
        int[] count = new int[] { 0 };
        String rootPkg = "";
        String err = null;
        try {
            ua.connect();
            if (compressed) {
                AccessibilityServiceInfo info = ua.getServiceInfo();
                if (info != null) {
                    info.flags &= ~AccessibilityServiceInfo.FLAG_INCLUDE_NOT_IMPORTANT_VIEWS;
                    ua.setServiceInfo(info);
                }
            }
            tConn = (System.nanoTime() - t0) / 1_000_000L;
            long d0 = System.nanoTime();
            AccessibilityNodeInfo root = null;
            for (int r = 0; r < 15; r++) {
                root = ua.getRootInActiveWindow();
                if (root != null) break;
                Thread.sleep(15);
            }
            nodesJson.append('[');
            if (root != null) {
                CharSequence p = root.getPackageName();
                rootPkg = p != null ? p.toString() : "";
                serializeRec(root, nodesJson, count, 0, -1);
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
            return "{\"ok\":false,\"uid\":" + Process.myUid() + ",\"total_ms\":" + totalMs + ",\"error\":" + MiniJson.quote(err) + "}";
        }
        StringBuilder out = new StringBuilder(nodesJson.length() + 256);
        out.append("{\"ok\":true,\"uid\":").append(Process.myUid())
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

    private static String runClipPaste(String text) {
        if (isDeviceKeyguardLocked()) {
            return "{\"ok\":false,\"uid\":" + Process.myUid() + ",\"restored\":false,\"error\":\"DEVICE_LOCKED\"}";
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
            java.lang.Process p = new ProcessBuilder("/system/bin/input", "keyevent", "279").start();
            int rc = p.waitFor();
            // Settle delay so foreground EditText (WeChat/QQ/Browser) finishes reading clipboard before restore/clear
            Thread.sleep(120);
            restoreClipboard(cb, hadOrig, orig, origSensitive);
            restored = true;
            if (rc != 0) {
                return "{\"ok\":false,\"uid\":" + Process.myUid()
                        + ",\"had_orig\":" + hadOrig
                        + ",\"orig_sensitive\":" + origSensitive
                        + ",\"restored\":true,\"error\":\"input_keyevent_rc_" + rc + "\"}";
            }
            return "{\"ok\":true,\"uid\":" + Process.myUid()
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
