package android.view;
import android.graphics.SurfaceTexture;
import android.os.Parcel;
import android.os.Parcelable;
public class Surface implements Parcelable {
    public static final Parcelable.Creator<Surface> CREATOR = null;
    public Surface(SurfaceTexture surfaceTexture) {}
    public boolean isValid() { return false; }
    public void release() {}
    public void writeToParcel(Parcel dest, int flags) {}
}
