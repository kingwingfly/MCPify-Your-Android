package android.graphics;
import java.io.OutputStream;
import java.nio.Buffer;
public final class Bitmap {
    public enum Config { ARGB_8888 }
    public enum CompressFormat { PNG, JPEG }
    public static Bitmap createBitmap(int w, int h, Config c) { return null; }
    public int getWidth() { return 0; }
    public int getHeight() { return 0; }
    public void copyPixelsFromBuffer(Buffer src) {}
    public boolean compress(CompressFormat fmt, int quality, OutputStream out) { return false; }
    public void recycle() {}
    public boolean isRecycled() { return false; }
}
