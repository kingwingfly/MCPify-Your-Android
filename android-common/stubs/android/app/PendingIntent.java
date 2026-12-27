package android.app;
import android.content.Context;
import android.content.Intent;
public final class PendingIntent {
    public static final int FLAG_ONE_SHOT = 0x40000000;
    public static final int FLAG_CANCEL_CURRENT = 0x10000000;
    public static final int FLAG_UPDATE_CURRENT = 0x08000000;
    public static final int FLAG_MUTABLE = 0x02000000;
    public static final int FLAG_IMMUTABLE = 0x04000000;
    public static PendingIntent getActivity(Context ctx, int reqCode, Intent intent, int flags) { return null; }
    public static PendingIntent getBroadcast(Context ctx, int reqCode, Intent intent, int flags) { return null; }
}
