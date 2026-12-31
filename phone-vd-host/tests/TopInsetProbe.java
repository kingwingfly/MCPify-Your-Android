package io.local.vdhost;

import android.content.Context;
import android.graphics.Bitmap;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.ImageReader;
import android.os.Looper;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.util.Collections;

/** One shell-owned control display in the disposable API 36 guest. No target argument. */
public final class TopInsetProbe {
    private static final int WIDTH = 992, HEIGHT = 1748;
    private static final int OWN_FOCUS = 0x4000, STEAL_TOP_FOCUS_DISABLED = 0x10000;
    private static final String PACKAGE = "io.local.prismtouchprobe";

    public static void main(String[] args) throws Exception {
        if (args.length != 0) throw new IllegalArgumentException();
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
        Method context = helper.getDeclaredMethod("getOrCreateFakeShellContextLocked");
        Method reader = helper.getDeclaredMethod("createOffscreenReaderLocked", int.class, int.class);
        context.setAccessible(true);
        reader.setAccessible(true);
        DisplayManager manager = new DisplayManager((Context) context.invoke(null));
        try (ImageReader sink = (ImageReader) reader.invoke(null, WIDTH, HEIGHT)) {
            VirtualDisplay vd = manager.createVirtualDisplay("prism_inset_test", WIDTH, HEIGHT, 420, sink.getSurface(), flags);
            if (vd == null) throw new IllegalStateException("Inset test display unavailable");
            try {
                int id = vd.getDisplay().getDisplayId();
                if (id <= 0) throw new IllegalStateException();
                run(id, helper);
            } finally {
                vd.release();
            }
        }
        System.exit(0);
    }

    private static void run(int display, Class<?> helper) throws Exception {
        Method service = helper.getDeclaredMethod("getActivityTaskManagerService");
        Method capture = helper.getDeclaredMethod("captureDisplayViaWindowManager", int.class);
        service.setAccessible(true);
        capture.setAccessible(true);
        Object atm = service.invoke(null);
        System.out.println("ready=" + display);
        System.out.flush();
        TaskInset task = null;
        TaskInset lower = null;
        int installed = 0;
        try {
            // Change one source at a time. The lower source uses the same
            // TaskInset implementation as the Bubble's keyboard occlusion.
            for (int[] pair : new int[][] {
                    {0, 0}, {1, 0}, {1, 566}, {1, 0}, {0, 0}
            }) {
                int top = pair[0], bottom = pair[1];
                if (System.in.read() != 'n') return;
                TaskInset current = TaskInset.topTarget(atm, display, Collections.singletonList(PACKAGE));
                if (TaskInset.topTarget(atm, display, Collections.singletonList(PACKAGE + ".other")) != null
                        || TaskInset.topTarget(atm, display, Collections.singletonList("io.local")) != null
                        || TaskInset.topTarget(atm, display, Collections.emptyList()) != null
                        || TaskInset.topTarget(atm, 0, Collections.singletonList(PACKAGE)) != null) {
                    throw new IllegalStateException("Unexpected top inset target");
                }
                if (current == null || (task != null && !task.sameTask(current))) {
                    throw new IllegalStateException("Control task changed");
                }
                if (task == null) task = current;
                if (top != installed) {
                    if (top == 0) task.removeTop();
                    else task.applyTop(WIDTH, top);
                    installed = top;
                }
                if (bottom != 0) {
                    lower = TaskInset.target(atm, display, PACKAGE, 1, bottom);
                    if (!task.sameTask(lower)) throw new IllegalStateException("IME target changed");
                    lower.apply(WIDTH, HEIGHT);
                } else if (lower != null) {
                    lower.remove();
                    lower = null;
                }
                System.out.println("top=" + top + " bottom=" + bottom);
                System.out.flush();
                if (System.in.read() != 'f') return;
                if (!task.sameTask(TaskInset.target(atm, display, PACKAGE, 0, 0))) {
                    throw new IllegalStateException("Control left the display");
                }
                Object frame = capture.invoke(null, display);
                if (frame == null || (Boolean) field(frame, "secure")) {
                    throw new IllegalStateException("No verified frame");
                }
                Bitmap bitmap = (Bitmap) field(frame, "bitmap");
                try {
                    if (!task.sameTask(TaskInset.target(atm, display, PACKAGE, 0, 0))) {
                        throw new IllegalStateException("Lost test window");
                    }
                    report(bitmap);
                } finally {
                    bitmap.recycle();
                }
            }
            System.in.read(); // Keep the final layout alive until the last touch is checked.
        } finally {
            try {
                if (lower != null) lower.remove();
            } finally {
                if (installed != 0) task.removeTop();
            }
        }
    }

    private static Object field(Object object, String name) throws Exception {
        Field value = object.getClass().getDeclaredField(name);
        value.setAccessible(true);
        return value.get(object);
    }

    // Only target centers leave the guest. Never emit pixels or window contents.
    private static void report(Bitmap bitmap) {
        if (bitmap.getWidth() != WIDTH || bitmap.getHeight() != HEIGHT) throw new IllegalStateException();
        int[] pixels = new int[WIDTH * HEIGHT];
        bitmap.getPixels(pixels, 0, WIDTH, 0, 0, WIDTH, HEIGHT);
        StringBuilder line = new StringBuilder("points");
        for (int color : new int[] {0xffff00ff, 0xff00ffff, 0xff00ff00, 0xffffff00}) {
            int left = WIDTH, right = -1, first = HEIGHT, last = -1;
            for (int i = 0; i < pixels.length; ++i) {
                if (pixels[i] != color) continue;
                left = Math.min(left, i % WIDTH);
                right = Math.max(right, i % WIDTH);
                first = Math.min(first, i / WIDTH);
                last = Math.max(last, i / WIDTH);
            }
            if (left > right || first > last) throw new IllegalStateException("Missing test target");
            line.append(' ').append((left + right + 1) / 2).append(' ').append((first + last + 1) / 2);
        }
        System.out.println(line);
        System.out.flush();
    }
}
