package io.local.vdhost;

import android.content.Context;
import android.net.Credentials;
import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.net.LocalSocketAddress;
import android.os.Process;
import android.system.Os;
import android.util.Log;

import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.EOFException;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.security.SecureRandom;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashSet;
import java.util.LinkedHashMap;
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
 * Authenticated Wire Protocol v1 IPC server for phone-vd-host (PeerRole::VdHost).
 * - root flavor:   reverse filesystem UDS at files/vdhost.sock (0600), SO_PEERCRED uid==0,
 *                  reads daemon-provisioned files/ipc.secret (ZERO INTERNET permission).
 * - noroot flavor: loopback-only 127.0.0.1:18766, rate-limited, self-generates 0600 files/ipc.secret.
 *
 * Strictly enforces PeerRole::VdHost UiRpcCmd allowlist:
 *   vd_input, set_vd_human_lock, vd_human_release, destroy_vd, get_status,
 *   open_desktop_preview, relaunch_vd_app.
 */
public final class VdIpcServer {
    private static final String TAG = "VdHostIpc";
    public static final String APP_VERSION = "0.1.0";
    public static final int LOOPBACK_PORT = 18766;

    private static final byte PROTO_VER = 0x01;
    private static final byte DIR_PEER_TO_DAEMON = 0x01;
    private static final byte DIR_DAEMON_TO_PEER = 0x02;
    private static final int MIN_FRAME_LEN = 26;
    private static final int MAX_FRAME_LEN = 2_097_152;
    private static final int HANDSHAKE_TIMEOUT_MS = 5000;
    private static final int MAX_CONCURRENT_HANDSHAKES = 4;

    private static final Set<String> ALLOWED_VDHOST_CMDS = Collections.unmodifiableSet(new HashSet<String>(Arrays.asList(
            "vd_input",
            "set_vd_human_lock",
            "vd_human_release",
            "destroy_vd",
            "get_status",
            "open_desktop_preview",
            "relaunch_vd_app"
    )));

    private final Context mContext;
    private final File mFilesDir;
    private final File mSecretFile;
    private final File mSockFile;
    private final Object mRateLock = new Object();
    private final AtomicLong mReqSeq = new AtomicLong(1);
    private final Semaphore mHandshakePermits = new Semaphore(MAX_CONCURRENT_HANDSHAKES);
    private final ExecutorService mHandshakeExec = Executors.newFixedThreadPool(MAX_CONCURRENT_HANDSHAKES);
    private final ExecutorService mSessionExec = Executors.newFixedThreadPool(2);
    // Single-threaded FIFO event executor prevents out-of-order VdStateEvent / disconnect races (zombie Bubbles)
    private final ExecutorService mBgExec = Executors.newSingleThreadExecutor();
    // App-scoped executor for teardown RPCs (vd_human_release / destroy_vd) so Activity.onDestroy() never cancels them
    private final ExecutorService mTeardownExec = Executors.newSingleThreadExecutor();

    private volatile boolean mRunning = false;
    private volatile Session mActiveSession;
    private volatile VdStateListener mVdStateListener;

    private LocalSocket mBindSocket;
    private LocalServerSocket mUdsServer;
    private ServerSocket mTcpServer;

    private final long[] mFailTimestamps = new long[10];
    private int mFailCursor = 0;

    public interface VdStateListener {
        void onVdStateEvent(Map<String, Object> msg);
        void onDaemonDisconnected();
    }

    public VdIpcServer(Context context) {
        mContext = context;
        mFilesDir = context.getFilesDir();
        mSecretFile = new File(mFilesDir, "ipc.secret");
        mSockFile = new File(mFilesDir, "vdhost.sock");
    }

    public void setVdStateListener(VdStateListener listener) {
        mVdStateListener = listener;
    }

