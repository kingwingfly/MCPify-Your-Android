package android.view;

import android.graphics.Insets;

public final class WindowInsets {
    public static final class Type {
        public static int ime() { return 8; }
    }

    public Insets getInsets(int typeMask) { return null; }
    public boolean isVisible(int typeMask) { return false; }
}
