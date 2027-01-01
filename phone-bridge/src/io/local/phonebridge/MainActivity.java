package io.local.phonebridge;

import android.app.Activity;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.res.Configuration;
import android.content.res.Resources;
import android.graphics.Insets;
import android.net.Uri;
import android.os.Bundle;
import android.os.PersistableBundle;
import android.os.Process;
import android.provider.Settings;
import android.util.Log;
import android.view.View;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.webkit.JavascriptInterface;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.FrameLayout;
import android.window.OnBackInvokedCallback;
import android.window.OnBackInvokedDispatcher;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.Locale;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * Offline system WebView control UI for Prism (io.local.phonebridge).
 * - root flavor:   owner notifications only, no Shizuku or network access.
 * - noroot flavor: Loopback IPC + Shizuku v13 launcher & clipboard pairing helper.
 */
public final class MainActivity extends Activity {
    private static final String TAG = "LocalBridgeUi";
    private static final String BASE_ORIGIN = "https://bridge.local/";
    private static final String KEY_PINNED_THREADS = "pinned_threads";
    private static final String KEY_LANG_MODE = "lang_mode";
    private static final int SUNNY_BG = 0xFFF6F9FF;
    private static final int STARRY_BG = 0xFF0E1422;

    private WebView mWebView;
    private static final int FLAG_SECURE = 0x00002000;
    private volatile int previewGeneration;
    private boolean resumed;
    private String securePreview;
    private final Runnable revealPage = () -> {
        if (mWebView != null) mWebView.setVisibility(View.VISIBLE);
    };
    private String pendingInvitation;
    private boolean pendingReview;
    private String durationRequest;
    private boolean pageReady;

    private void receiveInvitation(Intent intent) {
        if (intent == null) return;
        // The exported Activity handles navigation only.
        if ("android.intent.action.MAIN".equals(intent.getAction())) {
            pendingReview = intent.getBooleanExtra("io.local.phonebridge.REVIEW", false);
            String selected = intent.getStringExtra("io.local.phonebridge.DURATION_REQUEST");
            durationRequest = selected != null && selected.matches("[0-9a-f]{64}") ? selected : null;
            return;
        }
        if (!"android.intent.action.VIEW".equals(intent.getAction())) return;
        String raw = intent.getDataString();
        if (raw != null && raw.length() <= 320 && raw.startsWith("prism-mcp://pair/")) {
            pendingInvitation = raw;
        }
    }

