#!/usr/bin/env bash
# build-android.sh — VoxLink App 安卓构建：
#   Rust 引擎(arm64/armv7/x86_64) → dist/ + APK 内 jniLibs
#   → gradle assembleRelease(arm64 正式包 + x86_64 本地模拟器测试变体)
# 原生层为 Kotlin（EngineHolder/MainActivity/OverlayApi/OverlayService/VoxLinkService），
# 由 org.jetbrains.kotlin.android 插件编译；仓库内已无 .java 源文件。
# 环境锚点(本机): SDK=D:/Env/android/sdk  JDK17=D:/Env/jdk/jdk-17  GRADLE_USER_HOME=D:/Cache/gradle
# 禁止把任何本地代理(如 127.0.0.1:7890)写进 gradle 配置(历史事故)。
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT=$(pwd)

APP_VERSION=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
[ -n "$APP_VERSION" ] || { echo "无法从 Cargo.toml 读出版本号"; exit 1; }

SDK="${ANDROID_HOME:-D:/Env/android/sdk}"
# 反斜杠在 java properties(local.properties)里是转义符，必须归一成正斜杠
SDK="${SDK//\\//}"
JDK="${JAVA_HOME:-D:/Env/jdk/jdk-17}"
JDK="${JDK//\\//}"
export JAVA_HOME="$JDK"
export ANDROID_HOME="$SDK"
export ANDROID_SDK_ROOT="$SDK"
export GRADLE_USER_HOME="${GRADLE_USER_HOME:-D:/Cache/gradle}"
DIST="$ROOT/dist"
ANDROID_ROOT="$ROOT/app/rust/android/platforms"
JNILIB="$ANDROID_ROOT/app/src/main/jniLibs"

echo "== VoxLink App v$APP_VERSION 安卓构建 =="
mkdir -p "$DIST"

# ---- 1) Rust 交叉编译 ----
# host build script 需要 MSVC；目标编译走 NDK clang。
NDKBIN="${ANDROID_NDK_HOME:-D:/Env/android/sdk/ndk/26.3.11579264}/toolchains/llvm/prebuilt/windows-x86_64/bin"
BUILD_HELPER="${VOXLINK_CARGO_HELPER:-$ROOT/scripts/cargo-android-build.cmd}"
export CARGO_TARGET_DIR="${VOXLINK_CARGO_TARGET_DIR:-$ROOT/target}"
build_rust() { # <rust-target> <outfile>
  local target=$1 out=$2
  echo "== cargo build --target $target -> $(basename "$out") =="
  cmd //c "$BUILD_HELPER" "$target"
  cp "$CARGO_TARGET_DIR/$target/release/voxlink" "$out"
}
CLI64="$DIST/VoxLink-CLI-android-arm64-v$APP_VERSION"
CLI32="$DIST/VoxLink-CLI-android-armv7a-v$APP_VERSION"
CLIX86="$DIST/VoxLink-CLI-android-x86_64-TEST-v$APP_VERSION"
# SKIP_RUST_BUILD=1：引擎二进制已是最新时跳过交叉编译（省约 10 分钟）
if [ "${SKIP_RUST_BUILD:-0}" = "1" ]; then
  echo "== 跳过 Rust 交叉编译（SKIP_RUST_BUILD=1）=="
else
  build_rust aarch64-linux-android "$CLI64"
  build_rust armv7-linux-androideabi "$CLI32"
  build_rust x86_64-linux-android "$CLIX86"
fi

# ---- 2) 引擎二进制拷进 APK jniLibs(命名 lib*.so 才会被解压到 nativeLibraryDir) ----
rm -rf "$JNILIB"
mkdir -p "$JNILIB/arm64-v8a"
cp "$CLI64" "$JNILIB/arm64-v8a/libvoxlink.so"

printf 'sdk.dir=%s\n' "$SDK" > "$ANDROID_ROOT/local.properties"

# ---- 3) release keystore(缺失则生成;口令随 keystore.properties 落盘,务必备份) ----
if [ ! -f "$ANDROID_ROOT/keystore.properties" ]; then
  mkdir -p "$ANDROID_ROOT/keystore"
  KS_PASS=$(head -c 24 /dev/urandom | base64 | tr -dc 'a-zA-Z0-9' | head -c 20)
  "$JDK/bin/keytool" -genkeypair -keystore "$ANDROID_ROOT/keystore/voxlink-release.jks" \
    -alias voxlink -keyalg RSA -keysize 2048 -validity 10950 \
    -storepass "$KS_PASS" -keypass "$KS_PASS" \
    -dname "CN=VoxLink, OU=VoxLink, O=VoxLink, L=Internet, S=Internet, C=CN"
  printf 'storeFile=../keystore/voxlink-release.jks\nstorePassword=%s\nkeyAlias=voxlink\nkeyPassword=%s\n' \
    "$KS_PASS" "$KS_PASS" > "$ANDROID_ROOT/keystore.properties"
  # storeFile 必须是 ASCII 相对路径：Properties.load 按 ISO-8859-1 读，CJK 绝对路径会变乱码
  echo "== 已生成 release keystore：app/rust/android/platforms/keystore/voxlink-release.jks（务必备份）=="
fi

# ---- 3.5) ASCII 暂存目录构建（aapt2/lint 对中文路径硬伤：仓库在“桌面”下） ----
# 暂存目录必须在 ANDROID_ROOT 之外：放在里面的话 cp -r "$ANDROID_ROOT/." 会往自己里拷。
STAGE="${VOXLINK_ANDROID_STAGE:-D:/Cache/voxlink-android-stage}"
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp -r "$ANDROID_ROOT/." "$STAGE/"

# ---- 4) APK ----
( cd "$STAGE" && cmd //c "gradlew.bat assembleRelease --no-daemon" )
APK_ARM="$DIST/VoxLink-App-android-v$APP_VERSION.apk"
cp "$STAGE/app/build/outputs/apk/release/app-release.apk" "$APK_ARM"

echo "== 本地测试变体(x86_64，仅供模拟器，不进发布) =="
mkdir -p "$STAGE/app/src/main/jniLibs/x86_64"
cp "$CLIX86" "$STAGE/app/src/main/jniLibs/x86_64/libvoxlink.so"
( cd "$STAGE" && cmd //c "gradlew.bat assembleRelease --no-daemon -PvoxlinkAbi=x86_64" )
cp "$STAGE/app/build/outputs/apk/release/app-release.apk" \
   "$DIST/VoxLink-App-android-x86_64-TEST-v$APP_VERSION.apk"

# ---- 5) 校验和 ----
(
  cd "$DIST"
  sha256sum "VoxLink-CLI-android-arm64-v$APP_VERSION" \
            "VoxLink-CLI-android-armv7a-v$APP_VERSION" \
            "VoxLink-App-android-v$APP_VERSION.apk" \
            > "SHA256SUMS-android-v$APP_VERSION.txt"
)

echo "== 完成 =="
ls -la "$DIST" | grep -i android || true
