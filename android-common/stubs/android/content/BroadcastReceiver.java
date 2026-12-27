package android.content;
public abstract class BroadcastReceiver {
    public static class PendingResult { public final void finish() {} }
    public final PendingResult goAsync() { return null; }
    public abstract void onReceive(Context context, Intent intent);
}
