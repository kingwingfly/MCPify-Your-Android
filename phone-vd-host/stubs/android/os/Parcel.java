package android.os;

public final class Parcel {
    public static Parcel obtain() { return null; }
    public void recycle() {}
    public void writeInterfaceToken(String interfaceName) {}
    public void enforceInterface(String interfaceName) {}
    public void writeInt(int val) {}
    public int readInt() { return 0; }
    public void writeLong(long val) {}
    public long readLong() { return 0L; }
    public void writeFloat(float val) {}
    public float readFloat() { return 0f; }
    public void writeString(String val) {}
    public String readString() { return null; }
    public void writeNoException() {}
    public void writeException(Exception e) {}
    public void readException() {}
}
