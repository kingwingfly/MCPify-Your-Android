package android.app;
import android.graphics.drawable.Icon;
import android.os.Parcel;
import android.os.Parcelable;
public final class Person implements Parcelable {
    public CharSequence getName() { return null; }
    public String getKey() { return null; }
    public int describeContents() { return 0; }
    public void writeToParcel(Parcel dest, int flags) {}
    public static class Builder {
        public Builder setName(CharSequence name) { return this; }
        public Builder setIcon(Icon icon) { return this; }
        public Builder setImportant(boolean isImportant) { return this; }
        public Builder setBot(boolean isBot) { return this; }
        public Person build() { return null; }
    }
}
