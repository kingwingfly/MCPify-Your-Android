package io.local.phonemcp;

import java.util.Arrays;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;

public class ShellSessionTest {
    public static void main(String[] args) throws Exception {
        byte[] key = new byte[32], client = new byte[32], server = new byte[32];
        Arrays.fill(key, (byte) 85);
        Arrays.fill(server, (byte) 1);
        byte[] bound = ShellSession.managerKey(key, server);
        StringBuilder vector = new StringBuilder();
        for (byte b : bound) vector.append(String.format("%02x", b));
        if (!"f2f132b6e7c39b7ea60030041332645234f5d22102797c396aeb6576d4053ea9".equals(vector.toString())
                || Arrays.equals(bound, ShellSession.managerKey(key, client))
                || Arrays.equals(bound, ShellSession.managerKey(client, server))) {
            throw new AssertionError("Manager process binding");
        }
        for (String role : new String[]{"bridge", "vdhost"}) {
            byte[] derived = ShellSession.derive(key, role, client, server).getEncoded();
            StringBuilder hex = new StringBuilder();
            for (byte b : derived) hex.append(String.format("%02x", b));
            String expected = role.equals("bridge") ? "76a881a604564c1b418d4f686b35441f6578d5f4587c33206bc03ecc2f7df918" : "fe894b2b71f2fbe7e1233e67190cb62b3e98b71c6e77f4e50dfcd01d5c8b3709";
            if (!expected.equals(hex.toString())) throw new AssertionError(role);
            byte[] previous = null;
            for (int n = 0; n < 2; n++) {
                ByteArrayOutputStream out = new ByteArrayOutputStream();
                byte[] request = new byte[36];
                System.arraycopy(new byte[]{'P','M','S','1'}, 0, request, 0, 4);
                byte[] actual = ShellSession.accept(new DataInputStream(new ByteArrayInputStream(request)),
                        new DataOutputStream(out), key, role).getEncoded();
                byte[] nonce = Arrays.copyOfRange(out.toByteArray(), 4, 36);
                if (!Arrays.equals(actual, ShellSession.derive(key, role, client, nonce).getEncoded())
                        || Arrays.equals(previous, actual)) throw new AssertionError("reconnect");
                previous = actual;
            }
        }
        System.out.println("Shell IPC vectors and reconnects passed");
    }
}
