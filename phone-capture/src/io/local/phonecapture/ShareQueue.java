package io.local.phonecapture;

import io.local.phonebridge.MiniJson;

import android.security.keystore.KeyGenParameterSpec;
import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.StandardCopyOption;
import java.security.KeyStore;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/** One bounded, authenticated, atomically replaced queue in private CE storage. */
final class ShareQueue {
    private static final String ALIAS = "io.local.phonecapture.shares.v1";
    private static final byte[] MAGIC = { 'P', 'S', 'Q', '1' };
    private static final int MAX_BYTES = 1024 * 1024;
    private static final int MAX_ITEMS = 100;
    private static final long TTL = 7L * 86400000L;
    private final File file;
    private SecretKey key;

    ShareQueue(File file) {
        this.file = file;
    }

    private SecretKey key() throws Exception {
        if (key != null) return key;
        KeyStore store = KeyStore.getInstance("AndroidKeyStore");
        store.load(null);
        key = (SecretKey) store.getKey(ALIAS, null);
        if (key == null) {
            KeyGenerator gen = KeyGenerator.getInstance("AES", "AndroidKeyStore");
            gen.init(new KeyGenParameterSpec.Builder(ALIAS, 3) // PURPOSE_ENCRYPT | PURPOSE_DECRYPT
                    .setBlockModes("GCM").setEncryptionPaddings("NoPadding").setKeySize(256).build());
            key = gen.generateKey();
        }
        return key;
    }

    private void save(List<String> lines) throws Exception {
        if (lines.isEmpty()) {
            Files.deleteIfExists(file.toPath());
            return;
        }
        byte[] data = String.join("\n", lines).getBytes(StandardCharsets.UTF_8);
        if (data.length > MAX_BYTES) throw new IOException("Queue full");
        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        cipher.init(Cipher.ENCRYPT_MODE, key());
        byte[] iv = cipher.getIV();
        if (iv.length != 12) throw new IOException("Invalid IV");
        cipher.updateAAD(MAGIC);
        byte[] encrypted = cipher.doFinal(data);
        File tmp = new File(file.getParentFile(), file.getName() + ".tmp");
        try {
            try (FileOutputStream out = new FileOutputStream(tmp)) {
                out.write(MAGIC);
                out.write(iv);
                out.write(encrypted);
                out.getFD().sync();
            }
            Files.move(tmp.toPath(), file.toPath(), StandardCopyOption.ATOMIC_MOVE,
                    StandardCopyOption.REPLACE_EXISTING);
        } finally {
            tmp.delete();
        }
    }

    synchronized List<String> load() throws Exception {
        List<String> lines = new ArrayList<>();
        if (!file.exists()) return lines;
        if (file.length() > MAX_BYTES + 32) throw new IOException("Oversized queue");
        byte[] data = Files.readAllBytes(file.toPath());
        boolean legacy = data.length == 0 || data[0] == '{';
        if (!legacy) {
            if (data.length < 32 || !Arrays.equals(MAGIC, Arrays.copyOf(data, 4))) {
                throw new IOException("Unknown queue format");
            }
            Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
            cipher.init(Cipher.DECRYPT_MODE, key(), new GCMParameterSpec(128, data, 4, 12));
            cipher.updateAAD(MAGIC);
            data = cipher.doFinal(data, 16, data.length - 16);
        }
        long now = System.currentTimeMillis();
        boolean changed = legacy;
        for (String line : new String(data, StandardCharsets.UTF_8).split("\n")) {
            if (line.isEmpty()) continue;
            Object ts = MiniJson.parseObject(line).get("shared_at_ms");
            if (!(ts instanceof Number)) throw new IOException("Missing share timestamp");
            long timestamp = ((Number) ts).longValue();
            if (timestamp < now - TTL) changed = true;
            else lines.add(line);
        }
        if (changed) save(lines);
        return lines;
    }

    synchronized void append(String json) throws Exception {
        List<String> lines = load();
        if (lines.size() >= MAX_ITEMS) throw new IOException("Queue full");
        lines.add(json);
        save(lines);
    }

    synchronized void acknowledge(String head) throws Exception {
        List<String> lines = load();
        if (!lines.isEmpty() && head.equals(lines.get(0))) {
            lines.remove(0);
            save(lines);
        }
    }

    synchronized boolean clear() {
        File tmp = new File(file.getParentFile(), file.getName() + ".tmp");
        return (!tmp.exists() || tmp.delete()) && (!file.exists() || file.delete());
    }
}
