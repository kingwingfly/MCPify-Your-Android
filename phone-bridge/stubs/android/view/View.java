package android.view;
import android.content.Context;
import android.graphics.drawable.Drawable;
public class View {
    public static final int VISIBLE = 0;
    public static final int INVISIBLE = 4;
    public static final int GONE = 8;
    public interface OnClickListener {
        void onClick(View v);
    }
    public interface OnApplyWindowInsetsListener {
        WindowInsets onApplyWindowInsets(View view, WindowInsets insets);
    }
    public void setOnApplyWindowInsetsListener(OnApplyWindowInsetsListener listener) {}
    public View(Context context) {}
    public void setScrollbarFadingEnabled(boolean enabled) {}
    public void setScrollBarDefaultDelayBeforeFade(int delay) {}
    public void setScrollBarFadeDuration(int duration) {}
    public void setForceDarkAllowed(boolean allowed) {}
    public void setBackgroundColor(int color) {}
    public void setBackground(Drawable background) {}
    public void setPadding(int left, int top, int right, int bottom) {}
    public void setVisibility(int visibility) {}
    public boolean postDelayed(Runnable action, long delayMillis) { return false; }
    public boolean removeCallbacks(Runnable action) { return false; }
    public void setOnClickListener(OnClickListener l) {}
    public void setLayoutParams(ViewGroup.LayoutParams params) {}
    public WindowInsetsController getWindowInsetsController() { return null; }
}
