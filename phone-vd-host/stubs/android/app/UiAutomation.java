package android.app;
import android.accessibilityservice.AccessibilityServiceInfo;
import android.os.Looper;
import android.util.SparseArray;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;
import java.util.List;
public final class UiAutomation {
    public UiAutomation(Looper looper, IUiAutomationConnection connection) {}
    public void connect() {}
    public boolean clearCache() { return true; }
    public void disconnect() {}
    public void destroy() {}
    public AccessibilityServiceInfo getServiceInfo() { return null; }
    public void setServiceInfo(AccessibilityServiceInfo info) {}
    public AccessibilityNodeInfo getRootInActiveWindow() { return null; }
    public SparseArray<List<AccessibilityWindowInfo>> getWindowsOnAllDisplays() { return null; }
}
