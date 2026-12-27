package io.local.vdhost;

/** Only a successful Boolean.FALSE result permits mapping the captured buffer. */
final class CaptureGuard {
    static boolean safe(Object buffer) {
        try {
            return Boolean.FALSE.equals(buffer.getClass().getMethod("containsSecureLayers").invoke(buffer));
        } catch (Throwable unavailable) {
            return false;
        }
    }
}
