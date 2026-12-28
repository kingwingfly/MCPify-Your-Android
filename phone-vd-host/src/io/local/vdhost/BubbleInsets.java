package io.local.vdhost;

/** Keyboard overlap in the embedded task, in pixels. Used on the UI thread. */
final class BubbleInsets {
    private int keyboard;
    private int initialClip;

    void reset() {
        keyboard = initialClip = 0;
    }

    boolean update(int ime, int navigation, int localNavigation) {
        int previous = bottom();
        if (ime == 0) {
            reset();
        } else {
            if (keyboard == 0) {
                // SystemUI clips the embedded task on entry, including the
                // navigation strip outside it even with gesture navigation.
                int extra = Math.max(0, navigation - localNavigation);
                initialClip = extra > 0 ? ime + extra : 0;
            }
            keyboard = ime;
        }
        return previous != bottom();
    }

    int bottom() {
        return Math.max(keyboard, initialClip);
    }

    // Translate the obscured part of the host into confirmed display pixels.
    // Round the visible extent down so a fractional bottom row stays covered.
    int bottomFor(int displayHeight, int hostHeight) {
        if (bottom() == 0 || hostHeight <= 0 || displayHeight <= 240) return 0;
        int visible = Math.max(0, hostHeight - bottom());
        int scaled = (int) ((long) displayHeight * visible / hostHeight) & ~1;
        return displayHeight - Math.max(240, scaled);
    }
}
