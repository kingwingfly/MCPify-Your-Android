package android.view;
import android.os.IBinder;
import android.os.RemoteException;
public interface IWindowManager {
    boolean isKeyguardLocked() throws RemoteException;
    abstract class Stub implements IWindowManager {
        public static IWindowManager asInterface(IBinder b) { return null; }
    }
}
