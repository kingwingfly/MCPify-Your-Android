package android.view;
import android.os.Parcel;
import android.os.Parcelable;
public class Surface implements Parcelable {
    public static final Parcelable.Creator<Surface> CREATOR = null;
    public boolean isValid() { return false; }
    public void release() {}
    public void writeToParcel(Parcel dest, int flags) {}
}
