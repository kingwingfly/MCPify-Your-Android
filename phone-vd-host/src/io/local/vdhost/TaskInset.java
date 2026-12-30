package io.local.vdhost;

import android.content.ComponentName;
import android.graphics.Rect;
import android.os.Binder;
import android.os.IBinder;
import android.view.WindowInsets;

import java.lang.reflect.Method;
import java.util.Arrays;
import java.util.List;

/**
 * A local obstruction on one Android task. This object lives only in
 * the trusted helper. Its Binder owns the source, never a global system bar.
 */
final class TaskInset {
    final int taskId;
    final String pkg;
    final long attachment;
    final int bottom;
    private final Object token;
    private final Binder owner;

    private TaskInset(int taskId, String pkg, Object token, long attachment, int bottom, Binder owner) {
        this.taskId = taskId;
        this.pkg = pkg;
        this.token = token;
        this.attachment = attachment;
        this.bottom = bottom;
        this.owner = owner;
    }

    static TaskInset target(Object atm, int display, String pkg, long attachment, int bottom)
            throws ReflectiveOperationException {
        if (pkg == null || pkg.isEmpty()) return null;
        TaskInset task = visible(atm, display, attachment, bottom);
        return task != null && pkg.equals(task.pkg) ? task : null;
    }

    static TaskInset topTarget(Object atm, int display, List<?> packages)
            throws ReflectiveOperationException {
        if (packages == null || packages.isEmpty()) return null;
        TaskInset task = visible(atm, display, 0, 0);
        return task != null && packages.contains(task.pkg) ? task : null;
    }

    private static TaskInset visible(Object atm, int display, long attachment, int bottom)
            throws ReflectiveOperationException {
        if (atm == null || display <= 0) return null;
        List<?> roots = (List<?>) atm.getClass().getMethod("getAllRootTaskInfosOnDisplay", int.class)
                .invoke(atm, display);
        TaskInset result = null;
        for (Object task : roots) {
            Class<?> cls = task.getClass();
            if (cls.getField("displayId").getInt(task) != display) return null;
            if (!cls.getField("visible").getBoolean(task)) continue;
            ComponentName top = (ComponentName) cls.getField("topActivity").get(task);
            int id = cls.getField("taskId").getInt(task);
            Object token = cls.getField("token").get(task);
            if (result != null || top == null || top.getPackageName() == null || top.getPackageName().isEmpty()
                    || id <= 0 || token == null) return null;
            result = new TaskInset(id, top.getPackageName(), token, attachment, bottom, new Binder());
        }
        return result;
    }

    boolean sameTask(TaskInset other) {
        return other != null && taskId == other.taskId && pkg.equals(other.pkg)
                && token.equals(other.token);
    }

    // Updating an existing source by the same ID lets Android apply a change
    // of keyboard height without an intermediate frame at full height.
    TaskInset withBottom(int value) {
        return new TaskInset(taskId, pkg, token, attachment, value, owner);
    }

    void apply(int width, int height) throws ReflectiveOperationException {
        Rect frame = new Rect();
        frame.top = height - bottom;
        frame.right = width;
        frame.bottom = height;
        // The IME lives on the phone. Use a visible, task-local bottom bar.
        transact(WindowInsets.Type.navigationBars(), frame);
    }

    void remove() throws ReflectiveOperationException {
        transact(WindowInsets.Type.navigationBars(), null);
    }

    void applyTop(int width, int pixels) throws ReflectiveOperationException {
        Rect frame = new Rect();
        frame.right = width;
        frame.bottom = pixels;
        transact(WindowInsets.Type.statusBars(), frame);
    }

    void removeTop() throws ReflectiveOperationException {
        transact(WindowInsets.Type.statusBars(), null);
    }

    private void transact(int type, Rect frame) throws ReflectiveOperationException {
        Class<?> container = Class.forName("android.window.WindowContainerToken");
        Class<?> txn = Class.forName("android.window.WindowContainerTransaction");
        Class<?> organizer = Class.forName("android.window.WindowOrganizer");
        Object change = txn.getConstructor().newInstance();
        if (frame == null) {
            txn.getMethod("removeInsetsSource", container, IBinder.class, int.class, int.class)
                    .invoke(change, token, owner, 0, type);
        } else {
            // Android 15 added bounding rects and 16 added flags. Select a
            // signature before invoking anything. Never retry a transaction.
            Class<?>[] params = {container, IBinder.class, int.class, int.class,
                    Rect.class, Rect[].class, int.class};
            Object[] args = {token, owner, 0, type, frame, null, 0};
            Method add = null;
            for (int n = params.length; n >= 5 && add == null; --n) {
                try { add = txn.getMethod("addInsetsSource", Arrays.copyOf(params, n)); }
                catch (NoSuchMethodException ignored) {}
            }
            if (add == null) throw new NoSuchMethodException("addInsetsSource");
            add.invoke(change, Arrays.copyOf(args, add.getParameterCount()));
        }
        organizer.getMethod("applyTransaction", txn).invoke(organizer.getConstructor().newInstance(), change);
    }
}
