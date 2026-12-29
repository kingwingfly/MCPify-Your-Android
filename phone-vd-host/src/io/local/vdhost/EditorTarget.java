package io.local.vdhost;

import android.graphics.Rect;
import android.text.InputType;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** A window and source node are stable only within one UiAutomation connection.
 * Never retain the node itself, its text, or the position it occupied before IME layout. */
final class EditorTarget {
    private final int window;
    private final long source;
    private final String viewId;
    private final String className;
    private final int inputKind;

    EditorTarget(AccessibilityNodeInfo node) {
        window = node.getWindowId();
        source = node.getSourceNodeId();
        viewId = node.getViewIdResourceName();
        className = String.valueOf(node.getClassName());
        inputKind = inputKind(node);
    }

    boolean matches(AccessibilityNodeInfo node) {
        return window == node.getWindowId() && source == node.getSourceNodeId()
                && Objects.equals(viewId, node.getViewIdResourceName())
                && className.equals(String.valueOf(node.getClassName()))
                && inputKind == inputKind(node);
    }

    private static int inputKind(AccessibilityNodeInfo node) {
        return node.getInputType() & (InputType.TYPE_MASK_CLASS | InputType.TYPE_MASK_VARIATION);
    }

    // TextView can clear isPassword() when the owner reveals a password.
    // The declared input type can veto an edit, never authorize one by itself.
    static boolean isPassword(AccessibilityNodeInfo node) {
        if (node.isPassword()) return true;
        switch (inputKind(node)) {
            case InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD:
            case InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD:
            case InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_WEB_PASSWORD:
            case InputType.TYPE_CLASS_NUMBER | InputType.TYPE_NUMBER_VARIATION_PASSWORD:
                return true;
            default:
                return false;
        }
    }

    // Rank before fetching roots. An input method can cover part of the focused
    // app. Other overlays, missing roots and ambiguous layers must block access.
    static AccessibilityNodeInfo appRoot(List<AccessibilityWindowInfo> windows, int display,
                                          boolean forInput) {
        if (windows == null) return null;
        AccessibilityWindowInfo top = null;
        boolean tied = false;
        for (AccessibilityWindowInfo w : windows) {
            if (w == null || w.getDisplayId() != display || w.getLayer() < 0) return null;
            // The primary display also has non-focused status/navigation bars.
            if (display == 0 && !w.isFocused()) continue;
            if (w.getType() == AccessibilityWindowInfo.TYPE_INPUT_METHOD && !w.isFocused()) continue;
            if (top == null || w.getLayer() > top.getLayer()) {
                top = w;
                tied = false;
            } else if (w.getLayer() == top.getLayer()) {
                tied = true;
            }
        }
        if (top == null || tied || top.getId() < 0 || top.getType() != AccessibilityWindowInfo.TYPE_APPLICATION
                || (!top.isFocused() && (forInput || !top.isActive()))) return null;
        AccessibilityNodeInfo root = top.getRoot();
        return root != null && root.getWindowId() == top.getId() ? root : null;
    }

    static boolean sameRoot(AccessibilityNodeInfo before, AccessibilityNodeInfo after) {
        if (before == null || after == null || before.getPackageName() == null
                || before.getWindowId() < 0 || (int) before.getSourceNodeId() == Integer.MAX_VALUE) return false;
        return belongs(after, before.getPackageName().toString(), before.getWindowId())
                && before.getSourceNodeId() == after.getSourceNodeId();
    }

    // Classify only an unsuccessful initial acquisition. After focus, a
    // missing root always means the previously verified target was lost.
    static String acquisitionFailure(AccessibilityNodeInfo root) {
        if (root == null || (!root.isVisibleToUser() && root.getChildCount() == 0)) {
            return "EDITOR_TREE_UNAVAILABLE";
        }
        return "NO_FOCUSED_EDITOR";
    }

    private static boolean belongs(AccessibilityNodeInfo node, String pkg, int window) {
        return node != null && node.getWindowId() == window
                && pkg.equals(String.valueOf(node.getPackageName()));
    }

    static AccessibilityNodeInfo resolve(AccessibilityNodeInfo root, String pkg,
                                          Map<String, Object> target) {
        return resolve(root, pkg, target, false);
    }

    // A manual keyboard can have a password target. Only report availability
    // to the Bubble. The local text path also needs to veto clipboard fallback.
    static boolean needsKeyboard(AccessibilityNodeInfo root) {
        return keyboardTarget(root) != null;
    }

    static AccessibilityNodeInfo keyboardTarget(AccessibilityNodeInfo root) {
        if (root == null || root.getPackageName() == null) return null;
        return resolve(root, root.getPackageName().toString(), null, true);
    }

    private static AccessibilityNodeInfo resolve(AccessibilityNodeInfo root, String pkg,
                                                 Map<String, Object> target, boolean keyboardOnly) {
        if (root == null || pkg == null || pkg.isEmpty() || root.getWindowId() < 0
                || !belongs(root, pkg, root.getWindowId())) return null;
        AccessibilityNodeInfo node = target == null ? root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT) : null;
        // Some virtual providers identify their non-editable host as the
        // input focus. Accept a single focused child only within that host.
        if (node != null && !node.isEditable()) {
            if (!sameRoot(root, node) || !node.refresh() || !sameRoot(root, node)
                    || node.isEditable() || node.getChildCount() == 0 || isPassword(node) || !node.isVisibleToUser()
                    || !node.isFocused() || !node.isEnabled()) return null;
            node = null;
        }
        if (node == null) {
            // Some providers omit findFocus even though the visible child
            // exposes input focus. A partial or ambiguous walk cannot prove it.
            Search search = new Search();
            search.visit(root, root.getWindowId(), pkg, target, 0);
            node = search.invalid ? null : search.result;
        }
        if (!belongs(node, pkg, root.getWindowId()) || !node.refresh()
                || !belongs(node, pkg, root.getWindowId()) || !node.isVisibleToUser()
                || !node.isEditable() || !node.isEnabled() || (!keyboardOnly && isPassword(node))
                || (int) node.getSourceNodeId() == Integer.MAX_VALUE) return null;
        if (target == null ? !node.isFocused() : !at(node, target)) return null;
        return node;
    }

    private static boolean at(AccessibilityNodeInfo node, Map<String, Object> req) {
        Rect b = new Rect();
        node.getBoundsInScreen(b);
        String id = MiniJson.getString(req, "res_id");
        String actual = node.getViewIdResourceName();
        return b.left == MiniJson.getInt(req, "left", -1) && b.right == MiniJson.getInt(req, "right", -1)
                && b.top == MiniJson.getInt(req, "top", -1) && b.bottom == MiniJson.getInt(req, "bottom", -1)
                && (id == null || id.equals(actual) || (actual != null && actual.endsWith(":id/" + id)));
    }

    private static final class Search {
        int budget = 2000;
        boolean invalid;
        AccessibilityNodeInfo result;

        void visit(AccessibilityNodeInfo node, int window, String pkg, Map<String, Object> req, int depth) {
            if (--budget < 0 || depth > 48 || !belongs(node, pkg, window)) {
                invalid = true;
                return;
            }
            if (node.isEditable() && node.isVisibleToUser()
                    && (req == null ? node.isFocused() : at(node, req))) {
                if (result != null) invalid = true;
                result = node;
            }
            for (int i = 0; !invalid && i < node.getChildCount(); i++) {
                visit(node.getChild(i), window, pkg, req, depth + 1);
            }
        }
    }
}
