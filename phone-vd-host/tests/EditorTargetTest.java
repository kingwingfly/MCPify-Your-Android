package io.local.vdhost;

import android.graphics.Rect;
import android.os.Bundle;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;
import java.lang.reflect.Method;
import java.util.List;
import java.util.Map;

public class EditorTargetTest {
    private static final String PKG = "test.editor";

    private static final class Node extends AccessibilityNodeInfo {
        int window = 8;
        int top = 10;
        long source = 2;
        int inputType;
        int changeOnRefresh = -1;
        int reads, actions;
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
        public int getInputType() { return inputType; }
        public String getText() { reads++; return "sample text"; }
        public String getContentDescription() { reads++; return "sample label"; }
        public boolean performAction(int action, Bundle params) { actions++; return true; }
        public boolean refresh() {
            if (changeOnRefresh >= 0) inputType = changeOnRefresh;
            return !stale;
        }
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

    private static void passwordTypes() {
        Node root = new Node(), field = new Node();
        root.children = new Node[]{field};
        root.focus = field;
        field.focused = true;
        field.inputType = 1;
        EditorTarget original = new EditorTarget(field);
        Map<String, Object> at = Map.of("left", 0, "right", 9, "top", 10, "bottom", 15);
        // Programmatic unmasking can leave isPassword false on all four types.
        for (int type : new int[]{0x81, 0x91, 0xe1, 0x12}) {
            field.inputType = 1;
            field.changeOnRefresh = type | 0x80000;
            check(EditorTarget.resolve(root, PKG, null) == null);
            check(EditorTarget.resolve(root, PKG, at) == null);
            check(EditorTarget.isPassword(field) && !original.matches(field));
            check(EditorTarget.keyboardTarget(root) == field && EditorTarget.needsKeyboard(root));
        }
        field.changeOnRefresh = -1;
        // Normal numbers and text URIs use the same variation bits as other classes.
        for (int type : new int[]{0, 1, 2, 0x11, 0x20001}) {
            field.inputType = type;
            check(!EditorTarget.isPassword(field) && EditorTarget.resolve(root, PKG, null) == field);
        }
        check(original.matches(field)); // A multiline flag does not change editor identity.
        field.inputType = 2;
        check(!original.matches(field));
        field.password = true;
        check(EditorTarget.isPassword(field) && EditorTarget.resolve(root, PKG, null) == null);
    }

    // Exercise both production paths. Even a discarded getText() would be a read.
    private static void passwordAccess() throws Exception {
        Method serialize = ShellHelper.class.getDeclaredMethod("serializeRec", AccessibilityNodeInfo.class,
                StringBuilder.class, int[].class, int.class, int.class, String.class);
        Method write = ShellHelper.class.getDeclaredMethod("setEditorText",
                AccessibilityNodeInfo.class, String.class, boolean.class);
        serialize.setAccessible(true);
        write.setAccessible(true);
        for (int type : new int[]{1, 0x81, 0x91, 0xe1, 0x12, 0}) {
            Node node = new Node();
            node.inputType = type;
            node.password = type == 0; // Provider reports only the flag.
            boolean ordinary = type == 1;
            StringBuilder tree = new StringBuilder();
            serialize.invoke(null, node, tree, new int[2], 0, -1, PKG);
            check(tree.toString().contains("sample text") == ordinary);
            check(tree.toString().contains("sample label") == ordinary);
            check((boolean) write.invoke(null, node, "replacement", true) == ordinary);
            check((node.reads > 0) == ordinary && (node.actions > 0) == ordinary);
        }
    }

    public static void main(String[] args) throws Exception {
        passwordTypes();
        passwordAccess();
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
        field.source = 11;
        check(EditorTarget.resolve(root, PKG, null) == field);
        root.focus = root;
        root.focused = true;
        root.stale = true;
        check(EditorTarget.resolve(root, PKG, null) == null);
        root.stale = false;
        check(EditorTarget.resolve(root, PKG, null) == field);
        check(EditorTarget.needsKeyboard(root));
        root.children = new Node[]{field, null};
        check(!EditorTarget.needsKeyboard(root) && EditorTarget.resolve(root, PKG, null) == null);
        root.children = new Node[]{field};
        root.password = true;
        check(EditorTarget.resolve(root, PKG, null) == null);
        root.password = false;
        root.focused = false;
        root.focus = null;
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
        check(EditorTarget.needsKeyboard(root));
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
        check(EditorTarget.needsKeyboard(root));
        check(EditorTarget.resolve(root, PKG, null) == null);
        field.password = false;
        field.stale = true;
        check(!EditorTarget.needsKeyboard(root));
        check(EditorTarget.resolve(root, PKG, null) == null);
        System.out.println("Editor identity, IME layout, window isolation and password checks passed");
    }
}
