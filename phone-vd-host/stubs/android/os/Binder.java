package android.os;
public class Binder implements IBinder {
    public static int getCallingUid() { return -1; }
    public static long clearCallingIdentity() { return 0L; }
    public static void restoreCallingIdentity(long token) {}
    protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws RemoteException { return false; }
    public boolean transact(int code, Parcel data, Parcel reply, int flags) throws RemoteException { return false; }
    public void linkToDeath(DeathRecipient recipient, int flags) throws RemoteException {}
    public boolean unlinkToDeath(DeathRecipient recipient, int flags) { return false; }
    public boolean isBinderAlive() { return true; }
}
