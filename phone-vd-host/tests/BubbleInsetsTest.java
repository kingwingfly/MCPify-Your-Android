package io.local.vdhost;

public final class BubbleInsetsTest {
    private static void check(boolean ok) {
        if (!ok) throw new AssertionError();
    }

    public static void main(String[] args) {
        BubbleInsets insets = new BubbleInsets();
        // AOSP gesture navigation still clips the task by the height of the handle.
        check(insets.update(511, 54, 0));
        check(insets.bottomFor(1396, 1396) == 566);
        check(!insets.update(511, 54, 0));
        check(insets.update(671, 54, 0) && insets.bottom() == 671);
        check(insets.update(511, 54, 0) && insets.bottom() == 565);
        check(insets.update(0, 54, 0) && insets.bottom() == 0);

        // The three-button TaskView retains its first clip until the IME closes.
        check(insets.update(457, 108, 0));
        check(insets.bottomFor(1342, 1342) == 566);
        check(!insets.update(510, 108, 0));
        check(insets.update(617, 108, 0) && insets.bottom() == 617);
        check(insets.update(457, 108, 0) && insets.bottom() == 565);
        check(insets.update(0, 108, 0) && insets.bottom() == 0);

        // Do not count bars already in the task or keep old clips after rotation.
        check(insets.update(450, 108, 108) && insets.bottom() == 450);
        check(insets.update(320, 108, 108) && insets.bottom() == 320);
        insets.reset();
        check(insets.update(450, 108, 20) && insets.bottom() == 538);
        insets.reset();
        check(insets.bottom() == 0);

        check(insets.bottomFor(1342, 1342) == 0);
        check(insets.update(400, 0, 0));
        check(insets.bottomFor(1440, 960) == 600);
        check(insets.bottomFor(720, 960) == 300);
        check(insets.bottomFor(720, 250) == 480);
        check(insets.bottomFor(720, 0) == 0);
        System.out.println("Bubble inset tests passed");
    }
}
