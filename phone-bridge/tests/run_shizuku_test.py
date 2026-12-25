#!/usr/bin/env python3
"""
Offline pure-JVM test runner for Shizuku v13 Binder protocol & Parcel wire format
using ephemeral podman eclipse-temurin:21-jdk-alpine (zero host JDK / zero device needed).
"""
from __future__ import annotations

import io
import subprocess
import sys
import tarfile
from pathlib import Path

TESTS_DIR = Path(__file__).resolve().parent
BRIDGE_DIR = TESTS_DIR.parent
PODMAN_IMAGE = "docker.io/library/eclipse-temurin:21-jdk-alpine"

# Stateful in-memory Parcel/Bundle/Binder test doubles for real round-trip assertions
TEST_STUBS = {
    "android/os/RemoteException.java": """package android.os;
public class RemoteException extends Exception {}
""",
    "android/os/Parcelable.java": """package android.os;
public interface Parcelable {
    interface Creator<T> {
        T createFromParcel(Parcel source);
        T[] newArray(int size);
    }
    int describeContents();
    void writeToParcel(Parcel dest, int flags);
}
""",
    "android/os/IBinder.java": """package android.os;
public interface IBinder {
    int FIRST_CALL_TRANSACTION = 0x00000001;
    int FLAG_ONEWAY = 0x00000001;
    interface DeathRecipient { void binderDied(); }
    boolean pingBinder();
    boolean transact(int code, Parcel data, Parcel reply, int flags) throws RemoteException;
    void linkToDeath(DeathRecipient recipient, int flags) throws RemoteException;
    boolean unlinkToDeath(DeathRecipient recipient, int flags);
}
""",
    "android/os/Binder.java": """package android.os;
public class Binder implements IBinder {
    public boolean pingBinder() { return true; }
    public boolean transact(int code, Parcel data, Parcel reply, int flags) throws RemoteException {
        if (data != null) data.rewind();
        boolean ok = onTransact(code, data, reply, flags);
        if (reply != null) reply.rewind();
        return ok;
    }
    protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws RemoteException {
        return false;
    }
    public void linkToDeath(DeathRecipient recipient, int flags) throws RemoteException {}
    public boolean unlinkToDeath(DeathRecipient recipient, int flags) { return true; }
}
""",
    "android/os/Parcel.java": """package android.os;
import java.util.ArrayList;
import java.util.List;
public final class Parcel {
    private final List<Object> items = new ArrayList<Object>();
    private int pos = 0;
    public static Parcel obtain() { return new Parcel(); }
    public void recycle() { items.clear(); pos = 0; }
    public void rewind() { pos = 0; }
    public void writeInterfaceToken(String interfaceName) { items.add("IFACE:" + interfaceName); }
    public void enforceInterface(String interfaceName) {
        Object got = items.get(pos++);
        if (!("IFACE:" + interfaceName).equals(got)) {
            throw new SecurityException("Interface mismatch: expected=" + interfaceName + " got=" + got);
        }
    }
    public void writeNoException() { items.add("NO_EX"); }
    public void readException() {
        Object got = items.get(pos++);
        if (!"NO_EX".equals(got)) throw new RuntimeException("Expected NO_EX, got " + got);
    }
    public void writeInt(int val) { items.add(Integer.valueOf(val)); }
    public int readInt() { return ((Integer) items.get(pos++)).intValue(); }
    public void writeString(String val) { items.add(val); }
    public String readString() { return (String) items.get(pos++); }
    public void writeStringArray(String[] val) { items.add(val); }
    public String[] createStringArray() { return (String[]) items.get(pos++); }
    public void writeStrongBinder(IBinder val) { items.add(val); }
    public IBinder readStrongBinder() { return (IBinder) items.get(pos++); }
    void writeRaw(Object o) { items.add(o); }
    Object readRaw() { return items.get(pos++); }
}
""",
    "android/os/Bundle.java": """package android.os;
import java.util.LinkedHashMap;
import java.util.Map;
public final class Bundle implements Parcelable {
    private final Map<String, Object> map = new LinkedHashMap<String, Object>();
    public Bundle() {}
    public void setClassLoader(ClassLoader loader) {}
    public void putInt(String k, int v) { map.put(k, Integer.valueOf(v)); }
    public void putBoolean(String k, boolean v) { map.put(k, Boolean.valueOf(v)); }
    public void putString(String k, String v) { map.put(k, v); }
    public void putParcelable(String k, Parcelable v) { map.put(k, v); }
    public int getInt(String k, int def) {
        Object v = map.get(k);
        return v instanceof Integer ? ((Integer) v).intValue() : def;
    }
    public boolean getBoolean(String k, boolean def) {
        Object v = map.get(k);
        return v instanceof Boolean ? ((Boolean) v).booleanValue() : def;
    }
    public String getString(String k) {
        Object v = map.get(k);
        return v instanceof String ? (String) v : null;
    }
    @SuppressWarnings("unchecked")
    public <T extends Parcelable> T getParcelable(String k) { return (T) map.get(k); }
    public int describeContents() { return 0; }
    public void writeToParcel(Parcel dest, int flags) {
        dest.writeRaw(new LinkedHashMap<String, Object>(map));
    }
    public static final Creator<Bundle> CREATOR = new Creator<Bundle>() {
        @SuppressWarnings("unchecked")
        public Bundle createFromParcel(Parcel in) {
            Bundle b = new Bundle();
            Map<String, Object> m = (Map<String, Object>) in.readRaw();
            b.map.putAll(m);
            return b;
        }
        public Bundle[] newArray(int size) { return new Bundle[size]; }
    };
}
""",
    "android/content/ComponentName.java": """package android.content;
import android.os.Parcel;
import android.os.Parcelable;
public final class ComponentName implements Parcelable {
    public final String pkg;
    public final String cls;
    public ComponentName(String pkg, String cls) { this.pkg = pkg; this.cls = cls; }
    public int describeContents() { return 0; }
    public void writeToParcel(Parcel dest, int flags) {}
}
""",
    "android/content/Context.java": """package android.content;
public class Context {
    public String getPackageName() { return "io.local.phonebridge"; }
}
""",
    "android/util/Log.java": """package android.util;
public final class Log {
    public static int i(String t, String m) { return 0; }
    public static int w(String t, String m) { return 0; }
    public static int e(String t, String m) { return 0; }
}
""",
}


