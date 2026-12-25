package android.net;
import java.util.List;
public abstract class Uri {
    public static Uri parse(String uriString) { return null; }
    public abstract String getHost();
    public abstract String getScheme();
    public abstract String getLastPathSegment();
    public abstract List<String> getPathSegments();
    public String toString() { return ""; }
}
