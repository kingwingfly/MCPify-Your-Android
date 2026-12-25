package android.app;
import android.accessibilityservice.AccessibilityServiceInfo;
import android.os.Looper;
import android.view.accessibility.AccessibilityNodeInfo;
public final class UiAutomation {
    public UiAutomation(Looper looper, IUiAutomationConnection connection) {}
    public void connect() {}
    public void disconnect() {}
    public void destroy() {}
    public AccessibilityServiceInfo getServiceInfo() { return null; }
    public void setServiceInfo(AccessibilityServiceInfo info) {}
    public AccessibilityNodeInfo getRootInActiveWindow() { return null; }
}
