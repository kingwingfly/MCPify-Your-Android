package io.local.phonemcp;

import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.security.SecureRandom;
import java.util.Arrays;
import javax.crypto.Mac;
import javax.crypto.spec.SecretKeySpec;

/** Shell TCP only. The encrypted Hello/HelloAck authenticate both random contributions. */
public final class ShellSession {
    private ShellSession() {}

    public static SecretKeySpec accept(DataInputStream in, DataOutputStream out,
                                       byte[] pairingKey, String role) throws Exception {
        byte[] magic = "PMS1".getBytes(StandardCharsets.US_ASCII);
        byte[] header = new byte[magic.length];
        in.readFully(header);
        if (!Arrays.equals(header, magic)) throw new IOException("Unsupported shell IPC preface");
        byte[] client = new byte[32];
        byte[] server = new byte[32];
        in.readFully(client);
        new SecureRandom().nextBytes(server);
        out.write(magic);
        out.write(server);
        out.flush();
        return derive(pairingKey, role, client, server);
    }

    static SecretKeySpec derive(byte[] key, String role, byte[] client, byte[] server) throws Exception {
        return derive(key, new byte[][] {
                "phone-mcp/shell/PMS1/".getBytes(StandardCharsets.US_ASCII),
                role.getBytes(StandardCharsets.US_ASCII), client, server });
    }

    /** Bind Manager's clipboard pairing to the process reached through Binder. */
    public static byte[] managerKey(byte[] pairing, byte[] processKey) throws Exception {
        if (pairing.length != 32 || processKey.length != 32) throw new IOException("Invalid key size");
        return derive(pairing, new byte[][] {
                "phone-mcp/shell/manager/v1".getBytes(StandardCharsets.US_ASCII), processKey }).getEncoded();
    }

    private static SecretKeySpec derive(byte[] key, byte[][] parts) throws Exception {
        Mac mac = Mac.getInstance("HmacSHA384");
        mac.init(new SecretKeySpec(key, "HmacSHA384"));
        // Match phone_mcp_core::pqc::hmac_sha384's big-endian length prefixes.
        for (byte[] part : parts) {
            mac.update(ByteBuffer.allocate(8).putLong(part.length).array());
            mac.update(part);
        }
        byte[] material = mac.doFinal();
        try {
            return new SecretKeySpec(material, 0, 32, "AES");
        } finally {
            Arrays.fill(material, (byte) 0);
        }
    }
}
