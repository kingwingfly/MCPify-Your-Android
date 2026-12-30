package android.inputmethodservice;

import android.view.View;
import android.view.Window;
import android.view.inputmethod.EditorInfo;

/** Compile-only surface for the disposable emulator keyboard. */
public abstract class InputMethodService extends android.content.Context {
    public static class Insets {
        public int contentTopInsets;
        public int visibleTopInsets;
    }
    public void onComputeInsets(Insets insets) {}
    public void onFinishInput() {}
    public android.view.inputmethod.InputConnection getCurrentInputConnection() { return null; }
    public void onStartInput(EditorInfo editor, boolean restarting) {}
    public boolean onEvaluateInputViewShown() { return false; }
    public boolean onEvaluateFullscreenMode() { return false; }
    public void onConfigureWindow(Window window, boolean fullscreen, boolean candidatesOnly) {}
    public View onCreateInputView() { return null; }
    public EditorInfo getCurrentInputEditorInfo() { return null; }
    public void requestShowSelf(int flags) {}
}
