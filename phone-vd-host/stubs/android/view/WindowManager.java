package android.view;

public interface WindowManager {
    WindowMetrics getMaximumWindowMetrics();
    class LayoutParams {
        public static final int SOFT_INPUT_STATE_HIDDEN = 0x02;
        public static final int SOFT_INPUT_ADJUST_RESIZE = 0x10;
    }
}
