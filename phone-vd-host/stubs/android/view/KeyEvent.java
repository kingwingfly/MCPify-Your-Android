package android.view;
public class KeyEvent extends InputEvent {
    public static final int ACTION_DOWN = 0;
    public static final int ACTION_UP = 1;
    public static final int KEYCODE_BACK = 4;
    public static final int KEYCODE_TAB = 61;
    public static final int KEYCODE_ENTER = 66;
    public static final int KEYCODE_DEL = 67;
    public static final int KEYCODE_SEARCH = 84;
    public static final int KEYCODE_FORWARD_DEL = 112;
    public static final int KEYCODE_NUMPAD_ENTER = 160;
    public static final int KEYCODE_PASTE = 279;

    public KeyEvent(long downTime, long eventTime, int action, int code, int repeat,
                    int metaState, int deviceId, int scancode, int flags, int source) {}
    public int getAction() { return ACTION_DOWN; }
    public int getKeyCode() { return 0; }
}
