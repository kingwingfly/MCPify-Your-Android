package android.app;
import android.content.Context;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.view.View;
import android.view.Window;
public class Activity extends Context {
    protected void onCreate(Bundle savedInstanceState) {}
    protected void onResume() {}
    protected void onDestroy() {}
    public void setContentView(View view) {}
    public Window getWindow() { return null; }
    public Intent getIntent() { return null; }
    public Uri getReferrer() { return null; }
    public void finish() {}
    public void runOnUiThread(Runnable action) {}
}
