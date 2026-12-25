package io.local.vdhost;

import android.app.Activity;
import android.os.Bundle;

/**
 * Zero-Launcher-Icon anchor for Android 17 ShortcutManager.pushDynamicShortcut().
 * Declares ONLY ACTION_MAIN (omitting CATEGORY_LAUNCHER) so io.local.vdhost stays
 * 100% invisible in Launcher3 app drawer while satisfying ShortcutService validation.
 */
public final class DummyMainActivity extends Activity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        VdHostApp.ensureIpc(this);
        finish();
    }
}
