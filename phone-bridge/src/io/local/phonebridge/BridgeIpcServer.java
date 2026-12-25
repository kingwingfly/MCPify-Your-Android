package io.local.phonebridge;

import android.content.Context;
import android.net.Credentials;
import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.net.LocalSocketAddress;
import android.os.Process;
import android.system.Os;
import android.util.Log;

import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.EOFException;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.io.OutputStreamWriter;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Semaphore;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;

import javax.crypto.Cipher;
import javax.crypto.spec.GCMParameterSpec;
import javax.crypto.spec.SecretKeySpec;

/**
 * Dual-flavor authenticated IPC server implementing Wire Protocol v1:
 *   Frame: [4B u32_be total_len] [1B ver=0x01][1B dir][8B u64_be seq][ciphertext || 16B GCM tag]
 *   IV (12B):  [ver(1B), dir(1B), 0x00, 0x00, seq_be(8B)]
 *   AAD (10B): [ver(1B), dir(1B), seq_be(8B)]
 *   dir: 0x01 = bridge -> daemon, 0x02 = daemon -> bridge
 *
 * - root flavor:   ZERO INTERNET perm; reverse filesystem UDS at files/bridge.sock (0600)
 *                  using 100% public SDK LocalSocket.bind(FILESYSTEM) + LocalServerSocket(fd),
 *                  SO_PEERCRED uid==0, reads daemon-provisioned files/ipc.secret.
 * - noroot flavor: loopback-only 127.0.0.1:18765, rate-limited, self-generates 0600 files/ipc.secret.
 */
public final class BridgeIpcServer {
    private static final String TAG = "LocalBridgeIpc";
    public static final String APP_VERSION = "0.1.0";
    public static final int LOOPBACK_PORT = 18765;

    private static final byte PROTO_VER = 0x01;
    private static final byte DIR_BRIDGE_TO_DAEMON = 0x01;
    private static final byte DIR_DAEMON_TO_BRIDGE = 0x02;
    private static final int MIN_FRAME_LEN = 26; // 10B header + 16B GCM tag
    private static final int MAX_FRAME_LEN = 1_048_576;
    private static final int HANDSHAKE_TIMEOUT_MS = 5000;
    private static final int MAX_CONCURRENT_HANDSHAKES = 4;

    private static final Set<String> ALLOWED_UI_CMDS = Collections.unmodifiableSet(new HashSet<String>(Arrays.asList(
            "get_status",
            "set_kill_switch",
            "list_rules",
            "upsert_rule",
            "delete_rule",
            "submit_inbox_note",
            "get_vd_frame",
            "destroy_vd"
    )));

    private final Context mContext;
    private final File mFilesDir;
    private final File mSecretFile;
    private final File mSockFile;
    private final File mShareQueueFile;
    private final Object mQueueLock = new Object();
    private final Object mRateLock = new Object();
    private final AtomicLong mReqSeq = new AtomicLong(1);
    private final Semaphore mHandshakePermits = new Semaphore(MAX_CONCURRENT_HANDSHAKES);
    private final ExecutorService mHandshakeExec = Executors.newFixedThreadPool(MAX_CONCURRENT_HANDSHAKES);
    private final ExecutorService mSessionExec = Executors.newFixedThreadPool(2);
    private final ExecutorService mBgExec = Executors.newFixedThreadPool(2);

    private volatile boolean mRunning = false;
    private volatile Session mActiveSession;
    private volatile String mLastDaemonVer = "";
    private volatile String mLastDaemonMode = "";

    // Retain strong ref to bound LocalSocket so GC/CloseGuard cannot close the listening FD.
    private LocalSocket mBindSocket;
    private LocalServerSocket mUdsServer;
    private ServerSocket mTcpServer;

    // Rate-limit tracking for noroot 127.0.0.1 listener
    private final long[] mFailTimestamps = new long[10];
    private int mFailCursor = 0;

    public interface DecisionHandler {
        void onNotifDecision(String key, String action);
    }

    public interface VdStateListener {
        void onVdStateEvent(Map<String, Object> msg);
        void onDaemonDisconnected();
    }

    private volatile DecisionHandler mDecisionHandler;
    private volatile VdStateListener mVdStateListener;

