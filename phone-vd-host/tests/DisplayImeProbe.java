package io.local.prisminputprobe;

import android.os.IBinder;
import android.os.ServiceManager;
import android.view.IWindowManager;

/** The Prism display is read-only. Only an AOSP simulated display can serve as the control. */
public final class DisplayImeProbe {
    public static void main(String[] args) throws Exception {
        int display = Integer.parseInt(args[0]);
        Object guest = Class.forName("android.os.SystemProperties").getMethod("get", String.class)
                .invoke(null, "ro.boot.qemu");
        if (display <= 0 || android.os.Process.myUid() != 2000 || !"1".equals(guest)) {
            throw new IllegalArgumentException();
        }
        IWindowManager window = IWindowManager.Stub.asInterface(ServiceManager.getService("window"));
        if (args.length == 2) {
            Object manager = Class.forName("android.hardware.display.IDisplayManager$Stub")
                    .getMethod("asInterface", IBinder.class).invoke(null, ServiceManager.getService("display"));
            Object info = Class.forName("android.hardware.display.IDisplayManager")
                    .getMethod("getDisplayInfo", int.class).invoke(manager, display);
            String id = (String) info.getClass().getField("uniqueId").get(info);
            if (!id.startsWith("overlay:") || !("0".equals(args[1]) || "1".equals(args[1]))) {
                throw new IllegalArgumentException();
            }
            IWindowManager.class.getMethod("setDisplayImePolicy", int.class, int.class)
                    .invoke(window, display, Integer.parseInt(args[1]));
        }
        Object policy = IWindowManager.class.getMethod("getDisplayImePolicy", int.class).invoke(window, display);
        System.out.println("policy=" + policy);
    }
}
