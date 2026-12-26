package android.os;
public interface IBinder {
    int FIRST_CALL_TRANSACTION = 0x00000001;
    int FLAG_ONEWAY = 0x00000001;
    interface DeathRecipient {
        void binderDied();
    }
    boolean transact(int code, Parcel data, Parcel reply, int flags) throws RemoteException;
    void linkToDeath(DeathRecipient recipient, int flags) throws RemoteException;
    boolean unlinkToDeath(DeathRecipient recipient, int flags);
    boolean isBinderAlive();
}
