package android.widget;
import android.content.Context;
import android.graphics.Bitmap;
import android.view.View;
public class ImageView extends View {
    public enum ScaleType { FIT_CENTER, CENTER_CROP }
    public ImageView(Context context) { super(context); }
    public void setImageBitmap(Bitmap bm) {}
    public void setScaleType(ScaleType scaleType) {}
}
