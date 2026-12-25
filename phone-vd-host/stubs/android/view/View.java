package android.view;
import android.content.Context;
import android.graphics.drawable.Drawable;
import android.os.IBinder;
public class View {
    public static final int VISIBLE = 0;
    public static final int GONE = 8;
    public interface OnClickListener {
        void onClick(View v);
    }
    public interface OnTouchListener {
        boolean onTouch(View v, MotionEvent event);
    }
    public View(Context context) {}
    public void setBackgroundColor(int color) {}
    public void setBackground(Drawable background) {}
    public void setPadding(int left, int top, int right, int bottom) {}
    public void setVisibility(int visibility) {}
    public int getVisibility() { return VISIBLE; }
    public int getWidth() { return 0; }
    public int getHeight() { return 0; }
    public boolean requestFocus() { return false; }
    public IBinder getWindowToken() { return null; }
    public void setOnClickListener(OnClickListener l) {}
    public void setOnTouchListener(OnTouchListener l) {}
    public void setLayoutParams(ViewGroup.LayoutParams params) {}
    public WindowInsetsController getWindowInsetsController() { return null; }
}
