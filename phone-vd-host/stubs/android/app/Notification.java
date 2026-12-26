package android.app;
import android.content.Context;
import android.graphics.drawable.Icon;
import android.os.Bundle;
public class Notification {
    public static final int VISIBILITY_SECRET = -1;
    public static final int FLAG_ONGOING_EVENT = 2;
    public static final int FLAG_GROUP_SUMMARY = 512;
    public static final int FLAG_BUBBLE = 0x00001000;
    public static final String CATEGORY_MESSAGE = "msg";
    public Bundle extras;
    public String category;
    public int flags;
    public int visibility;
    public String getShortcutId() { return null; }
    public BubbleMetadata getBubbleMetadata() { return null; }

    public static abstract class Style {}

    public static class MessagingStyle extends Style {
        public MessagingStyle(Person user) {}
        public MessagingStyle setConversationTitle(CharSequence title) { return this; }
        public MessagingStyle addMessage(CharSequence text, long timestamp, Person sender) { return this; }
    }

    public static final class BubbleMetadata {
        public static final class Builder {
            public Builder(PendingIntent intent, Icon icon) {}
            public Builder(String shortcutId) {}
            public Builder setDesiredHeight(int height) { return this; }
            public Builder setAutoExpandBubble(boolean shouldExpand) { return this; }
            public Builder setSuppressNotification(boolean shouldSuppress) { return this; }
            public Builder setDeleteIntent(PendingIntent deleteIntent) { return this; }
            public BubbleMetadata build() { return null; }
        }
    }

    public static class Builder {
        public Builder(Context context, String channelId) {}
        public Builder setSmallIcon(int icon) { return this; }
        public Builder setContentTitle(CharSequence title) { return this; }
        public Builder setContentText(CharSequence text) { return this; }
        public Builder setCategory(String category) { return this; }
        public Builder setShortcutId(String shortcutId) { return this; }
        public Builder setStyle(Style style) { return this; }
        public Builder setBubbleMetadata(BubbleMetadata data) { return this; }
        public Builder setContentIntent(PendingIntent intent) { return this; }
        public Builder setDeleteIntent(PendingIntent intent) { return this; }
        public Builder addPerson(Person person) { return this; }
        public Builder setOnlyAlertOnce(boolean onlyAlertOnce) { return this; }
        public Notification build() { return null; }
    }
}
