package android.widget;
import android.content.Context;
import android.view.View;
public class TextView extends View {
    public TextView(Context context) { super(context); }
    public void setText(CharSequence text) {}
    public CharSequence getText() { return ""; }
    protected void onTextChanged(CharSequence text, int start, int before, int count) {}
    public void setHint(CharSequence hint) {}
    public void setHintTextColor(int color) {}
    public void setTextColor(int color) {}
    public void setTextSize(float size) {}
    public void setGravity(int gravity) {}
    public void setSingleLine(boolean singleLine) {}
    public void setInputType(int type) {}
    public void setTransformationMethod(android.text.method.TransformationMethod method) {}
}
