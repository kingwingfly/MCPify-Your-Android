package android.app;
import android.util.Rational;
import java.util.List;
public final class PictureInPictureParams {
    public static class Builder {
        public Builder setAspectRatio(Rational aspectRatio) { return this; }
        public Builder setActions(List<RemoteAction> actions) { return this; }
        public Builder setTitle(CharSequence title) { return this; }
        public PictureInPictureParams build() { return null; }
    }
}