    private void deliverInvitation(WebView view) {
        if (!pageReady) return;
        if (view != null && pendingReview) {
            pendingReview = false;
            String argument = durationRequest == null ? "" : MiniJson.quote(durationRequest);
            durationRequest = null;
            view.evaluateJavascript("if(window.__reviewOperations) window.__reviewOperations(" + argument + ")", null);
        }
        String raw = pendingInvitation;
        if (view == null || raw == null) return;
        pendingInvitation = null;
        view.evaluateJavascript("window.__bridgeInvite(" + MiniJson.quote(raw) + ")", null);
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        receiveInvitation(intent);
        deliverInvitation(mWebView);
    }
    private final ExecutorService mRpcExec = Executors.newSingleThreadExecutor();
    private volatile boolean mCanGoBack = false;
    private boolean mBackCallbackRegistered = false;
    private OnBackInvokedCallback mBackCallback;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        if (savedInstanceState == null) receiveInvitation(getIntent());
        applyInitialSystemBars();
        BridgeApp.ensureIpc(this);
        setupWebView();
    }

    private SharedPreferences uiPrefs() {
        try {
            return getSharedPreferences(BridgeApp.UI_PREFS, MODE_PRIVATE);
        } catch (Throwable t) {
            return null;
        }
    }

    private String sanitizeThemeMode(String raw) {
        if ("light".equals(raw) || "dark".equals(raw) || "system".equals(raw)) {
            return raw;
        }
        return "system";
    }

    private String sanitizeLangMode(String raw) {
        if ("zh".equals(raw) || "en".equals(raw) || "system".equals(raw)) {
            return raw;
        }
        return "system";
    }

    private String getSavedThemeMode() {
        try {
            SharedPreferences sp = uiPrefs();
            return sp != null ? sanitizeThemeMode(sp.getString(BridgeApp.THEME_MODE, "system")) : "system";
        } catch (Throwable t) {
            return "system";
        }
    }

    private String getSavedLangMode() {
        try {
            SharedPreferences sp = uiPrefs();
            return sp != null ? sanitizeLangMode(sp.getString(KEY_LANG_MODE, "system")) : "system";
        } catch (Throwable t) {
            return "system";
        }
    }

    private boolean isSystemDarkMode() {
        try {
            // The Activity can have a package-specific night override. Read the
            // resolved system state, including schedules, before the activity fallback.
            int night = Resources.getSystem().getConfiguration().uiMode & Configuration.UI_MODE_NIGHT_MASK;
            if (night == Configuration.UI_MODE_NIGHT_NO || night == Configuration.UI_MODE_NIGHT_YES) {
                return night == Configuration.UI_MODE_NIGHT_YES;
            }
            return (getResources().getConfiguration().uiMode & Configuration.UI_MODE_NIGHT_MASK)
                    == Configuration.UI_MODE_NIGHT_YES;
        } catch (Throwable ignored) {}
        return false;
    }

    private String getSystemLang() {
        try {
            Locale loc = Locale.getDefault();
            if (loc != null) {
                String lang = loc.getLanguage();
                if (lang != null && lang.toLowerCase(Locale.US).startsWith("zh")) {
                    return "zh";
                }
            }
        } catch (Throwable ignored) {}
        return "en";
    }

    private boolean resolveInitialIsLight() {
        String mode = getSavedThemeMode();
        if ("light".equals(mode)) return true;
        if ("dark".equals(mode)) return false;
        return !isSystemDarkMode();
    }

    private void applyInitialSystemBars() {
        boolean isLight = resolveInitialIsLight();
        int bg = isLight ? SUNNY_BG : STARRY_BG;
        applySystemBarsInternal(isLight, bg, bg);
    }

    private void applySystemBarsInternal(boolean isLight, int statusColor, int navColor) {
        try {
            Window w = getWindow();
            if (w != null) {
                w.setStatusBarColor(statusColor);
                w.setNavigationBarColor(navColor);
                View decor = w.getDecorView();
                if (decor != null) {
                    decor.setBackgroundColor(statusColor);
                    WindowInsetsController wic = decor.getWindowInsetsController();
                    if (wic != null) {
                        int mask = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS
                                | WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS;
                        wic.setSystemBarsAppearance(isLight ? mask : 0, mask);
                    }
                }
            }
            if (mWebView != null) {
                mWebView.setBackgroundColor(statusColor);
            }
        } catch (Throwable ignored) {}
    }

    @Override
    public void onConfigurationChanged(Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        if ("system".equals(getSavedThemeMode())) {
            applyInitialSystemBars();
        }
        if (mWebView != null) {
            mWebView.evaluateJavascript(
                    "if(window.__bridgeConfigChanged){window.__bridgeConfigChanged();}else if(window.__bridgeRefresh){window.__bridgeRefresh();}",
                    null);
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        resumed = true;
        BridgeApp.ensureIpc(this).setStatusListener(() -> runOnUiThread(() -> {
            if (mWebView != null) {
                mWebView.evaluateJavascript("if(window.__bridgeRefresh){window.__bridgeRefresh();}", null);
            }
        }));
        if ("system".equals(getSavedThemeMode())) {
            applyInitialSystemBars();
        }
        if (mWebView != null) {
            mWebView.evaluateJavascript("if(window.__bridgeRefresh){window.__bridgeRefresh();}", null);
        }
    }

    private void updateBackInterceptorUiThread(boolean canGoBack) {
        mCanGoBack = canGoBack;
        try {
            OnBackInvokedDispatcher disp = getOnBackInvokedDispatcher();
            if (disp == null) return;
            if (canGoBack && !mBackCallbackRegistered) {
                if (mBackCallback == null) {
                    mBackCallback = new OnBackInvokedCallback() {
                        @Override
                        public void onBackInvoked() {
                            dispatchWebBack();
                        }
                    };
                }
                disp.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, mBackCallback);
                mBackCallbackRegistered = true;
            } else if (!canGoBack && mBackCallbackRegistered && mBackCallback != null) {
                disp.unregisterOnBackInvokedCallback(mBackCallback);
                mBackCallbackRegistered = false;
            }
        } catch (Throwable ignored) {}
    }

    private void dispatchWebBack() {
        if (mWebView != null) {
            mWebView.evaluateJavascript("if(window.__bridgeHandleBack){window.__bridgeHandleBack();}", null);
        }
    }

    @Override
    public void onBackPressed() {
        if (mCanGoBack && mWebView != null) {
            dispatchWebBack();
            return;
        }
        super.onBackPressed();
    }

    @Override
    protected void onPause() {
        resumed = false;
        ++previewGeneration;
        if (mWebView != null) {
            mWebView.evaluateJavascript("window.__hideTapPreview?.()", null);
        }
        BridgeApp.ensureIpc(this).setStatusListener(null);
        super.onPause();
    }

    @Override
    protected void onDestroy() {
        updateBackInterceptorUiThread(false);
        mRpcExec.shutdownNow();
        if (mWebView != null) {
            mWebView.removeCallbacks(revealPage);
            mWebView.destroy();
            mWebView = null;
        }
        super.onDestroy();
    }

    private void setupWebView() {
        try {
            boolean light = resolveInitialIsLight();
            // Resolve the root palette before WebView parses any CSS. The
            // regular metadata refresh may arrive after the first paint.
            String html = readAssetUtf8("ui.html").replace("__INITIAL_THEME__", light ? "light" : "dark");
            WebView wv = new WebView(this);
            // Keep the themed decor visible while Chromium prepares its first frame.
            // INVISIBLE retains layout so the renderer knows its real viewport.
            wv.setVisibility(View.INVISIBLE);
            wv.setBackgroundColor(light ? SUNNY_BG : STARRY_BG);
            // Match the platform viewport scrollbar to the nested lists in ui.html.
            wv.setScrollbarFadingEnabled(true);
            wv.setScrollBarDefaultDelayBeforeFade(650);
            wv.setScrollBarFadeDuration(200);
            // The local document owns both palettes. Avoid a second darkening pass.
            wv.setForceDarkAllowed(false);
            WebSettings s = wv.getSettings();
            try { s.setAlgorithmicDarkeningAllowed(false); }
            catch (NoSuchMethodError olderWebView) { /* Android 12 */ }
            s.setJavaScriptEnabled(true);
            s.setAllowFileAccess(false);
            s.setAllowContentAccess(false);
            s.setBlockNetworkLoads(true);
            s.setDomStorageEnabled(false);
            s.setDatabaseEnabled(false);

            wv.setWebViewClient(new WebViewClient() {
                @Override
                public void onPageFinished(WebView view, String url) {
                    if (view != mWebView) return;
                    pageReady = true;
                    deliverInvitation(view);
                    // A finished load can still draw an earlier frame. Wait for the
                    // local document's visual state, independently of any daemon RPC.
                    view.postDelayed(revealPage, 1500L); // Broken renderer callback fallback.
                    view.postVisualStateCallback(0L, new WebView.VisualStateCallback() {
                        @Override
                        public void onComplete(long requestId) {
                            if (view != mWebView) return;
                            view.removeCallbacks(revealPage);
                            revealPage.run();
                        }
                    });
                }

                @Override
                public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
                    return true;
                }

                @Override
                public WebResourceResponse shouldInterceptRequest(WebView view, WebResourceRequest request) {
                    Uri u = request != null ? request.getUrl() : null;
                    String scheme = u != null ? u.getScheme() : "";
                    if ("data".equals(scheme) || "about".equals(scheme)) {
                        return null;
                    }
                    Log.i(TAG, "WEBVIEW_BLOCKED_REQ url=" + (u != null ? u.toString() : "null"));
                    return new WebResourceResponse(
                            "text/plain",
                            "utf-8",
                            403,
                            "Blocked Offline",
                            Collections.<String, String>emptyMap(),
                            new ByteArrayInputStream(new byte[0]));
                }
            });

            wv.addJavascriptInterface(new UiJsBridge(), "LocalBridge");
            mWebView = wv;
            // Some WebViews report zero CSS safe-area insets even when the
            // navigation bar covers the center of an action. Give Chromium
            // the usable viewport and pass on only unconsumed insets. The
            // document still draws the top bar behind the status bar.
            FrameLayout viewport = new FrameLayout(this);
            viewport.setOnApplyWindowInsetsListener((view, insets) -> {
                Insets edges = insets.getInsets(WindowInsets.Type.navigationBars()
                        | WindowInsets.Type.displayCutout() | WindowInsets.Type.ime());
                view.setPadding(edges.left, 0, edges.right, edges.bottom);
                return insets.inset(edges.left, 0, edges.right, edges.bottom);
            });
            viewport.addView(wv);
            setContentView(viewport);
            wv.loadDataWithBaseURL(BASE_ORIGIN, html, "text/html", "UTF-8", null);
        } catch (Throwable t) {
            Log.e(TAG, "Failed initializing offline WebView", t);
        }
    }

    private boolean isListenerGrantedInSettings() {
        try {
            String flat = Settings.Secure.getString(getContentResolver(), "enabled_notification_listeners");
            if (flat == null || flat.isEmpty()) return false;
            for (String component : flat.split(":")) {
                if (component.equals("io.local.phonecapture/io.local.phonecapture.CaptureService")
                        || component.equals("io.local.phonecapture/.CaptureService")) return true;
            }
            return false;
        } catch (Throwable t) {
            return false;
        }
    }

    private boolean isVdHostVisibleInstalled() {
        try {
            getPackageManager().getApplicationInfo("io.local.vdhost", 0);
            return true;
        } catch (Throwable t) {
            return false;
        }
    }

    private final class UiJsBridge {
        @JavascriptInterface
        public String getAppMeta() {
            BridgeIpcServer ipc = BridgeApp.ensureIpc(MainActivity.this);
            Map<String, Object> m = new LinkedHashMap<String, Object>();
            m.put("flavor", BuildFlavor.NAME);
            m.put("local_uds", Boolean.valueOf(BuildFlavor.IS_ROOT));
            m.put("owner_controls", BuildFlavor.IS_ROOT || (ipc.isConnected() && "shell".equals(ipc.getLastDaemonMode())));
            m.put("approval_alerts", ipc.approvals.enabled());
            m.put("app_ver", BridgeIpcServer.APP_VERSION);
            m.put("uid", Integer.valueOf(Process.myUid()));
            m.put("listener_granted", Boolean.valueOf(isListenerGrantedInSettings()));
            m.put("vdhost_installed", Boolean.valueOf(isVdHostVisibleInstalled()));
            m.put("ipc_connected", Boolean.valueOf(ipc.isConnected()));
            m.put("daemon_ver", ipc.getLastDaemonVer());
            m.put("daemon_mode", ipc.getLastDaemonMode());
            m.put("system_dark", Boolean.valueOf(isSystemDarkMode()));
            m.put("system_lang", getSystemLang());
            m.put("theme_mode", getSavedThemeMode());
            SharedPreferences prefs = uiPrefs();
            if (prefs != null) {
                m.put("pinned_threads", new java.util.ArrayList<String>(
                        prefs.getStringSet(KEY_PINNED_THREADS, Collections.<String>emptySet())));
            }
            m.put("lang_mode", getSavedLangMode());
            String json = MiniJson.stringify(m);
            Log.i(TAG, "JS_GET_APP_META ipc=" + ipc.isConnected());
            return json;
        }

        @JavascriptInterface
        public void setSystemBarStyle(final boolean isLight, final int statusColor, final int navColor) {
            runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    applySystemBarsInternal(isLight, statusColor, navColor);
                }
            });
        }

        @JavascriptInterface
        public boolean setThreadPinned(String threadId, boolean pinned) {
            if (threadId == null || !threadId.matches("[0-9a-f]{32}")) return false;
            SharedPreferences prefs = uiPrefs();
            if (prefs == null) return false;
            java.util.Set<String> keys = new java.util.HashSet<String>(
                    prefs.getStringSet(KEY_PINNED_THREADS, Collections.<String>emptySet()));
            if (pinned) keys.add(threadId);
            else keys.remove(threadId);
            prefs.edit().putStringSet(KEY_PINNED_THREADS, keys).apply();
            return true;
        }

        @JavascriptInterface
        public void saveUiPrefs(final String themeMode, final String langMode) {
            try {
                SharedPreferences sp = uiPrefs();
                if (sp != null) {
                    SharedPreferences.Editor ed = sp.edit();
                    String theme = themeMode == null || themeMode.isEmpty()
                            ? null : sanitizeThemeMode(themeMode);
                    boolean changed = theme != null && !theme.equals(getSavedThemeMode());
                    if (changed) ed.putString(BridgeApp.THEME_MODE, theme);
                    if (langMode != null && !langMode.isEmpty()) {
                        ed.putString(KEY_LANG_MODE, sanitizeLangMode(langMode));
                    }
                    ed.apply();
                    if (changed) BridgeApp.syncLaunchTheme(MainActivity.this, theme);
                }
            } catch (Throwable t) {
                Log.w(TAG, "saveUiPrefs failed: " + t.getMessage());
            }
        }

        @JavascriptInterface
        public void dismissTapPreview(final String callId) {
            runOnUiThread(() -> {
                if (mWebView == null || !callId.equals(securePreview)) return;
                // The page has detached the image. Wait for the WebView to
                // draw the cleared surface before allowing screenshots again.
                mWebView.postVisualStateCallback(0L, new WebView.VisualStateCallback() {
                    @Override public void onComplete(long id) {
                        if (mWebView == null || !callId.equals(securePreview)) return;
                        securePreview = null;
                        getWindow().clearFlags(FLAG_SECURE);
                    }
                });
            });
        }

        @JavascriptInterface
        public void callRpcAsync(final String callId, final String cmd, final String payloadJson) {
            final boolean preview = "preview_tap".equals(cmd);
            final int generation = previewGeneration;
            mRpcExec.execute(new Runnable() {
                @Override
                public void run() {
                    BridgeIpcServer ipc = BridgeApp.ensureIpc(MainActivity.this);
                    final String respJson = ipc.callUiRpc(cmd, payloadJson);
                    if (!preview) Log.i(TAG, "UI_RPC_DONE cmd=" + cmd + " respLen=" + respJson.length());
                    runOnUiThread(new Runnable() {
                        @Override
                        public void run() {
                            if (mWebView != null) {
                                boolean stale = preview && (!resumed || generation != previewGeneration);
                                if (preview && !stale) {
                                    getWindow().addFlags(FLAG_SECURE);
                                    securePreview = callId;
                                }
                                String js = "window.__bridgeRpcCallback("
                                        + MiniJson.quote(callId) + ","
                                        + MiniJson.quote(stale ? "{\"ok\":false}" : respJson) + ");";
                                mWebView.evaluateJavascript(js, null);
                            }
                        }
                    });
                }
            });
        }

        @JavascriptInterface
        public void setCanGoBack(final boolean canGoBack) {
            runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    updateBackInterceptorUiThread(canGoBack);
                }
            });
        }

        @JavascriptInterface
        public boolean copyTextToClipboard(final String text) {
            if (text == null || text.isEmpty()) return false;
            try {
                ClipboardManager cm = (ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
                if (cm == null) return false;
                cm.setPrimaryClip(ClipData.newPlainText("prism-msg", text));
                return true;
            } catch (Throwable t) {
                Log.w(TAG, "copyTextToClipboard failed: " + t.getMessage());
                return false;
            }
        }

        @JavascriptInterface
        public void openApprovalSettings() {
            openNotificationSettings(getPackageName());
        }

        @JavascriptInterface
        public void openDisplaySettings() {
            openNotificationSettings("io.local.vdhost");
        }

        private void openNotificationSettings(String packageName) {
            runOnUiThread(() -> {
                try {
                    startActivity(new Intent("android.settings.APP_NOTIFICATION_SETTINGS")
                            .putExtra("android.provider.extra.APP_PACKAGE", packageName));
                } catch (RuntimeException unavailable) {
                    Log.w(TAG, "Notification settings unavailable");
                }
            });
        }

        @JavascriptInterface
        public void openListenerSettings() {
            runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    try {
                        Intent intent = new Intent("android.settings.ACTION_NOTIFICATION_LISTENER_SETTINGS");
                        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                        startActivity(intent);
                    } catch (Throwable t) {
                        Log.w(TAG, "Unable to open notification listener settings: " + t.getMessage());
                    }
                }
            });
        }

        @JavascriptInterface
        public void openBatterySettings() {
            runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    try {
                        Intent intent = new Intent("android.settings.APPLICATION_DETAILS_SETTINGS");
                        intent.setData(Uri.parse("package:io.local.phonecapture"));
                        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                        startActivity(intent);
                    } catch (Throwable t) {
                        try {
                            Intent fallback = new Intent("android.settings.IGNORE_BATTERY_OPTIMIZATION_SETTINGS");
                            fallback.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                            startActivity(fallback);
                        } catch (Throwable ignored) {}
                    }
                }
            });
        }

        /** noroot flavor ONLY: copies sensitive pairing secret to clipboard with EXTRA_IS_SENSITIVE=true. */
        @JavascriptInterface
        public boolean copyPairingSecretToClipboard() {
            if (BuildFlavor.IS_ROOT) return false;
            String hex = BridgeApp.ensureIpc(MainActivity.this).getNoRootSecretHex();
            if (hex == null || hex.isEmpty()) return false;
            try {
                ClipboardManager cm = (ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
                if (cm == null) return false;
                ClipData clip = ClipData.newPlainText("prism-pairing-secret", hex);
                if (clip.getDescription() != null) {
                    PersistableBundle extras = new PersistableBundle();
                    extras.putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true);
                    clip.getDescription().setExtras(extras);
                }
                cm.setPrimaryClip(clip);
                return true;
            } catch (Throwable t) {
                Log.w(TAG, "Could not copy the pairing code");
                return false;
            }
        }

        /** noroot flavor ONLY: rotates 64-hex pairing secret. */
        @JavascriptInterface
        public boolean regeneratePairingSecret() {
            if (BuildFlavor.IS_ROOT) return false;
            String hex = BridgeApp.ensureIpc(MainActivity.this).regenerateNoRootSecretHex();
            return hex != null && !hex.isEmpty();
        }

        /** noroot flavor ONLY: external privilege starter status / permission / daemon launch (no-op in root flavor). */
        @JavascriptInterface
        public String getExternalStarterStatus() {
            return NoRootStarterHook.getStatusJson(MainActivity.this);
        }

        @JavascriptInterface
        public boolean requestExternalStarterPermission() {
            return NoRootStarterHook.requestPermission(MainActivity.this);
        }

        @JavascriptInterface
        public void startDaemonExternallyAsync(final String callId) {
            mRpcExec.execute(new Runnable() {
                @Override
                public void run() {
                    final String respJson = NoRootStarterHook.startDaemon(MainActivity.this);
                    runOnUiThread(new Runnable() {
                        @Override
                        public void run() {
                            if (mWebView != null) {
                                String js = "window.__bridgeRpcCallback("
                                        + MiniJson.quote(callId) + ","
                                        + MiniJson.quote(respJson) + ");";
                                mWebView.evaluateJavascript(js, null);
                            }
                        }
                    });
                }
            });
        }
    }

    private String readAssetUtf8(String name) throws IOException {
        InputStream is = getAssets().open(name);
        try {
            ByteArrayOutputStream bos = new ByteArrayOutputStream();
            byte[] buf = new byte[4096];
            int n;
            while ((n = is.read(buf)) > 0) {
                bos.write(buf, 0, n);
            }
            return new String(bos.toByteArray(), StandardCharsets.UTF_8);
        } finally {
            is.close();
        }
    }
}
