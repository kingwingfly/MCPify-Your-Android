package io.local.phonecapture;

import java.io.File;
import java.nio.file.Files;
import java.util.List;
import java.lang.reflect.Field;
import javax.crypto.spec.SecretKeySpec;

public class ShareQueueTest {
    public static void main(String[] args) throws Exception {
        File file = new File("queue");
        ShareQueue queue = new ShareQueue(file);
        // Inject an ephemeral JVM key. Android production keys never leave AndroidKeyStore.
        Field key = ShareQueue.class.getDeclaredField("key");
        key.setAccessible(true);
        key.set(queue, new SecretKeySpec(new byte[32], "AES"));
        String event = "{\"text\":\"demo-note\",\"shared_at_ms\":" + System.currentTimeMillis() + "}";
        Files.writeString(file.toPath(), "{\"shared_at_ms\":1}\n" + event + "\n");
        if (!queue.load().equals(List.of(event))) throw new AssertionError("migration or expiry");
        byte[] first = Files.readAllBytes(file.toPath());
        if (new String(first).contains("demo-note")) throw new AssertionError("plaintext");
        queue.append(event);
        queue.acknowledge(event);
        if (!queue.load().equals(List.of(event))) throw new AssertionError("queue order");
        byte[] corrupted = Files.readAllBytes(file.toPath());
        corrupted[corrupted.length - 1] ^= 1;
        Files.write(file.toPath(), corrupted);
        try {
            queue.load();
            throw new AssertionError("unauthenticated record");
        } catch (javax.crypto.AEADBadTagException expected) {}
        if (!queue.clear() || file.exists()) throw new AssertionError("clear");
        for (int i = 0; i < 100; i++) queue.append(event);
        try {
            queue.append(event);
            throw new AssertionError("bound");
        } catch (java.io.IOException expected) {}
        if (queue.load().size() != 100) throw new AssertionError("lost records");
        System.out.println("Share queue migration, expiry, encryption, integrity, limits and clear passed");
    }
}
