package android.view;
import android.content.Context;
import android.graphics.drawable.Drawable;
import android.os.IBinder;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
public class View {
    public static final int VISIBLE = 0;
    public static final int GONE = 8;
    public interface OnClickListener {
        void onClick(View v);
    }
    public interface OnTouchListener {
        boolean onTouch(View v, MotionEvent event);
    }
    public interface OnApplyWindowInsetsListener {
        WindowInsets onApplyWindowInsets(View v, WindowInsets insets);
    }
    public View(Context context) {}
    public static class MeasureSpec {
        public static int getSize(int measureSpec) { return 0; }
    }
    protected void onMeasure(int widthSpec, int heightSpec) {}
    protected final void setMeasuredDimension(int width, int height) {}
    public void requestLayout() {}
    public void requestApplyInsets() {}
    public void setBackgroundColor(int color) {}
    public void setBackground(Drawable background) {}
    public void setPadding(int left, int top, int right, int bottom) {}
    public void setVisibility(int visibility) {}
    public int getVisibility() { return VISIBLE; }
    public int getWidth() { return 0; }
    public int getHeight() { return 0; }
    public void setFitsSystemWindows(boolean fit) {}
    public void setFocusable(boolean focusable) {}
    public void setImportantForAccessibility(int mode) {}
    public void setFocusableInTouchMode(boolean focusableInTouchMode) {}
    public void setClickable(boolean clickable) {}
    public void setContentDescription(CharSequence contentDescription) {}
    public void setElevation(float elevation) {}
    public void setScaleX(float scaleX) {}
    public void setScaleY(float scaleY) {}
    public boolean isFocused() { return false; }
    public boolean requestFocus() { return false; }
    public android.view.accessibility.AccessibilityNodeInfo createAccessibilityNodeInfo() { return null; }
    public boolean onCheckIsTextEditor() { return false; }
    public InputConnection onCreateInputConnection(EditorInfo outAttrs) { return null; }
    public IBinder getWindowToken() { return null; }
    public void setOnClickListener(OnClickListener l) {}
    public void setOnTouchListener(OnTouchListener l) {}
    public void setOnApplyWindowInsetsListener(OnApplyWindowInsetsListener listener) {}
    public void setLayoutParams(ViewGroup.LayoutParams params) {}
    public ViewGroup.LayoutParams getLayoutParams() { return null; }
    public WindowInsetsController getWindowInsetsController() { return null; }
    protected void onSizeChanged(int w, int h, int oldW, int oldH) {}
}
