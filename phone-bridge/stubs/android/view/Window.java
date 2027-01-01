package android.view;

public abstract class Window {
    public abstract void addFlags(int flags);
    public abstract void clearFlags(int flags);
    public abstract void setStatusBarColor(int color);
    public abstract void setNavigationBarColor(int color);
    public abstract View getDecorView();
}
