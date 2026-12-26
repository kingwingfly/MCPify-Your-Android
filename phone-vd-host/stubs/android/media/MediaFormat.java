package android.media;
import java.nio.ByteBuffer;
public final class MediaFormat {
    public static final String KEY_COLOR_FORMAT = "color-format";
    public static final String KEY_COLOR_RANGE = "color-range";
    public static final String KEY_BIT_RATE = "bitrate";
    public static final String KEY_FRAME_RATE = "frame-rate";
    public static final String KEY_I_FRAME_INTERVAL = "i-frame-interval";
    public static final String KEY_PRIORITY = "priority";
    public static final String KEY_LATENCY = "latency";
    public static final String KEY_REPEAT_PREVIOUS_FRAME_AFTER = "repeat-previous-frame-after";
    public static final int COLOR_RANGE_FULL = 1;
    public static final int COLOR_RANGE_LIMITED = 2;

    public static MediaFormat createVideoFormat(String mime, int width, int height) { return null; }
    public void setInteger(String name, int value) {}
    public void setLong(String name, long value) {}
    public void setFloat(String name, float value) {}
    public void setString(String name, String value) {}
    public int getInteger(String name) { return 0; }
    public boolean containsKey(String name) { return false; }
    public ByteBuffer getByteBuffer(String name) { return null; }
}
