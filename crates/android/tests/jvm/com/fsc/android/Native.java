package com.fsc.android;

/**
 * 主机上验证 JNI 层用的声明：方法签名与安卓工程里 Kotlin 的 `object Native` 生成的静态方法一致，
 * 所以同一个动态库既能给安卓加载，也能给这里的 JVM 加载。
 */
public final class Native {
    public static native String connect(String url, String user, String pass);

    public static native String list(String path);

    public static native long open(String path);

    public static native String info(long handle);

    public static native int read(long handle, long offset, byte[] buf, int off, int len);

    public static native void close(long handle);
}