    public BridgeIpcServer(Context context) {
        mContext = context;
        mFilesDir = context.getFilesDir();
        mSecretFile = new File(mFilesDir, "ipc.secret");
        mSockFile = new File(mFilesDir, "bridge.sock");
        mShareQueueFile = new File(mFilesDir, "share_queue.jsonl");
    }

    public void setDecisionHandler(DecisionHandler handler) {
        mDecisionHandler = handler;
    }

    public void setVdStateListener(VdStateListener listener) {
        mVdStateListener = listener;
    }

    public boolean isConnected() {
        Session s = mActiveSession;
        return s != null && s.isAlive();
    }

    public String getLastDaemonVer() {
        return mLastDaemonVer;
    }

    public String getLastDaemonMode() {
        return mLastDaemonMode;
    }

    public int getQueuedShareCount() {
        synchronized (mQueueLock) {
            if (!mShareQueueFile.exists()) return 0;
            int count = 0;
            BufferedReader br = null;
            try {
                br = new BufferedReader(new InputStreamReader(new FileInputStream(mShareQueueFile), StandardCharsets.UTF_8));
                String line;
                while ((line = br.readLine()) != null) {
                    if (!line.trim().isEmpty()) count++;
                }
            } catch (IOException ignored) {
            } finally {
                closeQuiet(br);
            }
            return count;
        }
    }

    public synchronized void start() {
        if (mRunning) return;
        mRunning = true;
        if (!BuildFlavor.IS_ROOT) {
            ensureNoRootSecret();
        }
        Thread acceptThread = new Thread(new Runnable() {
            @Override
            public void run() {
                if (BuildFlavor.IS_ROOT) {
                    runRootAcceptLoop();
                } else {
                    runNoRootAcceptLoop();
                }
            }
        }, "LocalBridgeAccept");
        acceptThread.setDaemon(true);
        acceptThread.start();
    }

    /** noroot flavor ONLY: returns 64-char hex secret for pairing UI. */
    public String getNoRootSecretHex() {
        if (BuildFlavor.IS_ROOT) return null;
        ensureNoRootSecret();
        try {
            byte[] key = loadSecretKey();
            return toHex(key);
        } catch (IOException e) {
            Log.e(TAG, "Failed reading noroot secret", e);
            return null;
        }
    }

    /** noroot flavor ONLY: rotates 32-byte secret and disconnects current peer. */
    public String regenerateNoRootSecretHex() {
        if (BuildFlavor.IS_ROOT) return null;
        String hex = generateAndWriteSecret();
        Session prev = mActiveSession;
        mActiveSession = null;
        if (prev != null) prev.close();
        Log.i(TAG, "Regenerated noroot pairing secret");
        return hex;
    }

    private void ensureNoRootSecret() {
        if (mSecretFile.exists()) {
            try {
                loadSecretKey();
                return;
            } catch (IOException ignored) {}
        }
        generateAndWriteSecret();
    }

    private String generateAndWriteSecret() {
        byte[] raw = new byte[32];
        new SecureRandom().nextBytes(raw);
        String hex = toHex(raw);
        File tmp = new File(mFilesDir, "ipc.secret.tmp");
        FileOutputStream fos = null;
        try {
            mFilesDir.mkdirs();
            fos = new FileOutputStream(tmp);
            fos.write(hex.getBytes(StandardCharsets.UTF_8));
            fos.flush();
            fos.getFD().sync();
            fos.close();
            fos = null;
            Os.chmod(tmp.getAbsolutePath(), 0600);
            if (!tmp.renameTo(mSecretFile)) {
                throw new IOException("Atomic rename failed for ipc.secret");
            }
            Os.chmod(mSecretFile.getAbsolutePath(), 0600);
            return hex;
        } catch (Exception e) {
            Log.e(TAG, "Failed writing ipc.secret", e);
            return null;
        } finally {
            closeQuiet(fos);
        }
    }

