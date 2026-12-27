package io.local.vdhost;

public class CaptureGuardTest {
    public static class Buffer {
        final Object result;
        Buffer(Object result) { this.result = result; }
        public Object containsSecureLayers() {
            if (result == null) throw new IllegalStateException();
            return result;
        }
    }

    public static void main(String[] args) {
        if (!CaptureGuard.safe(new Buffer(false))) throw new AssertionError();
        for (Object input : new Object[]{new Buffer(true), new Buffer("false"), new Buffer(null), new Object(), null}) {
            if (CaptureGuard.safe(input)) throw new AssertionError();
        }
        System.out.println("Secure, unknown and failed layer inspections blocked");
    }
}
