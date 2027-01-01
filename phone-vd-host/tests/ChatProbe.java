package io.local.prismchatprobe;

import android.app.Activity;
import android.os.Bundle;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.TextView;
import java.io.File;
import java.io.IOException;
import java.util.concurrent.ThreadLocalRandom;

/** Offline conversation on a disposable AVD. No network, accounts, or persistent text. */
public final class ChatProbe extends Activity {
    private File draft;
    private File sent;
    private EditText editor;

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        draft = new File(getFilesDir(), "draft");
        sent = new File(getFilesDir(), "sent");
    }

    private void mark(File flag) {
        try {
            flag.createNewFile();
        } catch (IOException e) {
            throw new IllegalStateException(e);
        }
    }

    private TextView row(LinearLayout layout, String text, int color) {
        TextView view = new TextView(this);
        view.setTextSize(20);
        view.setTextColor(0xffffffff);
        view.setText(text);
        view.setGravity(17);
        view.setBackgroundColor(color);
        layout.addView(view, new LinearLayout.LayoutParams(-1, 126));
        return view;
    }

    @Override protected void onResume() {
        super.onResume();
        render();
    }

    private void render() {
        boolean primary = getDisplay().getDisplayId() == 0;
        boolean opaque = !primary && !draft.exists() && !sent.exists();
        LinearLayout page = new LinearLayout(this);
        page.setOrientation(LinearLayout.VERTICAL);
        page.setPadding(24, 80, 24, 0);
        page.setBackgroundColor(0xff102a39);
        TextView heading = row(page, "Echo", 0xff204864);
        if (opaque) {
            // An incoming update can change pixels without changing the window,
            // display layout, or daemon input revision.
            heading.setOnClickListener(v -> {
                heading.setBackgroundColor(0xff903d16);
                mark(new File(getFilesDir(), "updated"));
            });
        }
        row(page, "Echo: Ready?", 0xff102a39);
        editor = null;
        if (sent.exists()) {
            row(page, "You: OK  (sent)", 0xff146952);
            row(page, "Receipt " + receipt(), 0xff102a39);
        } else if (primary || opaque) {
            editor = new EditText(this);
            editor.setTextSize(20);
            editor.setHint("Message");
            editor.setSingleLine(true);
            if (opaque) {
                editor.setTextColor(0xffffffff);
                editor.setHintTextColor(0xffffffff);
                editor.setBackgroundColor(0xff325363);
                editor.setOnTouchListener((v, e) -> {
                    if (e.getActionMasked() == android.view.MotionEvent.ACTION_UP) {
                        File tap = new File(getFilesDir(), "editor-tapped");
                        if (tap.exists()) mark(new File(getFilesDir(), "repeated-tap"));
                        mark(tap);
                    }
                    return false;
                });
            }
            page.addView(editor, new LinearLayout.LayoutParams(-1, 126));
        } else {
            row(page, "Draft: OK", 0xff325363);
        }
        TextView send = row(page, "Send", 0xff1869af);
        send.setOnClickListener(v -> {
            if (sent.exists()) {
                mark(new File(getFilesDir(), "duplicate"));
            } else if (hasDraft()) {
                mark(sent);
                render();
            } else {
                mark(new File(getFilesDir(), "empty"));
            }
        });
        setContentView(page);
        // Before the owner edits, imitate a chat rendered without accessible controls.
        getWindow().getDecorView().setImportantForAccessibility(opaque ? 4 : 0);
    }

    private boolean hasDraft() {
        return draft.exists() || (editor != null && "OK".contentEquals(editor.getText()));
    }

    @Override protected void onPause() {
        if (hasDraft() && !sent.exists()) mark(draft);
        super.onPause();
    }

    // A different receipt per run proves the old pre-handoff frame wasn't reused.
    private String receipt() {
        String[] files = getFilesDir().list();
        if (files != null) for (String name : files) {
            if (name.startsWith("receipt-")) return name.substring(8);
        }
        String number = Integer.toString(ThreadLocalRandom.current().nextInt(100000, 1000000));
        mark(new File(getFilesDir(), "receipt-" + number));
        return number;
    }
}