    private void runRootAcceptLoop() {
        while (mRunning) {
            try {
                mFilesDir.mkdirs();
                if (mSockFile.exists()) {
                    mSockFile.delete();
                }
                String path = mSockFile.getAbsolutePath();
                mBindSocket = new LocalSocket();
                mBindSocket.bind(new LocalSocketAddress(path, LocalSocketAddress.Namespace.FILESYSTEM));
                Os.chmod(path, 0600);
                mUdsServer = new LocalServerSocket(mBindSocket.getFileDescriptor());
                Log.i(TAG, "Root reverse UDS listening at " + path);

                while (mRunning) {
                    final LocalSocket client = mUdsServer.accept();
                    try {
                        Credentials creds = client.getPeerCredentials();
                        if (creds == null || creds.getUid() != 0) {
                            Log.w(TAG, "Rejecting non-root UDS peer uid=" + (creds != null ? creds.getUid() : -1));
                            closeQuiet(client);
                            continue;
                        }
                        if (!mHandshakePermits.tryAcquire()) {
                            Log.w(TAG, "Handshake semaphore exhausted; rejecting UDS peer");
                            closeQuiet(client);
                            continue;
                        }
                        try {
                            client.setSoTimeout(HANDSHAKE_TIMEOUT_MS);
                            byte[] key = loadSecretKey();
                            spawnSession(
                                    client.getInputStream(),
                                    client.getOutputStream(),
                                    client,
                                    key,
                                    "uds:uid=0:pid=" + creds.getPid(),
                                    new Runnable() {
                                        @Override
                                        public void run() {
                                            try { client.setSoTimeout(0); } catch (IOException ignored) {}
                                        }
                                    });
                        } catch (Throwable inner) {
                            mHandshakePermits.release();
                            throw inner;
                        }
                    } catch (Throwable t) {
                        Log.w(TAG, "Failed accepting root UDS client: " + t.getMessage());
                        closeQuiet(client);
                    }
                }
            } catch (Throwable t) {
                Log.e(TAG, "Root UDS accept loop error; retrying in 2s", t);
                closeQuiet(mUdsServer);
                closeQuiet(mBindSocket);
                mUdsServer = null;
                mBindSocket = null;
                sleepQuiet(2000);
            }
        }
    }

    private void runNoRootAcceptLoop() {
        while (mRunning) {
            try {
                mTcpServer = new ServerSocket(LOOPBACK_PORT, 4, InetAddress.getByName("127.0.0.1"));
                Log.i(TAG, "NoRoot loopback server listening at 127.0.0.1:" + LOOPBACK_PORT);
                while (mRunning) {
                    final Socket client = mTcpServer.accept();
                    if (isRateLimited()) {
                        Log.w(TAG, "Rate-limiting loopback peer");
                        closeQuiet(client);
                        sleepQuiet(500);
                        continue;
                    }
                    if (!mHandshakePermits.tryAcquire()) {
                        Log.w(TAG, "Handshake semaphore exhausted; rejecting loopback peer");
                        closeQuiet(client);
                        continue;
                    }
                    try {
                        client.setTcpNoDelay(true);
                        client.setSoTimeout(HANDSHAKE_TIMEOUT_MS);
                        byte[] key = loadSecretKey();
                        spawnSession(
                                client.getInputStream(),
                                client.getOutputStream(),
                                client,
                                key,
                                "tcp:" + client.getRemoteSocketAddress(),
                                new Runnable() {
                                    @Override
                                    public void run() {
                                        try { client.setSoTimeout(0); } catch (IOException ignored) {}
                                    }
                                });
                    } catch (Throwable t) {
                        mHandshakePermits.release();
                        recordFailure();
                        Log.w(TAG, "Failed accepting loopback client: " + t.getMessage());
                        closeQuiet(client);
                    }
                }
            } catch (Throwable t) {
                Log.e(TAG, "NoRoot loopback accept loop error; retrying in 2s", t);
                closeQuiet(mTcpServer);
                mTcpServer = null;
                sleepQuiet(2000);
            }
        }
    }

    private void spawnSession(final InputStream in, final OutputStream out, final java.io.Closeable closeable,
                              final byte[] key, final String peerDesc, final Runnable clearTimeout) {
        mHandshakeExec.execute(new Runnable() {
            @Override
            public void run() {
                final Session session = new Session(in, out, closeable, key, peerDesc, clearTimeout);
                boolean authenticated = false;
                try {
                    authenticated = session.performHandshake();
                } finally {
                    mHandshakePermits.release();
                }
                if (authenticated) {
                    mSessionExec.execute(new Runnable() {
                        @Override
                        public void run() {
                            session.runAuthenticatedLoop();
                        }
                    });
                }
            }
        });
    }

