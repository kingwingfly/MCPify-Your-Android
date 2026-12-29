package android.view.accessibility;
import android.graphics.Rect;
import android.os.Bundle;
public class AccessibilityNodeInfo {
    public static final class AccessibilityAction {
        public static final AccessibilityAction ACTION_IME_ENTER = new AccessibilityAction();
        public int getId() { return 0; }
    }
    public static final int ACTION_FOCUS = 1;
    public long getSourceNodeId() { return 0; }
    public boolean refresh() { return true; }
    public int getWindowId() { return 0; }
    public static final int FOCUS_INPUT = 1;
    public static final int ACTION_SET_SELECTION = 0x00020000;
    public static final int ACTION_SET_TEXT = 0x00200000;
    public static final String ACTION_ARGUMENT_SELECTION_START_INT = "ACTION_ARGUMENT_SELECTION_START_INT";
    public static final String ACTION_ARGUMENT_SELECTION_END_INT = "ACTION_ARGUMENT_SELECTION_END_INT";
    public static final String ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE = "ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE";

    public CharSequence getClassName() { return null; }
    public CharSequence getText() { return null; }
    public CharSequence getContentDescription() { return null; }
    public String getViewIdResourceName() { return null; }
    public CharSequence getPackageName() { return null; }
    public void getBoundsInScreen(Rect outBounds) {}
    public boolean isClickable() { return false; }
    public boolean isScrollable() { return false; }
    public boolean isEditable() { return false; }
    public boolean isFocused() { return false; }
    public boolean isPassword() { return false; }
    public int getInputType() { return 0; }
    public boolean isShowingHintText() { return false; }
    public int getTextSelectionStart() { return -1; }
    public int getTextSelectionEnd() { return -1; }
    public boolean isChecked() { return false; }
    public boolean isEnabled() { return false; }
    public boolean isVisibleToUser() { return false; }
    public int getChildCount() { return 0; }
    public AccessibilityNodeInfo getChild(int index) { return null; }
    public AccessibilityNodeInfo findFocus(int focus) { return null; }
    public boolean performAction(int action, Bundle arguments) { return false; }
}
