package io.local.prismtouchprobe;

import android.app.Activity;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.view.WindowInsets;
import android.widget.EditText;
import android.widget.FrameLayout;

/** Report only inset height, local touch deltas and focus transitions, never editor contents. */
public final class TouchProbe extends Activity {
    private boolean focusedBeforeTap;

    @Override protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        FrameLayout root = new FrameLayout(this);
        root.setBackgroundColor(0xff202028);
        root.setFocusableInTouchMode(true);
        // The first marker stays in the edge-to-edge root. Let Android fit
        // the other three to system bars. No test height is sent to this app.
        root.setOnApplyWindowInsetsListener((v, insets) -> {
            System.out.println("PRISM_INSETS " + insets.getInsets(WindowInsets.Type.statusBars()).top
                    + " " + insets.getInsets(WindowInsets.Type.navigationBars()).bottom);
            return insets;
        });
        target(root, "first", 0xffff00ff, Gravity.TOP, 120, 40, 0, new View(this));
        FrameLayout content = new FrameLayout(this);
        content.setFitsSystemWindows(true);
        root.addView(content, new FrameLayout.LayoutParams(-1, -1));
        target(content, "second", 0xff00ffff, Gravity.TOP, 120, 130, 0, new View(this));
        target(content, "middle", 0xff00ff00, Gravity.CENTER, 96, 0, 0, new View(this));
        target(content, "editor", 0xffffff00, Gravity.BOTTOM | Gravity.CENTER_HORIZONTAL,
                0, 0, 72, new EditText(this));
        setContentView(root);
        root.requestFocus();
    }

    private void target(FrameLayout root, String name, int color, int gravity,
                        int left, int top, int bottom, View view) {
        boolean editor = view instanceof EditText;
        FrameLayout.LayoutParams box = new FrameLayout.LayoutParams(
                editor ? 320 : 64, editor ? 84 : 56, gravity);
        box.setMargins(left, top, 0, bottom);
        view.setBackgroundColor(color);
        if (!editor) view.setFocusableInTouchMode(true);
        view.setOnTouchListener((v, event) -> {
            if (event.getActionMasked() == MotionEvent.ACTION_DOWN) {
                if (editor) focusedBeforeTap = v.isFocused();
                else v.requestFocus();
            } else if (event.getActionMasked() == MotionEvent.ACTION_UP) {
                int dx = Math.round(event.getX() - v.getWidth() / 2f);
                int dy = Math.round(event.getY() - v.getHeight() / 2f);
                System.out.println("PRISM_TOUCH " + name + " " + dx + " " + dy);
                if (editor) {
                    new Handler(Looper.getMainLooper()).postDelayed(() -> {
                        if (v.getWindowToken() == null) return;
                        System.out.println("PRISM_TOUCH focus " + focusedBeforeTap + " " + v.isFocused());
                    }, 450);
                }
            }
            return !editor;
        });
        root.addView(view, box);
    }
}
