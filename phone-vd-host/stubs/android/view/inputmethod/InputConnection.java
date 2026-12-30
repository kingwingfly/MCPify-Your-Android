package android.view.inputmethod;

import android.view.KeyEvent;

public interface InputConnection {
    boolean performPrivateCommand(String action, android.os.Bundle data);
    boolean setComposingText(CharSequence text, int newCursorPosition);
    boolean commitText(CharSequence text, int newCursorPosition);
    boolean finishComposingText();
    boolean deleteSurroundingText(int beforeLength, int afterLength);
    boolean deleteSurroundingTextInCodePoints(int beforeLength, int afterLength);
    boolean sendKeyEvent(KeyEvent event);
    boolean performEditorAction(int editorAction);
}
