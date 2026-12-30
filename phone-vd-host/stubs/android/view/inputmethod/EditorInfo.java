package android.view.inputmethod;

public class EditorInfo {
    public String packageName;
    public String privateImeOptions;
    public static final int IME_ACTION_SEARCH = 0x00000003;
    public static final int IME_FLAG_NO_EXTRACT_UI = 0x10000000;
    public static final int IME_FLAG_NO_FULLSCREEN = 0x02000000;
    public int inputType;
    public int imeOptions;
}
