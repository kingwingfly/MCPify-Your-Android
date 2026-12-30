package android.view.inputmethod;
import android.os.IBinder;
import android.view.View;
public final class InputMethodManager {
    public static final int SHOW_IMPLICIT = 1;
    public boolean isActive(View view) { return false; }
    public boolean showSoftInput(View view, int flags) { return false; }
    public boolean hideSoftInputFromWindow(IBinder windowToken, int flags) { return false; }
}
