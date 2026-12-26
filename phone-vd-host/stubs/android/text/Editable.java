package android.text;

public interface Editable extends Spannable {
    Editable delete(int st, int en);
    void clear();

    class Factory {
        public static Factory getInstance() { return null; }
        public Editable newEditable(CharSequence source) { return null; }
    }
}
