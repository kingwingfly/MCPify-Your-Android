package android.hardware.display;
import android.view.Display;
import android.view.Surface;
public final class VirtualDisplay {
    public Display getDisplay() { return null; }
    public void setSurface(Surface s) {}
    public void resize(int w, int h, int dpi) {}
    public void release() {}
}
