#!/usr/bin/env bash
# 本地产物脚本：Rust CLI 三平台 + Tauri 桌面 Windows。
# Linux/macOS 桌面走 CI（需要各平台原生工具链），见 .github/workflows/release.yml。
#
#   bash scripts/build-all.sh [版本号]      # 例：bash scripts/build-all.sh 1.0.3
# 产物落在 dist/，命名与 CI 一致：VoxLink-{UI|CLI}-{os}-{arch}[-vX.Y.Z][.exe]
set -euo pipefail
cd "$(dirname "$0")/.."

VER="${1:-}"
if [ -z "$VER" ]; then
  VER=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
fi
mkdir -p dist
rm -f dist/VoxLink-* 2>/dev/null || true

cli_ext() { [ "$1" = "windows" ] && echo ".exe" || echo ""; }
mb() { awk -v b="$1" 'BEGIN{printf "%.2f", b/1048576}'; }
TARGET_DIR="${CARGO_TARGET_DIR:-target}"

echo "== Rust CLI 版（交叉编译）=="
for t in x86_64-pc-windows-msvc x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin x86_64-apple-darwin; do
  case "$t" in
    *windows*) os=windows; arch=amd64 ;;
    *linux*x86_64) os=linux; arch=amd64 ;;
    *linux*aarch64) os=linux; arch=arm64 ;;
    *apple*aarch64) os=darwin; arch=arm64 ;;
    *apple*x86_64) os=darwin; arch=amd64 ;;
  esac
  out="dist/VoxLink-CLI-${os}-${arch}-v${VER}$(cli_ext "$os")"
  if rustup target list --installed 2>/dev/null | grep -q "^${t}$"; then
    echo "== cargo build --target $t =="
    if [ "$(uname -s)" = "MINGW"* ] || [ "$(uname -s)" = "CYGWIN"* ]; then
      cmd //c "$(cygpath -w "$(pwd)/scripts/cargo-host-build.cmd")" "$t" 2>/dev/null \
        || cargo build -p voxlink-cli --release --target "$t"
    else
      cargo build -p voxlink-cli --release --target "$t"
    fi
    cp "$TARGET_DIR/$t/release/voxlink$(cli_ext "$os")" "$out"
    printf '  %-44s %8s MB\n' "$(basename "$out")" "$(mb "$(stat -c%s "$out")")"
  else
    echo "  !! target $t 未安装，跳过"
  fi
done

if command -v upx >/dev/null 2>&1; then
  echo "== UPX（只压 CLI）=="
  for f in dist/VoxLink-CLI-*; do
    before=$(stat -c%s "$f" 2>/dev/null)
    upx --best --lzma -q "$f"
    after=$(stat -c%s "$f" 2>/dev/null)
    printf '  %-44s %6s → %6s MB\n' "$(basename "$f")" "$(mb "$before")" "$(mb "$after")"
  done
fi

echo "== Tauri 桌面版（本机仅 Windows）=="
if command -v cargo-tauri >/dev/null 2>&1; then
  out="dist/VoxLink-UI-windows-amd64-v${VER}.exe"
  cargo tauri build --no-bundle 2>&1 | tail -3
  if [ -f "$TARGET_DIR/release/voxlink-desktop.exe" ]; then
    cp "$TARGET_DIR/release/voxlink-desktop.exe" "$out"
    printf '  %-44s %8s MB\n' "$(basename "$out")" "$(mb "$(stat -c%s "$out")")"
  else
    echo "  !! Tauri 桌面 exe 未找到"
  fi
else
  echo "  !! cargo-tauri 未安装，跳过桌面构建"
  echo "     安装: cargo install tauri-cli --version '^2'"
fi

echo "== 校验和 =="
( cd dist && sha256sum VoxLink-* > SHA256SUMS-v${VER}.txt && head -20 SHA256SUMS-v${VER}.txt )
echo "完成：$(ls dist | wc -l) 个文件在 dist/"
