package android.graphics;
public class Canvas {
    public Canvas(Bitmap bitmap) {}
    public void drawColor(int color) {}
    public void drawRect(RectF rect, Paint paint) {}
    public void drawRoundRect(RectF rect, float rx, float ry, Paint paint) {}
    public void drawCircle(float cx, float cy, float radius, Paint paint) {}
    public void drawLine(float startX, float startY, float stopX, float stopY, Paint paint) {}
    public void drawArc(RectF oval, float startAngle, float sweepAngle, boolean useCenter, Paint paint) {}
    public void drawPath(Path path, Paint paint) {}
}
