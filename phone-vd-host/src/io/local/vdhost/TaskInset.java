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
 * A local bottom obstruction on one Android task. This object lives only in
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
        if (atm == null || display <= 0 || pkg == null || pkg.isEmpty()) return null;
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
            if (result != null || top == null || !pkg.equals(top.getPackageName())
                    || id <= 0 || token == null) return null;
            result = new TaskInset(id, pkg, token, attachment, bottom, new Binder());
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
        transact(frame);
    }

    void remove() throws ReflectiveOperationException {
        transact(null);
    }

    private void transact(Rect frame) throws ReflectiveOperationException {
        Class<?> container = Class.forName("android.window.WindowContainerToken");
        Class<?> txn = Class.forName("android.window.WindowContainerTransaction");
        Class<?> organizer = Class.forName("android.window.WindowOrganizer");
        Object change = txn.getConstructor().newInstance();
        // The IME lives on the phone. An IME source on the private display
        // defaults to invisible. Use a visible, task-local bottom bar instead.
        int type = WindowInsets.Type.navigationBars();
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
