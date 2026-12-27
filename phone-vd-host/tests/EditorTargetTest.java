package io.local.vdhost;

import android.graphics.Rect;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;
import java.util.List;
import java.util.Map;

public class EditorTargetTest {
    private static final String PKG = "test.editor";

    private static final class Node extends AccessibilityNodeInfo {
        int window = 8;
        int top = 10;
        long source = 2;
        String pkg = PKG;
        boolean focused, password, stale, hidden;
        Node focus;
        Node[] children = {};

        public int getWindowId() { return window; }
        public long getSourceNodeId() { return source; }
        public String getPackageName() { return pkg; }
        public boolean isEditable() { return children.length == 0; }
        public boolean isFocused() { return focused; }
        public boolean isEnabled() { return true; }
        public boolean isVisibleToUser() { return !hidden; }
        public boolean isPassword() { return password; }
        public boolean refresh() { return !stale; }
        public void getBoundsInScreen(Rect r) { r.left = 0; r.right = 9; r.top = top; r.bottom = top + 5; }
        public int getChildCount() { return children.length; }
        public Node getChild(int i) { return children[i]; }
        public Node findFocus(int type) { return focus; }
    }

    private static final class Window extends AccessibilityWindowInfo {
        int layer, type;
        Node root;

        Window(int layer, int type, Node root) {
            this.layer = layer;
            this.type = type;
            this.root = root;
        }
        public int getLayer() { return layer; }
        public int getId() { return 8; }
        public int getDisplayId() { return 4; }
        public boolean isFocused() { return type == TYPE_APPLICATION; }
        public int getType() { return type; }
        public Node getRoot() { return root; }
    }

    private static void check(boolean ok) {
        if (!ok) throw new AssertionError();
    }

    public static void main(String[] args) {
        Node root = new Node(), field = new Node();
        check(EditorTarget.acquisitionFailure(null).equals("EDITOR_TREE_UNAVAILABLE"));
        root.hidden = true;
        check(EditorTarget.acquisitionFailure(root).equals("EDITOR_TREE_UNAVAILABLE"));
        root.children = new Node[]{field};
        check(EditorTarget.acquisitionFailure(root).equals("NO_FOCUSED_EDITOR"));
        root.hidden = false;
        check(EditorTarget.acquisitionFailure(root).equals("NO_FOCUSED_EDITOR"));
        Window app = new Window(0, 1, root), ime = new Window(1, 2, null);
        check(EditorTarget.appRoot(List.of(ime, app), 4, true) == root);
        check(EditorTarget.appRoot(List.of(app, ime), 4, false) == root);
        check(EditorTarget.appRoot(List.of(app), 3, true) == null);
        for (Window other : List.of(new Window(1, 3, root), new Window(0, 1, root),
                                    new Window(1, 1, null))) {
            check(EditorTarget.appRoot(List.of(other, app), 4, true) == null);
        }
        Map<String, Object> at = Map.of("left", 0, "right", 9, "top", 10, "bottom", 15);
        check(EditorTarget.resolve(root, PKG, at) == field);
        check(EditorTarget.resolve(root, PKG, null) == null);
        root.children = new Node[]{field, new Node()};
        check(EditorTarget.resolve(root, PKG, at) == null);
        root.children = new Node[]{field};
        field.focused = true;
        check(EditorTarget.resolve(root, PKG, null) == field);
        Node second = new Node();
        check(EditorTarget.sameRoot(root, second));
        second.source++;
        check(!EditorTarget.sameRoot(root, second));
        second.source--;
        second.window++;
        check(!EditorTarget.sameRoot(root, second));
        second.window--;
        second.pkg = "another.app";
        check(!EditorTarget.sameRoot(root, second));
        second.pkg = PKG;
        second.focused = true;
        root.children = new Node[]{field, second};
        check(EditorTarget.resolve(root, PKG, null) == null);
        root.children = new Node[]{field, null};
        check(EditorTarget.resolve(root, PKG, null) == null);
        root.children = new Node[]{field};
        field.password = true;
        check(EditorTarget.resolve(root, PKG, null) == null);
        field.password = false;
        root.focus = field;
        EditorTarget original = new EditorTarget(field);
        field.top += 90;
        check(EditorTarget.resolve(root, PKG, at) == null);
        check(original.matches(EditorTarget.resolve(root, PKG, null)));
        field.source++;
        check(!original.matches(field));
        field.source--;
        field.window++;
        check(!original.matches(field) && EditorTarget.resolve(root, PKG, null) == null);
        field.window--;
        field.pkg = "other";
        check(EditorTarget.resolve(root, PKG, null) == null);
        field.pkg = PKG;
        field.password = true;
        check(EditorTarget.resolve(root, PKG, null) == null);
        field.password = false;
        field.stale = true;
        check(EditorTarget.resolve(root, PKG, null) == null);
        System.out.println("Editor identity, IME layout, window isolation and password checks passed");
    }
}
