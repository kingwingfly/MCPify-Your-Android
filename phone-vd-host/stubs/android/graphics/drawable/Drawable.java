package android.graphics.drawable;
import android.graphics.Canvas;
import android.graphics.ColorFilter;
import android.graphics.Rect;
public abstract class Drawable {
    public void setBounds(int left, int top, int right, int bottom) {}
    public Rect getBounds() { return new Rect(); }
    public void draw(Canvas canvas) {}
    public void setAlpha(int alpha) {}
    public void setColorFilter(ColorFilter colorFilter) {}
    public int getOpacity() { return -3; }
    public void invalidateSelf() {}
}
