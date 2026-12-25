package android.net;
import java.io.Closeable;
import java.io.FileDescriptor;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
public class LocalSocket implements Closeable {
    public LocalSocket() {}
    public void bind(LocalSocketAddress bindpoint) throws IOException {}
    public void connect(LocalSocketAddress endpoint) throws IOException {}
    public FileDescriptor getFileDescriptor() { return null; }
    public Credentials getPeerCredentials() throws IOException { return null; }
    public void setSoTimeout(int n) throws IOException {}
    public InputStream getInputStream() throws IOException { return null; }
    public OutputStream getOutputStream() throws IOException { return null; }
    public void close() throws IOException {}
}
