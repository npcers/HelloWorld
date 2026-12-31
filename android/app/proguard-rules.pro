# JNI 入口：Kotlin 侧 com.fsc.android.Native 通过 native 方法调用 Rust 库，名称与签名必须保留。
-keepclasseswithmembernames class * {
    native <methods>;
}
-keep class com.fsc.android.Native { *; }

# 保留注解与泛型签名（JSON 反射/序列化与 Compose 运行时需要）。
-keepattributes *Annotation*,Signature,InnerClasses,EnclosingMethod

# 保留 AndroidX / Media3 / Compose 常规入口（默认规则已覆盖大部分，这里兜底反射与 Parcelable）。
-keep class androidx.media3.** { *; }
-keep class * implements android.os.Parcelable {
    public static final android.os.Parcelable$Creator *;
}
