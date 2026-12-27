package android.view;

import android.content.Context;

// Compile-only API for InputProbe. The emulator supplies the real detector.
public class GestureDetector {
    public interface OnGestureListener {}
    public static class SimpleOnGestureListener implements OnGestureListener {
        public boolean onDown(MotionEvent e) { return false; }
        public boolean onDoubleTapEvent(MotionEvent e) { return false; }
    }
    public GestureDetector(Context context, OnGestureListener listener) {}
    public boolean onTouchEvent(MotionEvent e) { return false; }
}
