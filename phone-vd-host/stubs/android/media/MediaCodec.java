package android.media;
import android.os.Bundle;
import android.view.Surface;
import java.io.IOException;
import java.nio.ByteBuffer;
public final class MediaCodec {
    public static final int CONFIGURE_FLAG_ENCODE = 1;
    public static final int BUFFER_FLAG_KEY_FRAME = 1;
    public static final int BUFFER_FLAG_CODEC_CONFIG = 2;
    public static final int BUFFER_FLAG_END_OF_STREAM = 4;
    public static final int INFO_TRY_AGAIN_LATER = -1;
    public static final int INFO_OUTPUT_FORMAT_CHANGED = -2;
    public static final String PARAMETER_KEY_REQUEST_SYNC_FRAME = "request-sync";
    public static final String PARAMETER_KEY_VIDEO_BITRATE = "video-bitrate";

    public static final class BufferInfo {
        public int offset;
        public int size;
        public long presentationTimeUs;
        public int flags;
        public BufferInfo() {}
    }

    public static MediaCodec createEncoderByType(String type) throws IOException { return null; }
    public String getName() { return null; }
    public void configure(MediaFormat format, Surface surface, MediaCrypto crypto, int flags) {}
    public Surface createInputSurface() { return null; }
    public void start() {}
    public void stop() {}
    public void flush() {}
    public void release() {}
    public int dequeueOutputBuffer(BufferInfo info, long timeoutUs) { return -1; }
    public ByteBuffer getOutputBuffer(int index) { return null; }
    public void releaseOutputBuffer(int index, boolean render) {}
    public MediaFormat getOutputFormat() { return null; }
    public void setParameters(Bundle params) {}
}
