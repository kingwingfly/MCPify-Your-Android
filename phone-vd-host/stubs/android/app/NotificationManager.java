package android.app;
import android.service.notification.StatusBarNotification;
public class NotificationManager {
    public static final int IMPORTANCE_DEFAULT = 3;
    public static final int IMPORTANCE_HIGH = 4;
    public void createNotificationChannel(NotificationChannel channel) {}
    public NotificationChannel getNotificationChannel(String channelId) { return null; }
    public NotificationChannel getNotificationChannel(String channelId, String conversationId) { return null; }
    public void deleteNotificationChannel(String channelId) {}
    public StatusBarNotification[] getActiveNotifications() { return null; }
    public void notify(int id, Notification notification) {}
    public void cancel(int id) {}
    public void cancelAll() {}
    public boolean areNotificationsEnabled() { return false; }
    public boolean areBubblesAllowed() { return false; }
    public int getBubblePreference() { return 0; }
}
