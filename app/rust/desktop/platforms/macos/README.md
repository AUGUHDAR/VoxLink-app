# 平台构建说明

Windows、Linux、macOS 共用 `VoxLink-app/` 根目录的 Go/Wails 核心，不复制源码。

- Windows：`scripts/build-all.sh`；UI 使用 `desktop,production` 标签。
- Linux：CI 安装 GTK/WebKitGTK，并追加 `webkit2_41` 标签。
- macOS：CI 分别构建 `darwin/arm64` 与 `darwin/amd64`。
