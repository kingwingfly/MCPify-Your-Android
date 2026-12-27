package io.local.phonecapture;

import android.content.Context;
import android.os.PowerManager;
import android.util.Log;
import io.local.phonebridge.MiniJson;
import io.local.phonemcp.PeerIpc;
import java.io.File;
import java.util.*;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/** Android event adapter. Only authenticated daemon decisions can dismiss a notification. */
public final class CaptureIpc extends PeerIpc {
    public static final int LOOPBACK_PORT = 18767;
    private static final String TAG = "PhoneCapture";
    private final Context context;
    private final ShareQueue mShares;
    private final ExecutorService work = Executors.newSingleThreadExecutor();
    enum Delivery { STORED, QUEUED, FAILED }

    public CaptureIpc(Context context) {
        super(context, "capture", LOOPBACK_PORT);
        this.context = context;
        mShares = new ShareQueue(new File(context.getFilesDir(), "share_queue.jsonl"));
    }

    @Override protected void connected() {
        work.execute(() -> {
            drainShareQueue();
            publishStatus();
            CaptureService.triggerSyncActive();
        });
    }

    @Override protected void receive(String type, Map<String, Object> message) {
        if (!"clear_share_queue".equals(type)) return;
        String id = MiniJson.getString(message, "req_id");
        if (id == null) return;
        work.execute(() -> {
            Map<String,Object> ack = new LinkedHashMap<>();
            ack.put("type", "share_queue_cleared");
            ack.put("req_id", id);
            ack.put("ok", mShares.clear());
            publishStatus();
            send(ack);
        });
    }

    public void statusChanged() { work.execute(this::publishStatus); }

    private void publishStatus() {
        if (!isConnected()) return;
        PowerManager pm = (PowerManager)context.getSystemService(Context.POWER_SERVICE);
        Map<String,Object> status = new LinkedHashMap<>();
        status.put("type", "capture_status");
        status.put("listener_connected", CaptureService.isConnected());
        status.put("battery_opt_ignored", pm != null && pm.isIgnoringBatteryOptimizations(context.getPackageName()));
        int count = -1;
        try { count = mShares.load().size(); } catch (Exception ignored) {}
        status.put("queued_shares", count);
        send(status);
    }

    public Map<String,Object> sendNotifPosted(Map<String,Object> payload, long timeoutMs) {
        return request(MiniJson.getString(payload, "req_id"), MiniJson.stringify(payload), timeoutMs);
    }

    /**
     * Submits an Android Share Intent.
     * Acknowledged delivery or durable encrypted offline storage.
     */
    public Delivery submitShareOrQueue(String sourcePkg, String title, String text, String url, long sharedAtMs) {
        String reqId = nextReqId("s");
        Map<String, Object> msg = new LinkedHashMap<String, Object>();
        msg.put("type", "share_ingested");
        msg.put("req_id", reqId);
        msg.put("source_pkg", sourcePkg != null ? sourcePkg : "");
        msg.put("title", (title != null && !title.isEmpty()) ? title : null);
        msg.put("text", text != null ? text : "");
        msg.put("url", (url != null && !url.isEmpty()) ? url : null);
        msg.put("shared_at_ms", Long.valueOf(sharedAtMs));
        String json = MiniJson.stringify(msg);

        if (isConnected()) {
            Map<String, Object> resp = request(reqId, json, 2500L);
            if (resp != null && MiniJson.getBool(resp, "ok", false)) {
                return Delivery.STORED;
            }
        }
        try {
            mShares.append(json);
            work.execute(() -> { drainShareQueue(); publishStatus(); });
            return Delivery.QUEUED;
        } catch (Exception e) {
            Log.e(TAG, "Could not save offline share");
            return Delivery.FAILED;
        }
    }

    private void drainShareQueue() {
        try {
            while (isConnected()) {
                List<String> lines = mShares.load();
                if (lines.isEmpty()) break;
                String line = lines.get(0);
                Map<String, Object> obj = MiniJson.parseObject(line);
                String reqId = nextReqId("sq");
                obj.put("req_id", reqId);
                Map<String, Object> resp = request(reqId, MiniJson.stringify(obj), 3000L);
                if (resp == null || !MiniJson.getBool(resp, "ok", false)) break;
                mShares.acknowledge(line);
            }
        } catch (Exception e) {
            Log.e(TAG, "Offline queue unavailable");
        }
    }

}
