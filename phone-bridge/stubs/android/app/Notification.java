package android.app;
import android.content.Context;
import android.graphics.drawable.Icon;
import android.os.Bundle;
public class Notification {
    public static final int VISIBILITY_SECRET = -1;
    public static final int VISIBILITY_PRIVATE = 0;
    public static final int FLAG_ONGOING_EVENT = 2;
    public static final int FLAG_GROUP_SUMMARY = 512;
    public static final String CATEGORY_MESSAGE = "msg";
    public Bundle extras;
    public String category;
    public int flags;
    public int visibility = VISIBILITY_SECRET;
    public Notification publicVersion;
    public Action[] actions;
    public long timeoutAfter;
    public String getShortcutId() { return null; }

    public static abstract class Style {}
    public static class Action {
        public CharSequence title;
        private boolean authenticationRequired;
        public boolean isAuthenticationRequired() { return authenticationRequired; }
        public static final class Builder {
            private final Action action = new Action();
            public Builder(Icon icon, CharSequence title, PendingIntent intent) { action.title = title; }
            public Builder setAuthenticationRequired(boolean required) { action.authenticationRequired = required; return this; }
            public Action build() { return action; }
        }
    }

    public static class BigTextStyle extends Style {
        public BigTextStyle bigText(CharSequence text) { return this; }
    }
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
            public BubbleMetadata build() { return null; }
        }
    }

    public static class Builder {
        private final Notification result = new Notification();
        public Builder(Context context, String channelId) {}
        public Builder setSmallIcon(int icon) { return this; }
        public Builder setContentTitle(CharSequence title) { return this; }
        public Builder setContentText(CharSequence text) { return this; }
        public Builder setCategory(String category) { return this; }
        public Builder setShortcutId(String shortcutId) { return this; }
        public Builder setStyle(Style style) { return this; }
        public Builder setBubbleMetadata(BubbleMetadata data) { return this; }
        public Builder setContentIntent(PendingIntent intent) { return this; }
        public Builder addPerson(Person person) { return this; }
        public Builder setOnlyAlertOnce(boolean onlyAlertOnce) { return this; }
        public Builder setOngoing(boolean ongoing) {
            if (ongoing) result.flags |= FLAG_ONGOING_EVENT;
            else result.flags &= ~FLAG_ONGOING_EVENT;
            return this;
        }
        public Builder addAction(Action action) {
            int n = result.actions == null ? 0 : result.actions.length;
            result.actions = n == 0 ? new Action[1] : java.util.Arrays.copyOf(result.actions, n + 1);
            result.actions[n] = action;
            return this;
        }
        public Builder setVisibility(int visibility) { result.visibility = visibility; return this; }
        public Builder setPublicVersion(Notification value) { result.publicVersion = value; return this; }
        public Builder setTimeoutAfter(long duration) { result.timeoutAfter = duration; return this; }
        public Builder setAllowSystemGeneratedContextualActions(boolean allowed) { return this; }
        public Notification build() { return result; }
    }
}
