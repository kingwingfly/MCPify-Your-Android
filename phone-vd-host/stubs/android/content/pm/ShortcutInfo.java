package android.content.pm;
import android.app.Person;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.graphics.drawable.Icon;
public final class ShortcutInfo {
    public static class Builder {
        public Builder(Context context, String id) {}
        public Builder setActivity(ComponentName activity) { return this; }
        public Builder setShortLabel(CharSequence shortLabel) { return this; }
        public Builder setLongLived(boolean longLived) { return this; }
        public Builder setIcon(Icon icon) { return this; }
        public Builder setPerson(Person person) { return this; }
        public Builder setIntent(Intent intent) { return this; }
        public ShortcutInfo build() { return null; }
    }
}
