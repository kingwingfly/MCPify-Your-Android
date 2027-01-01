package io.local.phonemcp;

import io.local.phonebridge.BuildFlavor;
import io.local.phonebridge.MiniJson;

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
import java.util.LinkedHashMap;
import java.util.Map;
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
 * - root flavor:   ZERO INTERNET perm; reverse filesystem UDS at files/<role>.sock (0600)
 *                  using 100% public SDK LocalSocket.bind(FILESYSTEM) + LocalServerSocket(fd),
 *                  SO_PEERCRED uid==0, reads daemon-provisioned files/ipc.secret.
 * - noroot flavor: loopback-only 127.0.0.1, rate-limited, self-generates 0600 files/ipc.secret.
 */
public abstract class PeerIpc {
    private static final String TAG = "PhonePeerIpc";
    public static final String APP_VERSION = "0.1.0";
    private final int port;
    private final String role;

    private static final byte PROTO_VER = 0x01;
    private static final byte DIR_BRIDGE_TO_DAEMON = 0x01;
    private static final byte DIR_DAEMON_TO_BRIDGE = 0x02;
    private static final int MIN_FRAME_LEN = 26; // 10B header + 16B GCM tag
    private static final int MAX_FRAME_LEN = 1_048_576;
    private static final int HANDSHAKE_TIMEOUT_MS = 5000;
    private static final int MAX_CONCURRENT_HANDSHAKES = 4;

    private final File mFilesDir;
    private final File mSecretFile;
    private final File mSockFile;
    private final Object mRateLock = new Object();
    private final AtomicLong mReqSeq = new AtomicLong(1);
    private final Semaphore mHandshakePermits = new Semaphore(MAX_CONCURRENT_HANDSHAKES);
    private final ExecutorService mHandshakeExec = Executors.newFixedThreadPool(MAX_CONCURRENT_HANDSHAKES);
    private final ExecutorService mSessionExec = Executors.newFixedThreadPool(2);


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

    protected PeerIpc(Context context, String role, int port) {
        this.role = role;
        this.port = port;
        mFilesDir = context.getFilesDir();
        mSecretFile = new File(mFilesDir, "ipc.secret");
        mSockFile = new File(mFilesDir, role + ".sock");
    }

    protected void connected() {}
    protected void disconnected() {}
    protected byte[] bindShellKey(byte[] pairing) throws Exception { return pairing; }
    protected abstract void receive(String type, Map<String, Object> message);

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
                mTcpServer = new ServerSocket(port, 4, InetAddress.getByName("127.0.0.1"));
                Log.i(TAG, "NoRoot loopback server listening at 127.0.0.1:" + port);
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

    protected final Map<String,Object> request(String reqId, String json, long timeoutMs) {
        Session s = mActiveSession;
        return s != null && s.isAlive() ? s.sendRequest(reqId, json, timeoutMs) : null;
    }

    protected final void send(Map<String,Object> message) {
        Session s = mActiveSession;
        if (s == null || !s.isAlive()) return;
        try {
            s.writeEncryptedFrame(MiniJson.stringify(message));
        } catch (Exception e) {
            s.close();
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
                // Step 1: Must receive authenticated Hello frame (dir=0x02, seq=1) within HANDSHAKE_TIMEOUT_MS
                if (!BuildFlavor.IS_ROOT) {
                    byte[] pairingKey = mKeySpec.getEncoded();
                    try {
                        byte[] bound = bindShellKey(pairingKey);
                        try {
                            mKeySpec = io.local.phonemcp.ShellSession.accept(mIn, mOut, bound, role);
                        } finally {
                            java.util.Arrays.fill(bound, (byte) 0);
                        }
                    } finally {
                        java.util.Arrays.fill(pairingKey, (byte) 0);
                    }
                }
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

                connected();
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
                    disconnected();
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
                receive(type, obj);
            } catch (Throwable t) {
                Log.w(TAG, "Malformed IPC response");
            }
        }

        Map<String, Object> sendRequest(String reqId, String json, long timeoutMs) {
            PendingRpc waiter = new PendingRpc();
            mPending.put(reqId, waiter);
            try {
                writeEncryptedFrame(json);
                return waiter.await(timeoutMs);
            } catch (Throwable t) {
                Log.w(TAG, "IPC request failed");
                return null;
            } finally {
                mPending.remove(reqId, waiter);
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

    protected static String toHex(byte[] b) {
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
