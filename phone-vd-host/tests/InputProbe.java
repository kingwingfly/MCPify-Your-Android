package io.local.prisminputprobe;

import android.app.Activity;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.view.GestureDetector;
import android.view.MotionEvent;
import android.view.View;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;
import android.widget.LinearLayout;

/** Disposable AOSP guest only. Report fixed markers and counts, never editor contents. */
public final class InputProbe extends Activity {
    private long down;
    private int startX;
    private int moves;
    private int crossings;
    private boolean samePointer;
    private long firstMotion;

    @Override protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        LinearLayout pad = new LinearLayout(this);
        pad.setOrientation(LinearLayout.VERTICAL);
        pad.setPadding(0, 100, 0, 0);
        pad.setFocusableInTouchMode(true);
        boolean primary = "io.local.prismprimaryprobe".equals(getPackageName());
        if (primary) io.local.vdhost.PasswordProbe.check(this);
        String marker = primary ? "PRISM_PROBE editorPrimary" : "PRISM_PROBE editor";
        EditText field = new EditText(this) {
            @Override public InputConnection onCreateInputConnection(EditorInfo attrs) {
                InputConnection connection = super.onCreateInputConnection(attrs);
                if (connection != null) {
                    attrs.privateImeOptions = KeyboardProbe.PING;
                    System.out.println(marker + "Created");
                }
                return connection;
            }

            @Override public boolean onPrivateIMECommand(String action, Bundle data) {
                if (!KeyboardProbe.PING.equals(action)) return super.onPrivateIMECommand(action, data);
                System.out.println(marker + "Received");
                return true;
            }
        };
        field.setOnTouchListener((v, e) -> {
            if (e.getActionMasked() == MotionEvent.ACTION_UP) {
                System.out.println(marker + "Tapped");
                // Allow the normal touch handler to focus this editor first.
                new Handler(Looper.getMainLooper()).postDelayed(() -> {
                    if (v.getWindowToken() == null) return;
                    // App-local focus and IME binding can diverge on a private display.
                    if (v.isFocused()) System.out.println(marker + "Focused");
                    InputMethodManager ime = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
                    boolean requested = ime.showSoftInput(v, 0);
                    System.out.println(marker + "Requested");
                    if (requested) System.out.println(marker + "AcceptedRequest");
                    new Handler(Looper.getMainLooper()).postDelayed(() -> {
                        if (v.getWindowToken() != null && v.isFocused()) {
                            System.out.println(marker + (ime.isActive(v) ? "Active" : "Inactive"));
                        }
                    }, 350);
                }, 150);
            }
            return false;
        });
        pad.addView(field, new LinearLayout.LayoutParams(-1, 160));
        GestureDetector detector = new GestureDetector(this, new GestureDetector.SimpleOnGestureListener() {
            @Override public boolean onDown(MotionEvent event) { return true; }
            @Override public boolean onDoubleTapEvent(MotionEvent event) {
                if (event.getActionMasked() == MotionEvent.ACTION_DOWN) {
                    System.out.println("PRISM_PROBE double " + (event.getEventTime() - down));
                }
                return true;
            }
        });
        pad.setOnTouchListener((v, e) -> {
            // Separate from the gesture lanes. The guest can switch to an
            // unlabeled drawing surface and toggle FLAG_SECURE locally.
            if (e.getActionMasked() == MotionEvent.ACTION_UP && e.getY() > 300 && e.getY() < 470) {
                field.setVisibility(View.GONE);
                pad.setBackgroundColor(0xff204864);
                int secure = 0x00002000;
                getWindow().setFlags(e.getX() > 360 ? secure : 0, secure);
            }
            detector.onTouchEvent(e);
            return record(e);
        });
        setContentView(pad);
        pad.requestFocus();
    }

    private boolean record(MotionEvent event) {
        int x = Math.round(event.getX());
        int action = event.getActionMasked();
        if (action == MotionEvent.ACTION_DOWN) {
            down = event.getDownTime();
            moves = crossings = 0;
            firstMotion = 0;
            startX = x;
            samePointer = true;
            System.out.println("PRISM_PROBE down");
        }
        samePointer &= down == event.getDownTime();
        if (action == MotionEvent.ACTION_MOVE || action == MotionEvent.ACTION_UP) {
            if (action == MotionEvent.ACTION_MOVE) moves++;
            if (firstMotion == 0 && Math.abs(x - startX) > 2) {
                firstMotion = event.getEventTime() - down;
            }
            // The fixture alternates between x=130 and x=590..600. Require
            // a full traverse. Small oscillations near a corner do not count.
            if (crossings % 2 == 0 ? x >= 500 : x <= 220) crossings++;
        }
        if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
            String kind = action == MotionEvent.ACTION_UP ? "up" : "cancel";
            System.out.println("PRISM_PROBE " + kind + " " + moves + " " + Math.max(0, crossings - 1)
                    + " " + samePointer + " " + (event.getEventTime() - down) + " " + firstMotion + " " + x);
        }
        return true;
    }
}
