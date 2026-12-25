package android.view.accessibility;
import android.graphics.Rect;
public final class AccessibilityWindowInfo {
    public static final int TYPE_APPLICATION = 1;
    public int getId() { return 0; }
    public int getDisplayId() { return 0; }
    public int getType() { return 0; }
    public int getLayer() { return 0; }
    public CharSequence getTitle() { return null; }
    public boolean isActive() { return false; }
    public boolean isFocused() { return false; }
    public void getBoundsInScreen(Rect outBounds) {}
    public AccessibilityNodeInfo getRoot() { return null; }
}
