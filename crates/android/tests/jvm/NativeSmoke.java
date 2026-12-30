import com.fsc.android.Native;

import java.nio.file.Paths;
import java.security.MessageDigest;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * 在主机上用真实的 JVM 把 JNI 层调一遍：连接、列目录、逐个打开、读出全部明文并打印 SHA-256。
 * 用法（先起假 WebDAV 服务器，种子目录里放加密好的容器）：
 *   javac -d out com/fsc/android/Native.java NativeSmoke.java
 *   java -cp out NativeSmoke <fsc.dll 的路径> <网盘地址>
 */
public final class NativeSmoke {
    private static final Pattern KEY = Pattern.compile("\"key\":\"([^\"]+)\"");
    private static final Pattern SIZE = Pattern.compile("\"size\":(\\d+)");

    public static void main(String[] args) throws Exception {
        System.load(Paths.get(args[0]).toAbsolutePath().toString());
        String url = args[1];

        String error = Native.connect(url, "", "");
        if (!error.isEmpty()) {
            System.out.println("FAIL connect: " + error);
            System.exit(1);
        }
        String json = Native.list("/");
        System.out.println("list: " + json);

        Matcher keys = KEY.matcher(json);
        int files = 0;
        while (keys.find()) {
            String key = keys.group(1);
            long handle = Native.open(key);
            if (handle < 0) {
                System.out.println("FAIL open: " + key);
                System.exit(1);
            }
            try {
                String info = Native.info(handle);
                Matcher size = SIZE.matcher(info);
                if (!size.find()) {
                    System.out.println("FAIL info: " + info);
                    System.exit(1);
                }
                int total = Integer.parseInt(size.group(1));
                byte[] plain = new byte[total];
                int done = 0;
                while (done < total) {
                    int n = Native.read(handle, done, plain, done, total - done);
                    if (n <= 0) {
                        System.out.println("FAIL read: " + key + " at " + done);
                        System.exit(1);
                    }
                    done += n;
                }
                System.out.println("file: " + info + " sha256=" + sha256(plain));
                files++;
            } finally {
                Native.close(handle);
            }
        }
        // 句柄关掉后再读必须失败。
        if (Native.read(1, 0, new byte[1], 0, 1) != -1) {
            System.out.println("FAIL read after close");
            System.exit(1);
        }
        System.out.println("OK " + files + " files");
    }

    private static String sha256(byte[] data) throws Exception {
        byte[] digest = MessageDigest.getInstance("SHA-256").digest(data);
        StringBuilder out = new StringBuilder();
        for (byte b : digest) {
            out.append(String.format("%02x", b));
        }
        return out.toString();
    }
}