    private boolean isRateLimited() {
        synchronized (mRateLock) {
            long now = System.currentTimeMillis();
            int recent = 0;
            for (int i = 0; i < mFailTimestamps.length; i++) {
                if (now - mFailTimestamps[i] < 60_000L) recent++;
            }
            return recent >= mFailTimestamps.length;
        }
    }

    private void recordFailure() {
        synchronized (mRateLock) {
            mFailTimestamps[mFailCursor] = System.currentTimeMillis();
            mFailCursor = (mFailCursor + 1) % mFailTimestamps.length;
        }
    }

    public String nextReqId(String prefix) {
        return prefix + "-" + mReqSeq.getAndIncrement();
    }

    /** Sends notif_posted and awaits notif_decision (returns null if disconnected/timed out). */
    public Map<String, Object> sendNotifPosted(Map<String, Object> msg, long timeoutMs) {
        Session s = mActiveSession;
        if (s == null || !s.isAlive()) return null;
        String reqId = MiniJson.getString(msg, "req_id");
        return s.sendRequest(reqId, MiniJson.stringify(msg), timeoutMs);
    }

    /**
     * Submits a Share Intent or manual offline note.
     * If daemon is connected, delivers immediately; otherwise atomically spills to 0600 share_queue.jsonl.
     */
    public boolean submitShareOrQueue(String sourcePkg, String title, String text, String url, long sharedAtMs) {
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

        Session s = mActiveSession;
        if (s != null && s.isAlive()) {
            Map<String, Object> resp = s.sendRequest(reqId, json, 2500L);
            if (resp != null && MiniJson.getBool(resp, "ok", false)) {
                return true;
            }
        }
        appendShareQueueLine(json);
        return false;
    }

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
        Session s = mActiveSession;
        if (s == null || !s.isAlive()) {
            return "{\"ok\":false,\"error\":\"daemon_disconnected\"}";
        }
        String reqId = nextReqId("u");
        Map<String, Object> msg = new LinkedHashMap<String, Object>();
        msg.put("type", "ui_rpc");
        msg.put("req_id", reqId);
        msg.put("cmd", cmd);
        msg.put("payload", new MiniJson.RawJson(payloadJson != null && !payloadJson.trim().isEmpty() ? payloadJson : "{}"));
        Map<String, Object> resp = s.sendRequest(reqId, MiniJson.stringify(msg), 5000L);
        if (resp == null) {
            return "{\"ok\":false,\"error\":\"rpc_timeout\"}";
        }
        return MiniJson.stringify(resp);
    }

    private void appendShareQueueLine(String jsonLine) {
        synchronized (mQueueLock) {
            FileOutputStream fos = null;
            try {
                mFilesDir.mkdirs();
                fos = new FileOutputStream(mShareQueueFile, true);
                fos.write((jsonLine + "\n").getBytes(StandardCharsets.UTF_8));
                fos.flush();
                fos.getFD().sync();
                fos.close();
                fos = null;
                Os.chmod(mShareQueueFile.getAbsolutePath(), 0600);
            } catch (Exception e) {
                Log.e(TAG, "Failed appending share_queue.jsonl", e);
            } finally {
                closeQuiet(fos);
            }
        }
    }

    private void drainShareQueue(Session session) {
        synchronized (mQueueLock) {
            if (!mShareQueueFile.exists()) return;
            List<String> lines = new ArrayList<String>();
            BufferedReader br = null;
            try {
                br = new BufferedReader(new InputStreamReader(new FileInputStream(mShareQueueFile), StandardCharsets.UTF_8));
                String line;
                while ((line = br.readLine()) != null) {
                    if (!line.trim().isEmpty()) lines.add(line);
                }
            } catch (IOException e) {
                Log.e(TAG, "Failed reading share_queue.jsonl", e);
                return;
            } finally {
                closeQuiet(br);
            }
            if (lines.isEmpty()) {
                mShareQueueFile.delete();
                return;
            }
            List<String> remaining = new ArrayList<String>();
            boolean failed = false;
            for (int i = 0; i < lines.size(); i++) {
                String line = lines.get(i);
                if (failed || !session.isAlive()) {
                    remaining.add(line);
                    continue;
                }
                try {
                    Map<String, Object> obj = MiniJson.parseObject(line);
                    String reqId = nextReqId("sq");
                    obj.put("req_id", reqId);
                    Map<String, Object> resp = session.sendRequest(reqId, MiniJson.stringify(obj), 3000L);
                    if (resp == null || !MiniJson.getBool(resp, "ok", false)) {
                        failed = true;
                        remaining.add(line);
                    }
                } catch (Throwable t) {
                    Log.w(TAG, "Dropping malformed share_queue line: " + t.getMessage());
                }
            }
            if (remaining.isEmpty()) {
                mShareQueueFile.delete();
                Log.i(TAG, "Drained all " + lines.size() + " queued shares");
            } else {
                File tmp = new File(mFilesDir, "share_queue.jsonl.tmp");
                BufferedWriter bw = null;
                try {
                    bw = new BufferedWriter(new OutputStreamWriter(new FileOutputStream(tmp), StandardCharsets.UTF_8));
                    for (int i = 0; i < remaining.size(); i++) {
                        bw.write(remaining.get(i));
                        bw.newLine();
                    }
                    bw.flush();
                    bw.close();
                    bw = null;
                    Os.chmod(tmp.getAbsolutePath(), 0600);
                    tmp.renameTo(mShareQueueFile);
                } catch (Exception e) {
                    Log.e(TAG, "Failed rewriting share_queue.jsonl", e);
                } finally {
                    closeQuiet(bw);
                }
            }
        }
    }

    private byte[] loadSecretKey() throws IOException {
        if (!mSecretFile.exists()) {
            throw new IOException("ipc.secret missing: " + mSecretFile.getAbsolutePath());
        }
        FileInputStream fis = new FileInputStream(mSecretFile);
        try {
            ByteArrayOutputStream bos = new ByteArrayOutputStream();
            byte[] buf = new byte[128];
            int n;
            while ((n = fis.read(buf)) > 0) {
                bos.write(buf, 0, n);
            }
            byte[] raw = bos.toByteArray();
            if (raw.length == 32) return raw;
            String trimmed = new String(raw, StandardCharsets.UTF_8).trim();
            if (trimmed.length() == 64) return fromHex(trimmed);
            throw new IOException("Invalid ipc.secret length: " + raw.length);
        } finally {
            fis.close();
        }
    }

    private final class Session {
        private final DataInputStream mIn;
        private final DataOutputStream mOut;
        private final java.io.Closeable mCloseable;
        private final SecretKeySpec mKeySpec;
        private final String mPeerDesc;
        private final Runnable mClearTimeout;
        private final Object mTxLock = new Object();
        private final ConcurrentHashMap<String, PendingRpc> mPending = new ConcurrentHashMap<String, PendingRpc>();

        private long mTxSeq = 1L;
        private long mExpectedRxSeq = 1L;
        private volatile boolean mAlive = true;

        Session(InputStream in, OutputStream out, java.io.Closeable closeable, byte[] key,
                String peerDesc, Runnable clearTimeout) {
            mIn = new DataInputStream(in);
            mOut = new DataOutputStream(out);
            mCloseable = closeable;
            mKeySpec = new SecretKeySpec(key, "AES");
            mPeerDesc = peerDesc;
            mClearTimeout = clearTimeout;
        }

        boolean isAlive() {
            return mAlive;
        }

        boolean performHandshake() {
            try {
                // Step 1: Must receive authenticated Hello frame (dir=0x02, seq=1) within HANDSHAKE_TIMEOUT_MS
                String helloJson = readEncryptedFrame();
                Map<String, Object> hello = MiniJson.parseObject(helloJson);
                if (!"hello".equals(MiniJson.getString(hello, "type"))) {
                    throw new IOException("Expected hello frame");
                }
                String daemonVer = MiniJson.getString(hello, "daemon_ver");
                String daemonMode = MiniJson.getString(hello, "mode");

                // Step 2: Reply HelloAck (dir=0x01, seq=1)
                Map<String, Object> ack = new LinkedHashMap<String, Object>();
                ack.put("type", "hello_ack");
                ack.put("app_ver", APP_VERSION);
                ack.put("flavor", BuildFlavor.NAME);
                ack.put("bridge_uid", Integer.valueOf(Process.myUid()));
                writeEncryptedFrame(MiniJson.stringify(ack));

                // Clear handshake timeout ONLY after peer authenticated
                if (mClearTimeout != null) {
                    mClearTimeout.run();
                }

                // Promote only after valid authenticated handshake (prevents unauthenticated local DoS)
                Session prev = mActiveSession;
                mActiveSession = this;
                mLastDaemonVer = daemonVer != null ? daemonVer : "";
                mLastDaemonMode = daemonMode != null ? daemonMode : "";
                if (prev != null && prev != this) {
                    prev.close();
                }
                Log.i(TAG, "Authenticated daemon peer=" + mPeerDesc + " mode=" + mLastDaemonMode + " ver=" + mLastDaemonVer);

                // Drain offline share queue and sync active notifications asynchronously
                mBgExec.execute(new Runnable() {
                    @Override
                    public void run() {
                        drainShareQueue(Session.this);
                        BridgeNotificationService.triggerSyncActive();
                    }
                });
                return true;
            } catch (Throwable t) {
                if (!BuildFlavor.IS_ROOT) recordFailure();
                Log.w(TAG, "IPC handshake failed (" + mPeerDesc + "): " + t.getClass().getSimpleName() + ": " + t.getMessage());
                close();
                return false;
            }
        }

        void runAuthenticatedLoop() {
            try {
                while (mAlive && mRunning) {
                    String msgJson = readEncryptedFrame();
                    handleIncoming(msgJson);
                }
            } catch (EOFException eof) {
                Log.i(TAG, "Daemon disconnected (" + mPeerDesc + ")");
            } catch (Throwable t) {
                if (!BuildFlavor.IS_ROOT) recordFailure();
                Log.w(TAG, "IPC session closed (" + mPeerDesc + "): " + t.getClass().getSimpleName() + ": " + t.getMessage());
            } finally {
                close();
                if (mActiveSession == this) {
                    mActiveSession = null;
                    final VdStateListener vl = mVdStateListener;
                    if (vl != null) {
                        mBgExec.execute(new Runnable() {
                            @Override
                            public void run() {
                                vl.onDaemonDisconnected();
                            }
                        });
                    }
                }
            }
        }

        private void handleIncoming(String json) {
            try {
                final Map<String, Object> obj = MiniJson.parseObject(json);
                String type = MiniJson.getString(obj, "type");
                String reqId = MiniJson.getString(obj, "req_id");
                if (reqId != null) {
                    PendingRpc p = mPending.remove(reqId);
                    if (p != null) {
                        p.complete(obj);
                        return;
                    }
                }
                if ("notif_decision".equals(type)) {
                    String key = MiniJson.getString(obj, "key");
                    String action = MiniJson.getString(obj, "action");
                    DecisionHandler h = mDecisionHandler;
                    if (h != null && key != null && action != null) {
                        h.onNotifDecision(key, action);
                    }
                } else if ("vd_state_event".equals(type)) {
                    final VdStateListener vl = mVdStateListener;
                    if (vl != null) {
                        mBgExec.execute(new Runnable() {
                            @Override
                            public void run() {
                                vl.onVdStateEvent(obj);
                            }
                        });
                    }
                }
            } catch (Throwable t) {
                Log.w(TAG, "Malformed incoming IPC JSON: " + t.getMessage());
            }
        }

        Map<String, Object> sendRequest(String reqId, String json, long timeoutMs) {
            PendingRpc waiter = new PendingRpc();
            mPending.put(reqId, waiter);
            try {
                writeEncryptedFrame(json);
                return waiter.await(timeoutMs);
            } catch (Throwable t) {
                mPending.remove(reqId);
                Log.w(TAG, "IPC sendRequest failed: " + t.getMessage());
                return null;
            }
        }

        void writeEncryptedFrame(String plaintext) throws Exception {
            synchronized (mTxLock) {
                if (!mAlive) throw new IOException("Session closed");
                long seq = mTxSeq;
                if (seq <= 0L) throw new IOException("TX seq overflow");
                mTxSeq = seq + 1L;

                byte[] hdr = new byte[10];
                hdr[0] = PROTO_VER;
                hdr[1] = DIR_BRIDGE_TO_DAEMON;
                ByteBuffer.wrap(hdr, 2, 8).putLong(seq);

                byte[] iv = new byte[12];
                iv[0] = PROTO_VER;
                iv[1] = DIR_BRIDGE_TO_DAEMON;
                iv[2] = 0;
                iv[3] = 0;
                System.arraycopy(hdr, 2, iv, 4, 8);

                Cipher enc = Cipher.getInstance("AES/GCM/NoPadding");
                enc.init(Cipher.ENCRYPT_MODE, mKeySpec, new GCMParameterSpec(128, iv));
                enc.updateAAD(hdr);
                byte[] ct = enc.doFinal(plaintext.getBytes(StandardCharsets.UTF_8));

                int totalLen = 10 + ct.length;
                if (totalLen > MAX_FRAME_LEN) throw new IOException("Frame exceeds max size");
                mOut.writeInt(totalLen);
                mOut.write(hdr);
                mOut.write(ct);
                mOut.flush();
            }
        }

        private String readEncryptedFrame() throws Exception {
            int totalLen = mIn.readInt();
            if (totalLen < MIN_FRAME_LEN || totalLen > MAX_FRAME_LEN) {
                throw new IOException("Invalid frame length: " + totalLen);
            }
            byte[] hdr = new byte[10];
            mIn.readFully(hdr);
            if (hdr[0] != PROTO_VER) {
                throw new IOException("Unsupported protocol version: " + hdr[0]);
            }
            if (hdr[1] != DIR_DAEMON_TO_BRIDGE) {
                throw new IOException("Unexpected frame direction: " + hdr[1]);
            }
            long seq = ByteBuffer.wrap(hdr, 2, 8).getLong();
            if (seq != mExpectedRxSeq) {
                throw new IOException("Non-monotonic rx seq: got=" + seq + " expected=" + mExpectedRxSeq);
            }

            byte[] ct = new byte[totalLen - 10];
            mIn.readFully(ct);

            byte[] iv = new byte[12];
            iv[0] = hdr[0];
            iv[1] = hdr[1];
            iv[2] = 0;
            iv[3] = 0;
            System.arraycopy(hdr, 2, iv, 4, 8);

            Cipher dec = Cipher.getInstance("AES/GCM/NoPadding");
            dec.init(Cipher.DECRYPT_MODE, mKeySpec, new GCMParameterSpec(128, iv));
            dec.updateAAD(hdr);
            byte[] plain = dec.doFinal(ct);
            mExpectedRxSeq = seq + 1L;
            return new String(plain, StandardCharsets.UTF_8);
        }

        void close() {
            mAlive = false;
            closeQuiet(mCloseable);
            for (PendingRpc p : mPending.values()) {
                p.complete(null);
            }
            mPending.clear();
        }
    }

    private static final class PendingRpc {
        private final CountDownLatch latch = new CountDownLatch(1);
        private volatile Map<String, Object> result;

        void complete(Map<String, Object> r) {
            result = r;
            latch.countDown();
        }

        Map<String, Object> await(long ms) throws InterruptedException {
            latch.await(ms, TimeUnit.MILLISECONDS);
            return result;
        }
    }

    private static byte[] fromHex(String s) {
        byte[] out = new byte[s.length() / 2];
        for (int i = 0; i < out.length; i++) {
            out[i] = (byte) Integer.parseInt(s.substring(i * 2, i * 2 + 2), 16);
        }
        return out;
    }

    private static String toHex(byte[] b) {
        char[] hex = "0123456789abcdef".toCharArray();
        char[] out = new char[b.length * 2];
        for (int i = 0; i < b.length; i++) {
            int v = b[i] & 0xFF;
            out[i * 2] = hex[v >>> 4];
            out[i * 2 + 1] = hex[v & 0x0F];
        }
        return new String(out);
    }

    private static void closeQuiet(java.io.Closeable c) {
        if (c != null) {
            try { c.close(); } catch (Throwable ignored) {}
        }
    }

    private static void sleepQuiet(long ms) {
        try { Thread.sleep(ms); } catch (InterruptedException ignored) {}
    }
}
