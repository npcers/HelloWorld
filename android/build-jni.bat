@echo off
chcp 936 >nul
setlocal
rem 把 Rust 核心编成安卓各架构的 libfsc.so，放进 android\app\src\main\jniLibs。
rem 需要 cargo-ndk（cargo install cargo-ndk）与 Android NDK（ANDROID_NDK_HOME，或 SDK 里的 ndk\）。

set "TOOLCHAIN=%USERPROFILE%\.rustup\toolchains\1.98.0-x86_64-pc-windows-msvc\bin"
set "PATH=%TOOLCHAIN%;%USERPROFILE%\.cargo\bin;%PATH%"

if not defined ANDROID_NDK_HOME if defined ANDROID_HOME for /d %%D in ("%ANDROID_HOME%\ndk\*") do set "ANDROID_NDK_HOME=%%~fD"
if not defined ANDROID_NDK_HOME (
    echo  找不到 NDK：先设置 ANDROID_NDK_HOME 或 ANDROID_HOME。
    exit /b 1
)

pushd "%~dp0.."
cargo ndk -t arm64-v8a -t armeabi-v7a -t x86_64 -t x86 -o android/app/src/main/jniLibs build --release -p fsc-android
set "CODE=%ERRORLEVEL%"
popd
if not %CODE%==0 echo  构建失败，见上面的输出。
exit /b %CODE%
