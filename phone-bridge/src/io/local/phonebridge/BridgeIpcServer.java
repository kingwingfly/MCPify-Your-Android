package io.local.phonebridge;

import android.content.Context;
import io.local.phonemcp.PeerIpc;
import java.util.*;

/** Management UI only. No notification listener, share receiver or offline event storage. */
public final class BridgeIpcServer extends PeerIpc {
    final ApprovalNotifications approvals;
    private final byte[] processKey = new byte[32];
    private volatile Runnable mStatusListener;

    public BridgeIpcServer(Context context) {
        super(context, "bridge", 18765);
        if (!BuildFlavor.IS_ROOT) new java.security.SecureRandom().nextBytes(processKey);
        approvals = new ApprovalNotifications(context);
    }

    // Only the shell-only Binder call can read this process-local factor.
    // Neither the WebView nor the pairing clipboard ever receives it.
    String processKeyHex() { return toHex(processKey); }

    @Override protected byte[] bindShellKey(byte[] pairing) throws Exception {
        return io.local.phonemcp.ShellSession.managerKey(pairing, processKey);
    }

    public void setStatusListener(Runnable listener) { mStatusListener = listener; }

    void changed() {
        Runnable listener = mStatusListener;
        if (listener != null) listener.run();
    }

    @Override protected void connected() { changed(); }
    @Override protected void disconnected() {
        approvals.update(null);
        changed();
    }
    @Override protected void receive(String type, Map<String, Object> message) {
        if ("approval_changed".equals(type)) {
            approvals.update(MiniJson.getList(message, "operations"),
                    Boolean.TRUE.equals(message.get("pairing_pending")));
        }
        if ("vd_state_event".equals(type) || "capture_changed".equals(type)
                || "approval_changed".equals(type)) changed();
    }

    private static final Set<String> ALLOWED_UI_CMDS = Collections.unmodifiableSet(new HashSet<String>(Arrays.asList(
            "get_status",
            "pair_agent", "inspect_wifi", "preview_tap", "start_lan", "stop_lan", "rotate_server", "set_agent_policy", "set_retention",
            "list_agents", "list_launcher_apps", "manage_app_policies", "manage_subscriptions", "set_inbox_read",
            "list_approval_history", "clear_approval_history",
            "decide_operation", "end_temporary_grants", "list_temporary_grants", "end_temporary_connection",
            "decide_agent",
            "set_kill_switch",
            "list_rules",
            "upsert_rule",
            "delete_rule",
            "submit_inbox_note",
            "clear_queued_shares",
            "destroy_vd",
            "open_desktop_preview",
            "list_inbox",
            "delete_event",
            "clear_inbox"
    )));

    /** Executes an allowlisted WebView ui_rpc call against phone-mcpd. */
    public String callUiRpc(String cmd, String payloadJson) {
        if (cmd == null || !ALLOWED_UI_CMDS.contains(cmd)) {
            return "{\"ok\":false,\"error\":\"disallowed_cmd\"}";
        }
        if ("upsert_rule".equals(cmd) && payloadJson != null) {
            try {
                Map<String, Object> p = MiniJson.parseObject(payloadJson);
                String pkg = MiniJson.getString(p, "package");
                if (pkg != null && HardDenyList.isBlocked(pkg)) {
                    return "{\"ok\":false,\"error\":\"blocked_sensitive_package\"}";
                }
            } catch (Throwable ignored) {}
        }
        if (!isConnected()) {
            return "{\"ok\":false,\"error\":\"daemon_disconnected\"}";
        }
        String reqId = nextReqId("u");
        Map<String, Object> msg = new LinkedHashMap<String, Object>();
        msg.put("type", "ui_rpc");
        msg.put("req_id", reqId);
        msg.put("cmd", cmd);
        msg.put("payload", new MiniJson.RawJson(payloadJson != null && !payloadJson.trim().isEmpty() ? payloadJson : "{}"));
        boolean slow = "pair_agent".equals(cmd) || "inspect_wifi".equals(cmd) || "start_lan".equals(cmd)
                || "preview_tap".equals(cmd) || "decide_operation".equals(cmd);
        Map<String, Object> resp = request(reqId, MiniJson.stringify(msg), slow ? 12000L : 5000L);
        if (resp == null) {
            return "{\"ok\":false,\"error\":\"rpc_timeout\"}";
        }
        return MiniJson.stringify(resp);
    }

}
