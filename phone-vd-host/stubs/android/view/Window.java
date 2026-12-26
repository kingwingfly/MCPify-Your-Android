package android.view;

public abstract class Window {
    public abstract void setStatusBarColor(int color);
    public abstract void setNavigationBarColor(int color);
    public abstract void setSoftInputMode(int mode);
    public abstract View getDecorView();
}
