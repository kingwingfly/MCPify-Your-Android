package android.view.inputmethod;

import android.text.Editable;
import android.text.Spannable;
import android.view.KeyEvent;
import android.view.View;

public class BaseInputConnection implements InputConnection {
    public BaseInputConnection(View targetView, boolean fullEditor) {}
    public Editable getEditable() { return null; }
    public static int getComposingSpanStart(Spannable text) { return -1; }
    public static int getComposingSpanEnd(Spannable text) { return -1; }
    public static void removeComposingSpans(Spannable text) {}
    public boolean performPrivateCommand(String action, android.os.Bundle data) { return false; }
    public boolean setComposingText(CharSequence text, int newCursorPosition) { return false; }
    public boolean commitText(CharSequence text, int newCursorPosition) { return false; }
    public boolean finishComposingText() { return false; }
    public boolean deleteSurroundingText(int beforeLength, int afterLength) { return false; }
    public boolean deleteSurroundingTextInCodePoints(int beforeLength, int afterLength) { return false; }
    public boolean sendKeyEvent(KeyEvent event) { return false; }
    public boolean performEditorAction(int editorAction) { return false; }
}
