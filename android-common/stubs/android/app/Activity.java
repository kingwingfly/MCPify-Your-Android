package android.app;
import android.content.Context;
import android.content.Intent;
import android.content.res.Configuration;
import android.net.Uri;
import android.os.Bundle;
import android.view.View;
import android.view.Window;
public class Activity extends Context {
    protected void onCreate(Bundle savedInstanceState) {}
    protected void onNewIntent(Intent intent) {}
    protected void onStart() {}
    protected void onResume() {}
    protected void onPause() {}
    protected void onStop() {}
    protected void onDestroy() {}
    public void onConfigurationChanged(Configuration newConfig) {}
    public void onBackPressed() {}
    public android.window.OnBackInvokedDispatcher getOnBackInvokedDispatcher() { return null; }
    public void onPictureInPictureModeChanged(boolean isInPictureInPictureMode, Configuration newConfig) {}
    public void setContentView(View view) {}
    public Window getWindow() { return null; }
    public Intent getIntent() { return null; }
    public Uri getReferrer() { return null; }
    public void finish() {}
    public void finishAndRemoveTask() {}
    public boolean isFinishing() { return false; }
    public boolean isDestroyed() { return false; }
    public void runOnUiThread(Runnable action) {}
    public boolean enterPictureInPictureMode(PictureInPictureParams params) { return false; }
    public void setPictureInPictureParams(PictureInPictureParams params) {}
    public boolean isInPictureInPictureMode() { return false; }
    public boolean isInMultiWindowMode() { return false; }
}
