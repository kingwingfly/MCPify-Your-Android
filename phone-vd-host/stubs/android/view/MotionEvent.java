package android.view;
public final class MotionEvent extends InputEvent {
    public static final int ACTION_DOWN = 0;
    public static final int ACTION_UP = 1;
    public static final int ACTION_MOVE = 2;
    public static final int ACTION_CANCEL = 3;
    public static MotionEvent obtain(long downTime, long eventTime, int action, float x, float y, int metaState) { return null; }
    public void setSource(int source) {}
    public int getActionMasked() { return 0; }
    public float getX() { return 0f; }
    public float getY() { return 0f; }
    public void recycle() {}
}
