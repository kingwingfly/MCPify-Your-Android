package android.view;

import android.graphics.Rect;

public interface SurfaceHolder {
    interface Callback {
        void surfaceCreated(SurfaceHolder holder);
        void surfaceChanged(SurfaceHolder holder, int format, int width, int height);
        void surfaceDestroyed(SurfaceHolder holder);
    }

    void addCallback(Callback callback);
    void removeCallback(Callback callback);
    void setFixedSize(int width, int height);
    Surface getSurface();
    Rect getSurfaceFrame();
}
