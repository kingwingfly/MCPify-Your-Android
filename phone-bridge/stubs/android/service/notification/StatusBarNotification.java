package android.service.notification;
import android.app.Notification;
public class StatusBarNotification {
    public String getKey() { return ""; }
    public String getPackageName() { return ""; }
    public long getPostTime() { return 0L; }
    public String getGroupKey() { return null; }
    public Notification getNotification() { return null; }
    public boolean isOngoing() { return false; }
}
