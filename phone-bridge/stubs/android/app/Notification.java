package android.app;
import android.os.Bundle;
public class Notification {
    public static final int VISIBILITY_SECRET = -1;
    public static final int FLAG_ONGOING_EVENT = 2;
    public static final int FLAG_GROUP_SUMMARY = 512;
    public Bundle extras;
    public String category;
    public int flags;
    public int visibility;
    public String getShortcutId() { return null; }
}
