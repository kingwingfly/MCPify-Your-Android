package android.view;

import android.graphics.Insets;

public final class WindowInsets {
    public static final class Type {
        public static int ime() { return 8; }
        public static int navigationBars() { return 2; }
    }

    public Insets getInsets(int typeMask) { return null; }
    public Insets getInsetsIgnoringVisibility(int typeMask) { return null; }
    public boolean isVisible(int typeMask) { return false; }
}
