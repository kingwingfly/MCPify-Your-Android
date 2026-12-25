package android.media;
import java.nio.ByteBuffer;
public abstract class Image implements AutoCloseable {
    public abstract int getWidth();
    public abstract int getHeight();
    public abstract int getFormat();
    public abstract long getTimestamp();
    public abstract Plane[] getPlanes();
    @Override public abstract void close();
    public static abstract class Plane {
        public abstract int getRowStride();
        public abstract int getPixelStride();
        public abstract ByteBuffer getBuffer();
    }
}
