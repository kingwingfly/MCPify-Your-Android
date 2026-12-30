package io.local.prisminputprobe;

import android.content.Context;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.ImageReader;
import android.os.Looper;
import android.view.IWindowManager;
import java.lang.reflect.Field;
import java.lang.reflect.Method;

/** Shell-only control in the disposable API 36 guest. Never manages a live Prism display. */
public final class FocusDisplayProbe {
    private static final int OWN_FOCUS = 0x4000;
    private static final int STEAL_TOP_FOCUS_DISABLED = 0x10000;

    public interface Check {
        void run(int displayId, Class<?> helper) throws Exception;
    }

    public static void main(String[] args) throws Exception {
        if (args.length != 1 || !("keep-top".equals(args[0]) || "allow-top".equals(args[0]))) {
            throw new IllegalArgumentException();
        }
        withDisplay(720, 1280, 300, "allow-top".equals(args[0]), (id, helper) -> {
            System.out.println("ready=" + id);
            System.out.flush();
            System.in.read();
        });
        System.exit(0);
    }

    public static void withDisplay(int width, int height, int dpi, boolean allowTop, Check check)
            throws Exception {
        Method get = Class.forName("android.os.SystemProperties").getMethod("get", String.class);
        if (!"1".equals(get.invoke(null, "ro.boot.qemu")) || android.os.Process.myUid() != 2000
                || !"36".equals(get.invoke(null, "ro.build.version.sdk"))) throw new IllegalArgumentException();
        Looper.prepareMainLooper();
        Class<?> helper = Class.forName("io.local.vdhost.ShellHelper");
        Field defaults = helper.getDeclaredField("VD_FLAGS_LOCKSCREEN_OFF");
        defaults.setAccessible(true);
        int flags = defaults.getInt(null);
        if ((flags & (OWN_FOCUS | STEAL_TOP_FOCUS_DISABLED)) != (OWN_FOCUS | STEAL_TOP_FOCUS_DISABLED)
                || (flags & (0x1 | 0x4 | 0x1000)) != 0) throw new IllegalStateException();
        if (allowTop) flags &= ~STEAL_TOP_FOCUS_DISABLED;

        // Use the same shell context, surface drain and local IME policy in both cases.
        Method context = helper.getDeclaredMethod("getOrCreateFakeShellContextLocked");
        Method reader = helper.getDeclaredMethod("createOffscreenReaderLocked", int.class, int.class);
        context.setAccessible(true);
        reader.setAccessible(true);
        DisplayManager manager = new DisplayManager((Context) context.invoke(null));
        try (ImageReader sink = (ImageReader) reader.invoke(null, width, height)) {
            VirtualDisplay vd = manager.createVirtualDisplay("prism_focus_test", width, height, dpi, sink.getSurface(), flags);
            if (vd == null) throw new IllegalStateException("Control display unavailable");
            try {
                int id = vd.getDisplay().getDisplayId();
                if (id <= 0) throw new IllegalStateException();
                IWindowManager wm = IWindowManager.Stub.asInterface(android.os.ServiceManager.getService("window"));
                IWindowManager.class.getMethod("setDisplayImePolicy", int.class, int.class).invoke(wm, id, 0);
                check.run(id, helper);
            } finally {
                vd.release();
            }
        }
    }
}
