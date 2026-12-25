package io.local.phonebridge;

import android.app.Activity;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.widget.Toast;

import java.util.ArrayList;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * Translucent, noHistory, excludeFromRecents Share Intent receiver.
 * Captures shared URLs / book highlights / notes, delivers to phone-mcpd (or spills atomically
 * to 0600 files/share_queue.jsonl), shows a brief Toast, and finishes in <50ms.
 */
public final class ShareReceiverActivity extends Activity {
    private static final Pattern URL_PATTERN = Pattern.compile("https?://[^\\s<>\"'\\)\\]]+");

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Intent intent = getIntent();
        String action = intent != null ? intent.getAction() : null;

        String title = "";
        String text = "";
        if (Intent.ACTION_SEND.equals(action)) {
            title = firstNonEmpty(
                    cs(intent.getCharSequenceExtra(Intent.EXTRA_SUBJECT)),
                    cs(intent.getCharSequenceExtra(Intent.EXTRA_TITLE)));
            text = cs(intent.getCharSequenceExtra(Intent.EXTRA_TEXT));
        } else if (Intent.ACTION_SEND_MULTIPLE.equals(action)) {
            title = firstNonEmpty(
                    cs(intent.getCharSequenceExtra(Intent.EXTRA_SUBJECT)),
                    cs(intent.getCharSequenceExtra(Intent.EXTRA_TITLE)));
            ArrayList<CharSequence> items = intent.getCharSequenceArrayListExtra(Intent.EXTRA_TEXT);
            if (items != null) {
                StringBuilder sb = new StringBuilder();
                for (int i = 0; i < items.size(); i++) {
                    if (i > 0) sb.append('\n');
                    sb.append(cs(items.get(i)));
                }
                text = sb.toString();
            }
        }

        if (text.isEmpty() && title.isEmpty()) {
            finish();
            return;
        }

        String sourcePkg = "";
        try {
            Uri ref = getReferrer();
            if (ref != null && ref.getHost() != null) {
                sourcePkg = ref.getHost();
            }
        } catch (Throwable ignored) {}

        // Never capture shares originating from hard-blocked sensitive packages
        if (!sourcePkg.isEmpty() && HardDenyList.isBlocked(sourcePkg)) {
            Toast.makeText(this, "Blocked sensitive source", Toast.LENGTH_SHORT).show();
            finish();
            return;
        }

        final String finalSource = sourcePkg;
        final String finalTitle = title;
        final String finalText = text;
        final String finalUrl = extractFirstUrl(text);
        final long nowMs = System.currentTimeMillis();
        final BridgeIpcServer ipc = BridgeApp.ensureIpc(this);

        new Thread(new Runnable() {
            @Override
            public void run() {
                ipc.submitShareOrQueue(finalSource, finalTitle, finalText, finalUrl, nowMs);
            }
        }, "ShareIngestWorker").start();

        Toast.makeText(this, "Saved to Inbox", Toast.LENGTH_SHORT).show();
        finish();
    }

    private static String extractFirstUrl(String text) {
        if (text == null || text.isEmpty()) return "";
        Matcher m = URL_PATTERN.matcher(text);
        return m.find() ? m.group() : "";
    }

    private static String firstNonEmpty(String a, String b) {
        return (a != null && !a.isEmpty()) ? a : (b != null ? b : "");
    }

    private static String cs(CharSequence c) {
        return c == null ? "" : c.toString();
    }
}
