# 云上时光 · Android 端（fsc-android）

本仓库用于云端编译「云上时光」的 Android 调试 APK（GitHub Actions，`ubuntu-latest`）。

## 目录

| 路径 | 说明 |
|---|---|
| `android/` | Android 工程（Kotlin + Gradle：`MainActivity` / `FscDataSource` / `Native`） |
| `crates/android` | JNI 共享库 `libfsc_android.so`（Rust，cdylib） |
| `crates/core` / `crates/plugin` / `crates/webdav` / `crates/browse` | 加密容器、WebDAV、v2 索引浏览与读取（`crates/android` 依赖） |
| `crates/{tianyi,lanzou,aliyun,quark,baidu}` + `src-tauri` + `vendor` | 桌面端 workspace 成员（保持根 `Cargo.toml` 原样，不参与安卓构建） |
| `builtin-key.txt` | 内置根密钥（`fsc-core` 构建必需；本项目将其定位为混淆而非保密边界） |

## 云端构建流程（`.github/workflows/android.yml`）

1. Checkout + JDK 17（Temurin）。
2. 准备 Android SDK（platform 34 / build-tools 34.0.0）与 NDK。
3. 安装 Rust 1.98.0，添加 `aarch64-linux-android` 目标；安装 `cargo-ndk`。
4. `cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build --release -p fsc-android`。
5. 用 Gradle 8.7 执行 `gradle assembleDebug`。
6. 上传产物 `app-debug.apk` 为 Actions artifact `fsc-android-debug`。

触发方式：推送到 `master`，或 Actions 页面手动 `Run workflow`。
