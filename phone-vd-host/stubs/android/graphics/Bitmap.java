package android.graphics;
import java.io.OutputStream;
import java.nio.Buffer;
public final class Bitmap {
    public enum Config { ARGB_8888 }
    public enum CompressFormat { PNG, JPEG }
    public static Bitmap createBitmap(int w, int h, Config c) { return null; }
    public static Bitmap createScaledBitmap(Bitmap src, int dstWidth, int dstHeight, boolean filter) { return null; }
    public Bitmap copy(Config config, boolean isMutable) { return null; }
    public int getWidth() { return 0; }
    public int getHeight() { return 0; }
    public void eraseColor(int color) {}
    public void getPixels(int[] pixels, int offset, int stride, int x, int y, int width, int height) {}
    public void setPixel(int x, int y, int color) {}
    public void copyPixelsFromBuffer(Buffer src) {}
    public void copyPixelsToBuffer(Buffer dst) {}
    public boolean compress(CompressFormat fmt, int quality, OutputStream out) { return false; }
    public void recycle() {}
    public boolean isRecycled() { return false; }
}
