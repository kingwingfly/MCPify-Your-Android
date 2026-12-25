package android.app;
import android.graphics.drawable.Icon;
import android.os.Parcelable;
public final class Person implements Parcelable {
    public CharSequence getName() { return null; }
    public String getKey() { return null; }
    public static class Builder {
        public Builder setName(CharSequence name) { return this; }
        public Builder setIcon(Icon icon) { return this; }
        public Builder setImportant(boolean isImportant) { return this; }
        public Builder setBot(boolean isBot) { return this; }
        public Person build() { return null; }
    }
}