    public boolean isConnected() {
        Session s = mActiveSession;
        return s != null && s.isAlive();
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
        }, "VdHostIpcAccept");
        acceptThread.setDaemon(true);
        acceptThread.start();
    }

    /** noroot flavor ONLY: returns 64-char hex secret for UID 2000 shell pairing. */
    public synchronized String getNoRootSecretHex() {
        if (BuildFlavor.IS_ROOT) return null;
        ensureNoRootSecret();
        try {
            return toHex(loadSecretKey());
        } catch (IOException e) {
            Log.e(TAG, "Failed reading noroot vdhost secret", e);
            return null;
        }
    }

    /** noroot flavor ONLY: rotates 32-byte secret and disconnects current peer. */
    public synchronized String regenerateNoRootSecretHex() {
        if (BuildFlavor.IS_ROOT) return null;
        String hex = generateAndWriteNoRootSecret();
        Session prev = mActiveSession;
        mActiveSession = null;
        if (prev != null) prev.close();
        return hex;
    }

    private void ensureNoRootSecret() {
        if (mSecretFile.exists()) {
            try {
                loadSecretKey();
                return;
            } catch (IOException ignored) {}
        }
        generateAndWriteNoRootSecret();
    }

    private String generateAndWriteNoRootSecret() {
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
            Log.e(TAG, "Failed writing noroot vdhost ipc.secret", e);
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
                        closeQuiet(client);
                        sleepQuiet(500);
                        continue;
                    }
                    if (!mHandshakePermits.tryAcquire()) {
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
                boolean ok = false;
                try {
                    ok = session.performHandshake();
                } finally {
                    mHandshakePermits.release();
                }
                if (ok) {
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

    public String callUiRpc(String cmd, String payloadJson) {
        return callUiRpc(cmd, payloadJson, 4000L);
    }

    public String callUiRpc(String cmd, String payloadJson, long timeoutMs) {
        if (cmd == null || !ALLOWED_VDHOST_CMDS.contains(cmd)) {
            return "{\"ok\":false,\"error\":\"disallowed_cmd\"}";
        }
        Session s = mActiveSession;
        if (s == null || !s.isAlive()) {
            return "{\"ok\":false,\"error\":\"daemon_disconnected\"}";
        }
        String reqId = "vd-" + mReqSeq.getAndIncrement();
        Map<String, Object> msg = new LinkedHashMap<String, Object>();
        msg.put("type", "ui_rpc");
        msg.put("req_id", reqId);
        msg.put("cmd", cmd);
        msg.put("payload", new MiniJson.RawJson(payloadJson != null && !payloadJson.trim().isEmpty() ? payloadJson : "{}"));
        Map<String, Object> resp = s.sendRequest(reqId, MiniJson.stringify(msg), timeoutMs);
        if (resp == null) {
            return "{\"ok\":false,\"error\":\"rpc_timeout\"}";
        }
        return MiniJson.stringify(resp);
    }

    /** Fire-and-forget fast path for high-frequency touch/release IPC without blocking on reply. */
    public void sendUiRpcFireAndForget(String cmd, String payloadJson) {
        if (cmd == null || !ALLOWED_VDHOST_CMDS.contains(cmd)) return;
        Session s = mActiveSession;
        if (s == null || !s.isAlive()) return;
        String reqId = "vdf-" + mReqSeq.getAndIncrement();
        Map<String, Object> msg = new LinkedHashMap<String, Object>();
        msg.put("type", "ui_rpc");
        msg.put("req_id", reqId);
        msg.put("cmd", cmd);
        msg.put("payload", new MiniJson.RawJson(payloadJson != null && !payloadJson.trim().isEmpty() ? payloadJson : "{}"));
        try {
            s.writeEncryptedFrame(MiniJson.stringify(msg));
        } catch (Throwable t) {
            Log.w(TAG, "Fire-and-forget IPC error: " + t.getMessage());
        }
    }

    /** App-scoped async vd_human_release (survives Activity teardown/shutdownNow). */
    public void sendHumanReleaseAsync(final int displayId) {
        if (displayId <= 0) return;
        mTeardownExec.execute(new Runnable() {
            @Override
            public void run() {
                sendUiRpcFireAndForget("vd_human_release", "{\"display_id\":" + displayId + "}");
            }
        });
    }

    /** App-scoped async open_desktop_preview (fire-and-forget over vdhost.sock). */
    public void openDesktopPreviewAsync(final int displayId) {
        mTeardownExec.execute(new Runnable() {
            @Override
            public void run() {
                String payload = (displayId > 0)
                        ? ("{\"display_id\":" + displayId + "}")
                        : "{}";
                sendUiRpcFireAndForget("open_desktop_preview", payload);
                Log.i(TAG, "Requested desktop preview vd=" + (displayId > 0 ? ("#" + displayId) : "auto"));
            }
        });
    }

    /** App-scoped async relaunch_vd_app (fire-and-forget over vdhost.sock). */
    public void relaunchVdAppAsync(final int displayId) {
        if (displayId <= 0) return;
        mTeardownExec.execute(new Runnable() {
            @Override
            public void run() {
                sendUiRpcFireAndForget("relaunch_vd_app", "{\"display_id\":" + displayId + "}");
                Log.i(TAG, "Requested relaunch_vd_app vd=#" + displayId);
            }
        });
    }

    /** App-scoped async destroy_vd (defaults remove_task=true for explicit user close). */
    public void destroyVdAsync(final int displayId) {
        destroyVdAsync(displayId, true);
    }

    /** App-scoped async destroy_vd with explicit remove_task flag (survives Activity teardown). */
    public void destroyVdAsync(final int displayId, final boolean removeTask) {
        if (displayId <= 0) return;
        mTeardownExec.execute(new Runnable() {
            @Override
            public void run() {
                callUiRpc(
                        "destroy_vd",
                        "{\"display_id\":" + displayId + ",\"remove_task\":" + removeTask + "}",
                        4000L
                );
            }
        });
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
        private SecretKeySpec mKeySpec;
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
                if (!BuildFlavor.IS_ROOT) {
                    byte[] pairingKey = mKeySpec.getEncoded();
                    try {
                        mKeySpec = io.local.phonemcp.ShellSession.accept(mIn, mOut, pairingKey, "vdhost");
                    } finally {
                        java.util.Arrays.fill(pairingKey, (byte) 0);
                    }
                }
                String helloJson = readEncryptedFrame();
                Map<String, Object> hello = MiniJson.parseObject(helloJson);
                if (!"hello".equals(MiniJson.getString(hello, "type"))) {
                    throw new IOException("Expected hello frame");
                }
                Map<String, Object> ack = new LinkedHashMap<String, Object>();
                ack.put("type", "hello_ack");
                ack.put("app_ver", APP_VERSION);
                ack.put("flavor", BuildFlavor.NAME);
                ack.put("bridge_uid", Integer.valueOf(Process.myUid()));
                writeEncryptedFrame(MiniJson.stringify(ack));

                if (mClearTimeout != null) {
                    mClearTimeout.run();
                }

                Session prev = mActiveSession;
                mActiveSession = this;
                if (prev != null && prev != this) {
                    prev.close();
                }
                Log.i(TAG, "Authenticated daemon peer=" + mPeerDesc);
                return true;
            } catch (Throwable t) {
                if (!BuildFlavor.IS_ROOT) recordFailure();
                Log.w(TAG, "VdHost handshake failed (" + mPeerDesc + "): " + t.getMessage());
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
                Log.w(TAG, "VdHost session closed (" + mPeerDesc + "): " + t.getMessage());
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
                if ("vd_state_event".equals(type)) {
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
                hdr[1] = DIR_PEER_TO_DAEMON;
                ByteBuffer.wrap(hdr, 2, 8).putLong(seq);

                byte[] iv = new byte[12];
                iv[0] = PROTO_VER;
                iv[1] = DIR_PEER_TO_DAEMON;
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
            if (hdr[1] != DIR_DAEMON_TO_PEER) {
                throw new IOException("Unexpected frame direction: " + hdr[1]);
            }
            long seq = ByteBuffer.wrap(hdr, 2, 8).getLong();
            if (seq != mExpectedRxSeq) {
                throw new IOException("Non-monotonic rx seq: got=" + seq + " expected=" + mExpectedRxSeq);
            }

            byte[] ct = new byte[totalLen - 10];
            mIn.readFully(ct);

            byte[] iv = new byte[12];
            iv[0] = PROTO_VER;
            iv[1] = DIR_DAEMON_TO_PEER;
            iv[2] = 0;
            iv[3] = 0;
            System.arraycopy(hdr, 2, iv, 4, 8);

            Cipher dec = Cipher.getInstance("AES/GCM/NoPadding");
            dec.init(Cipher.DECRYPT_MODE, mKeySpec, new GCMParameterSpec(128, iv));
            dec.updateAAD(hdr);
            byte[] pt = dec.doFinal(ct);
            mExpectedRxSeq = seq + 1L;
            return new String(pt, StandardCharsets.UTF_8);
        }

        void close() {
            mAlive = false;
            for (PendingRpc p : mPending.values()) {
                p.complete(null);
            }
            mPending.clear();
            closeQuiet(mCloseable);
        }
    }

    private static final class PendingRpc {
        private final CountDownLatch mLatch = new CountDownLatch(1);
        private volatile Map<String, Object> mResult;

        void complete(Map<String, Object> res) {
            mResult = res;
            mLatch.countDown();
        }

        Map<String, Object> await(long timeoutMs) {
            try {
                if (mLatch.await(timeoutMs, TimeUnit.MILLISECONDS)) {
                    return mResult;
                }
            } catch (InterruptedException ignored) {
                Thread.currentThread().interrupt();
            }
            return null;
        }
    }

    private static void closeQuiet(java.io.Closeable c) {
        if (c != null) {
            try { c.close(); } catch (Throwable ignored) {}
        }
    }

    private static void sleepQuiet(long ms) {
        try { Thread.sleep(ms); } catch (InterruptedException ignored) {}
    }

    private static String toHex(byte[] bytes) {
        char[] hexChars = "0123456789abcdef".toCharArray();
        char[] out = new char[bytes.length * 2];
        for (int i = 0; i < bytes.length; i++) {
            int v = bytes[i] & 0xFF;
            out[i * 2] = hexChars[v >>> 4];
            out[i * 2 + 1] = hexChars[v & 0x0F];
        }
        return new String(out);
    }

    private static byte[] fromHex(String hex) {
        int len = hex.length();
        byte[] out = new byte[len / 2];
        for (int i = 0; i < len; i += 2) {
            int hi = Character.digit(hex.charAt(i), 16);
            int lo = Character.digit(hex.charAt(i + 1), 16);
            if (hi < 0 || lo < 0) throw new IllegalArgumentException("Invalid hex");
            out[i / 2] = (byte) ((hi << 4) | lo);
        }
        return out;
    }
}
