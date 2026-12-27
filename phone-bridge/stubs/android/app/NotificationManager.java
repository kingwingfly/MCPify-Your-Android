package android.app;
public class NotificationManager {
    public static final int IMPORTANCE_HIGH = 4;
    public void createNotificationChannel(NotificationChannel channel) {}
    public NotificationChannel getNotificationChannel(String id) { return null; }
    public boolean areNotificationsEnabled() { return false; }
    public void notify(int id, Notification notification) {}
    public void cancel(int id) {}
    public void cancelAll() {}
}
