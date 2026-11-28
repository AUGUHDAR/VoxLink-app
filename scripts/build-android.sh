#!/usr/bin/env bash
# build-android.sh — VoxLink App 安卓构建：
#   Go 引擎(android/arm64 + armv7a, 纯 Go 零 cgo) → dist/ + APK 内 jniLibs
#   → gradle assembleRelease(arm64 正式包 + x86_64 本地模拟器测试变体)
# 环境锚点(本机): SDK=D:/Env/android/sdk  JDK17=D:/Env/jdk/jdk-17  GRADLE_USER_HOME=D:/Cache/gradle
# 禁止把任何本地代理(如 127.0.0.1:7890)写进 gradle 配置(历史事故)。
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT=$(pwd)

APP_VERSION=$(sed -n 's/^	appVersion[[:space:]]*=[[:space:]]*"\(.*\)"$/\1/p' app.go | head -1)
[ -n "$APP_VERSION" ] || { echo "无法从 app.go 读出版本号"; exit 1; }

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
ANDROID_ROOT="$ROOT/platforms/android"
JNILIB="$ANDROID_ROOT/app/src/main/jniLibs"

echo "== VoxLink App v$APP_VERSION 安卓构建 =="
mkdir -p "$DIST"

# ---- 1) Go 交叉编译 ----
# arm64/amd64 纯 Go 零 cgo；armv7 在 android 上必须外部链接，走 NDK clang。
NDKBIN="${ANDROID_NDK_HOME:-D:/Env/android/sdk/ndk/26.3.11579264}/toolchains/llvm/prebuilt/windows-x86_64/bin"
build_go() { # <goarch> <goarm> <outfile>
  local goarch=$1 goarm=${2:-} out=$3
  echo "== go build android/${goarch}${goarm:+-$goarm} -> $(basename "$out") =="
  # 注意：这台机的 git-bash 里 `env VAR=x cmd` 是静默哑弹（exit 0 什么都不做），
  # 变量必须用 bash 直接前缀。
  if [ "$goarch" = "arm" ]; then
    GOOS=android GOARCH=arm GOARM=7 CGO_ENABLED=1 \
      CC="$NDKBIN/armv7a-linux-androideabi26-clang.cmd" \
      go build -trimpath -ldflags "-s -w" -tags cli -o "$out" .
  elif [ "$goarch" = "amd64" ]; then
    GOOS=android GOARCH=amd64 CGO_ENABLED=1 \
      CC="$NDKBIN/x86_64-linux-android26-clang.cmd" \
      go build -trimpath -ldflags "-s -w" -tags cli -o "$out" .
  else
    GOOS=android GOARCH="$goarch" CGO_ENABLED=0 \
      go build -trimpath -ldflags "-s -w" -tags cli -o "$out" .
  fi
}
CLI64="$DIST/VoxLink-CLI-android-arm64-v$APP_VERSION"
CLI32="$DIST/VoxLink-CLI-android-armv7a-v$APP_VERSION"
CLIX86="$DIST/VoxLink-CLI-android-x86_64-TEST-v$APP_VERSION"
build_go arm64 ""  "$CLI64"
build_go arm  "7"  "$CLI32"
build_go amd64 ""  "$CLIX86"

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
  echo "== 已生成 release keystore：platforms/android/keystore/voxlink-release.jks（务必备份）=="
fi

# ---- 3.5) ASCII 暂存目录构建（aapt2/lint 对中文路径硬伤：仓库在“桌面”下） ----
STAGE="${VOXLINK_ANDROID_STAGE:-$ANDROID_ROOT/.stage}"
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
