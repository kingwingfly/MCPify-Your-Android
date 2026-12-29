package io.local.vdhost;

import android.content.Context;
import android.text.InputType;
import android.view.accessibility.AccessibilityNodeInfo;
import android.widget.EditText;

/** Run the production classifier against real empty controls on the disposable AVD. */
public final class PasswordProbe {
    public static void check(Context context) {
        EditText field = new EditText(context);
        field.setInputType(InputType.TYPE_CLASS_TEXT);
        if (EditorTarget.isPassword(field.createAccessibilityNodeInfo())) return;
        for (int type : new int[]{
                InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD,
                InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD,
                InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_WEB_PASSWORD,
                InputType.TYPE_CLASS_NUMBER | InputType.TYPE_NUMBER_VARIATION_PASSWORD}) {
            field.setInputType(type);
            if (!EditorTarget.isPassword(field.createAccessibilityNodeInfo())) return;
            field.setTransformationMethod(null);
            AccessibilityNodeInfo revealed = field.createAccessibilityNodeInfo();
            if (!revealed.isEditable() || revealed.isPassword() || !EditorTarget.isPassword(revealed)) return;
        }
        System.out.println("PRISM_PROBE editorPasswordTypes");
    }
}
