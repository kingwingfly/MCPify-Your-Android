package android.app;
import android.content.Context;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.view.View;
public class Activity extends Context {
    protected void onCreate(Bundle savedInstanceState) {}
    protected void onResume() {}
    protected void onDestroy() {}
    public void setContentView(View view) {}
    public Intent getIntent() { return null; }
    public Uri getReferrer() { return null; }
    public void finish() {}
    public void runOnUiThread(Runnable action) {}
}
