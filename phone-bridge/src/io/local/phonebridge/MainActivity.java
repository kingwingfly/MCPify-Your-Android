package io.local.phonebridge;

import android.app.Activity;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.os.PersistableBundle;
import android.os.PowerManager;
import android.os.Process;
import android.provider.Settings;
import android.util.Log;
import android.view.View;
import android.view.Window;
import android.view.WindowInsetsController;
import android.webkit.JavascriptInterface;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * Offline system WebView control UI for Prism (io.local.phonebridge).
 * - root flavor:   ZERO permissions, ZERO Shizuku bytecode, ZERO external network access.
 * - noroot flavor: Loopback IPC + Shizuku v13 launcher & clipboard pairing helper.
 */
public final class MainActivity extends Activity {
    private static final String TAG = "LocalBridgeUi";
    private static final String BASE_ORIGIN = "https://bridge.local/";
    private static final int OBSIDIAN_BG = 0xFF090D16;

    private WebView mWebView;
    private final ExecutorService mRpcExec = Executors.newSingleThreadExecutor();

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        configureObsidianWindow();
        BridgeApp.ensureIpc(this);
        setupWebView();
    }

    private void configureObsidianWindow() {
        try {
            Window w = getWindow();
            if (w != null) {
                w.setStatusBarColor(OBSIDIAN_BG);
                w.setNavigationBarColor(OBSIDIAN_BG);
                View decor = w.getDecorView();
                if (decor != null) {
                    decor.setBackgroundColor(OBSIDIAN_BG);
                    WindowInsetsController wic = decor.getWindowInsetsController();
                    if (wic != null) {
                        wic.setSystemBarsAppearance(
                                0,
                                WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS
                                        | WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS);
                    }
                }
            }
        } catch (Throwable ignored) {}
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (mWebView != null) {
            mWebView.evaluateJavascript("if(window.__bridgeRefresh){window.__bridgeRefresh();}", null);
        }
    }

    @Override
    protected void onDestroy() {
        mRpcExec.shutdownNow();
        if (mWebView != null) {
            mWebView.destroy();
            mWebView = null;
        }
        super.onDestroy();
    }

    private void setupWebView() {
        try {
            String html = readAssetUtf8("ui.html");
            WebView wv = new WebView(this);
            wv.setBackgroundColor(OBSIDIAN_BG);
            WebSettings s = wv.getSettings();
            s.setJavaScriptEnabled(true);
            s.setAllowFileAccess(false);
            s.setAllowContentAccess(false);
            s.setBlockNetworkLoads(true);
            s.setDomStorageEnabled(false);
            s.setDatabaseEnabled(false);

            wv.setWebViewClient(new WebViewClient() {
                @Override
                public void onPageFinished(WebView view, String url) {
                    Log.i(TAG, "WEBVIEW_PAGE_FINISHED url=" + url);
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
            wv.loadDataWithBaseURL(BASE_ORIGIN, html, "text/html", "UTF-8", null);
            mWebView = wv;
            setContentView(wv);
        } catch (Throwable t) {
            Log.e(TAG, "Failed initializing offline WebView", t);
        }
    }

    private boolean isListenerGrantedInSettings() {
        try {
            String flat = Settings.Secure.getString(getContentResolver(), "enabled_notification_listeners");
            if (flat == null || flat.isEmpty()) return false;
            String expected = new ComponentName(this, BridgeNotificationService.class).flattenToString();
            String shortExpected = getPackageName() + "/.BridgeNotificationService";
            return flat.contains(expected) || flat.contains(shortExpected);
        } catch (Throwable t) {
            return false;
        }
    }

    private boolean isBatteryOptimizationIgnored() {
        try {
            PowerManager pm = (PowerManager) getSystemService(Context.POWER_SERVICE);
            return pm != null && pm.isIgnoringBatteryOptimizations(getPackageName());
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
            m.put("app_ver", BridgeIpcServer.APP_VERSION);
            m.put("uid", Integer.valueOf(Process.myUid()));
            m.put("listener_granted", Boolean.valueOf(isListenerGrantedInSettings()));
            m.put("listener_connected", Boolean.valueOf(BridgeNotificationService.isConnected()));
            m.put("battery_opt_ignored", Boolean.valueOf(isBatteryOptimizationIgnored()));
            m.put("vdhost_installed", Boolean.valueOf(isVdHostVisibleInstalled()));
            m.put("ipc_connected", Boolean.valueOf(ipc.isConnected()));
            m.put("daemon_ver", ipc.getLastDaemonVer());
            m.put("daemon_mode", ipc.getLastDaemonMode());
            m.put("queued_shares", Integer.valueOf(ipc.getQueuedShareCount()));
            String json = MiniJson.stringify(m);
            Log.i(TAG, "JS_GET_APP_META ipc=" + ipc.isConnected() + " listener=" + BridgeNotificationService.isConnected());
            return json;
        }

        @JavascriptInterface
        public void callRpcAsync(final String callId, final String cmd, final String payloadJson) {
            mRpcExec.execute(new Runnable() {
                @Override
                public void run() {
                    BridgeIpcServer ipc = BridgeApp.ensureIpc(MainActivity.this);
                    final String respJson = ipc.callUiRpc(cmd, payloadJson);
                    Log.i(TAG, "UI_RPC_DONE cmd=" + cmd + " respLen=" + respJson.length());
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

        @JavascriptInterface
        public String queueNoteLocal(String title, String text) {
            BridgeIpcServer ipc = BridgeApp.ensureIpc(MainActivity.this);
            boolean sentNow = ipc.submitShareOrQueue(
                    getPackageName(),
                    title != null ? title : "",
                    text != null ? text : "",
                    "",
                    System.currentTimeMillis());
            return "{\"ok\":true,\"delivered_immediately\":" + sentNow + ",\"queued_shares\":" + ipc.getQueuedShareCount() + "}";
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
                        Intent intent = new Intent("android.settings.IGNORE_BATTERY_OPTIMIZATION_SETTINGS");
                        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                        startActivity(intent);
                    } catch (Throwable t) {
                        try {
                            Intent fallback = new Intent("android.settings.APPLICATION_DETAILS_SETTINGS");
                            fallback.setData(Uri.parse("package:" + getPackageName()));
                            fallback.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                            startActivity(fallback);
                        } catch (Throwable ignored) {}
                    }
                }
            });
        }

        /** noroot flavor ONLY: reveals current 64-hex pairing secret. */
        @JavascriptInterface
        public String revealPairingSecret() {
            if (BuildFlavor.IS_ROOT) return "";
            String hex = BridgeApp.ensureIpc(MainActivity.this).getNoRootSecretHex();
            return hex != null ? hex : "";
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
                Log.w(TAG, "copyPairingSecretToClipboard failed: " + t.getMessage());
                return false;
            }
        }

        /** noroot flavor ONLY: rotates 64-hex pairing secret. */
        @JavascriptInterface
        public String regeneratePairingSecret() {
            if (BuildFlavor.IS_ROOT) return "";
            String hex = BridgeApp.ensureIpc(MainActivity.this).regenerateNoRootSecretHex();
            return hex != null ? hex : "";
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
