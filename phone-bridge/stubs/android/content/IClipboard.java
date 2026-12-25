package android.content;
import android.os.IBinder;
import android.os.RemoteException;
public interface IClipboard {
    ClipData getPrimaryClip(String pkg, String attributionTag, int userId, int deviceId) throws RemoteException;
    ClipDescription getPrimaryClipDescription(String pkg, String attributionTag, int userId, int deviceId) throws RemoteException;
    String getPrimaryClipSource(String pkg, String attributionTag, int userId, int deviceId) throws RemoteException;
    boolean hasPrimaryClip(String pkg, String attributionTag, int userId, int deviceId) throws RemoteException;
    void setPrimaryClip(ClipData clip, String pkg, String attributionTag, int userId, int deviceId) throws RemoteException;
    void clearPrimaryClip(String pkg, String attributionTag, int userId, int deviceId) throws RemoteException;
    abstract class Stub implements IClipboard {
        public static IClipboard asInterface(IBinder b) { return null; }
    }
}