def main():
    script = r"""
set -eu
mkdir -p /work/cls
tar xf - -C /work
cd /work
javac -encoding UTF-8 --release 11 -d cls \
  $(find test_stubs -name '*.java') \
  src/io/local/phonebridge/MiniJson.java \
  src_noroot/moe/shizuku/api/BinderContainer.java \
  src_noroot/io/local/phonebridge/ShizukuProtocol.java \
  src_noroot/io/local/phonebridge/DaemonStarterUserService.java \
  src_noroot/io/local/phonebridge/ShizukuLauncher.java \
  tests/ShizukuProtocolTest.java
java -cp cls ShizukuProtocolTest
"""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tf:
        for rel, content in TEST_STUBS.items():
            raw = content.encode("utf-8")
            ti = tarfile.TarInfo(name=f"test_stubs/{rel}")
            ti.size = len(raw)
            tf.addfile(ti, io.BytesIO(raw))
        tf.add(BRIDGE_DIR / "src/io/local/phonebridge/MiniJson.java", arcname="src/io/local/phonebridge/MiniJson.java")
        tf.add(BRIDGE_DIR / "src_noroot", arcname="src_noroot")
        tf.add(TESTS_DIR / "ShizukuProtocolTest.java", arcname="tests/ShizukuProtocolTest.java")

    proc = subprocess.run(
        ["podman", "run", "--rm", "-i", "--platform", "linux/arm64", PODMAN_IMAGE, "sh", "-c", script],
        input=buf.getvalue(),
        capture_output=True,
    )
    if proc.stdout:
        sys.stdout.write(proc.stdout.decode("utf-8", errors="replace"))
    if proc.stderr:
        sys.stderr.write(proc.stderr.decode("utf-8", errors="replace"))
    raise SystemExit(proc.returncode)


if __name__ == "__main__":
    main()
