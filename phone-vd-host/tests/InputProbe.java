package io.local.prisminputprobe;

import android.app.Activity;
import android.os.Bundle;
import android.view.GestureDetector;
import android.view.MotionEvent;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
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
        EditText field = new EditText(this) {
            @Override public InputConnection onCreateInputConnection(EditorInfo attrs) {
                InputConnection connection = super.onCreateInputConnection(attrs);
                if (connection != null) System.out.println("PRISM_PROBE editorCreated");
                return connection;
            }
        };
        field.setOnTouchListener((v, e) -> {
            if (e.getActionMasked() == MotionEvent.ACTION_UP) System.out.println("PRISM_PROBE editorTapped");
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
