package android.webkit;
import android.content.Context;
import android.view.View;
public class WebView extends View {
    public abstract static class VisualStateCallback {
        public abstract void onComplete(long requestId);
    }
    public WebView(Context context) { super(context); }
    public WebSettings getSettings() { return null; }
    public void setWebViewClient(WebViewClient client) {}
    public void addJavascriptInterface(Object object, String name) {}
    public void loadDataWithBaseURL(String baseUrl, String data, String mimeType, String encoding, String historyUrl) {}
    public void evaluateJavascript(String script, ValueCallback<String> resultCallback) {}
    public void postVisualStateCallback(long requestId, VisualStateCallback callback) {}
    public void destroy() {}
}
