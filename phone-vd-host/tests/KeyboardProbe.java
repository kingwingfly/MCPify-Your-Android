package io.local.prisminputprobe;

import android.inputmethodservice.InputMethodService;
import android.os.Handler;
import android.os.Looper;
import android.view.Gravity;
import android.view.View;
import android.view.Window;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.widget.FrameLayout;

import static android.view.ViewGroup.LayoutParams.MATCH_PARENT;

/** A blank, height-changing panel for the disposable AOSP guest. No keys or text access. */
public final class KeyboardProbe extends InputMethodService {
    private static final int MAX_HEIGHT = 880;
    private static final int NORMAL_HEIGHT = 720;
    private int height;

    // A fixed, empty signal lets the synthetic editors prove which one actually
    // receives IME traffic. Never keep an InputConnection across callbacks.
    static final String PING = "io.local.prismimeprobe.PING";
    private final Handler handler = new Handler(Looper.getMainLooper());
    private int remainingSignals;

    private static boolean optedIn(EditorInfo editor) {
        return editor != null && PING.equals(editor.privateImeOptions)
                && ("io.local.prisminputprobe".equals(editor.packageName)
                    || "io.local.prismprimaryprobe".equals(editor.packageName));
    }

    private final Runnable signal = new Runnable() {
        @Override public void run() {
            if (!optedIn(getCurrentInputEditorInfo())) return;
            InputConnection current = getCurrentInputConnection();
            if (current != null) current.performPrivateCommand(PING, null);
            if (--remainingSignals > 0) handler.postDelayed(this, 200);
        }
    };

    @Override public void onFinishInput() {
        handler.removeCallbacks(signal);
        super.onFinishInput();
    }

    private static boolean isDisplay(EditorInfo editor) {
        return editor != null && "io.local.vdhost".equals(editor.packageName);
    }

    @Override public boolean onEvaluateInputViewShown() { return true; }
    @Override public boolean onEvaluateFullscreenMode() { return false; }

    @Override public void onConfigureWindow(Window window, boolean fullscreen, boolean candidatesOnly) {
        super.onConfigureWindow(window, fullscreen, candidatesOnly);
        window.getDecorView().setBackgroundColor(0);
    }

    @Override public void onComputeInsets(Insets insets) {
        super.onComputeInsets(insets);
        insets.contentTopInsets += MAX_HEIGHT - height;
        insets.visibleTopInsets = insets.contentTopInsets;
    }

    @Override public void onStartInput(EditorInfo editor, boolean restarting) {
        super.onStartInput(editor, restarting);
        handler.removeCallbacks(signal);
        if (optedIn(editor)) {
            remainingSignals = 150;
            handler.post(signal);
        }
        if (!isDisplay(editor) || restarting) return;
        // Request a real IME inset independently of whether this AOSP image
        // exposes an accessibility tree for the private display.
        new Handler(Looper.getMainLooper()).postDelayed(() -> {
            if (isDisplay(getCurrentInputEditorInfo())) requestShowSelf(0);
        }, 600);
    }

    @Override public View onCreateInputView() {
        // Keep the window stationary. After rotation the emulator sometimes
        // moves a resized IME window one panel change late.
        FrameLayout frame = new FrameLayout(this);
        frame.addView(new View(this), new FrameLayout.LayoutParams(MATCH_PARENT, MAX_HEIGHT));
        height = NORMAL_HEIGHT;
        View panel = new View(this);
        panel.setBackgroundColor(0xff27b385);
        panel.setOnClickListener(v -> {
            height = height == NORMAL_HEIGHT ? MAX_HEIGHT : NORMAL_HEIGHT;
            v.setBackgroundColor(height == NORMAL_HEIGHT ? 0xff27b385 : 0xff258c76);
            v.setLayoutParams(new FrameLayout.LayoutParams(MATCH_PARENT, height, Gravity.BOTTOM));
        });
        frame.addView(panel, new FrameLayout.LayoutParams(MATCH_PARENT, height, Gravity.BOTTOM));
        return frame;
    }
}
