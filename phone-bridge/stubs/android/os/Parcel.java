package android.os;
public final class Parcel {
    public static Parcel obtain() { return new Parcel(); }
    public void recycle() {}
    public void writeInterfaceToken(String interfaceName) {}
    public void enforceInterface(String interfaceName) {}
    public void writeNoException() {}
    public void readException() {}
    public void writeInt(int val) {}
    public int readInt() { return 0; }
    public void writeString(String val) {}
    public String readString() { return null; }
    public void writeStringArray(String[] val) {}
    public String[] createStringArray() { return null; }
    public void writeStrongBinder(IBinder val) {}
    public IBinder readStrongBinder() { return null; }
}
