package android.content;
import android.os.Parcel;
import android.os.Parcelable;
public final class ComponentName implements Parcelable {
    public ComponentName(Context pkg, Class<?> cls) {}
    public ComponentName(String pkg, String cls) {}
    public String flattenToString() { return ""; }
    public int describeContents() { return 0; }
    public void writeToParcel(Parcel dest, int flags) {}
}
