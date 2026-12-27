package android.os;
public class Binder implements IBinder {
    public static int getCallingUid() { return -1; }
    public boolean pingBinder() { return true; }
    public boolean transact(int code, Parcel data, Parcel reply, int flags) throws RemoteException {
        return onTransact(code, data, reply, flags);
    }
    protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws RemoteException {
        return false;
    }
    public void linkToDeath(DeathRecipient recipient, int flags) throws RemoteException {}
    public boolean unlinkToDeath(DeathRecipient recipient, int flags) { return true; }
}
