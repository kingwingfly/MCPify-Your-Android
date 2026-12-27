package android.service.notification;
import android.content.Context;
public abstract class NotificationListenerService extends Context {
    public void onCreate() {}
    public void onDestroy() {}
    public void onListenerConnected() {}
    public void onListenerDisconnected() {}
    public void onNotificationPosted(StatusBarNotification sbn) {}
    public void onNotificationRemoved(StatusBarNotification sbn) {}
    public StatusBarNotification[] getActiveNotifications() { return new StatusBarNotification[0]; }
    public StatusBarNotification[] getActiveNotifications(String[] keys) { return new StatusBarNotification[0]; }
    public final void cancelNotification(String key) {}
}
