# Linux 平台构建说明

共享的 Rust 核心与 Tauri 2 桌面壳在 `app/rust/desktop/`，不按平台复制源码。

- 系统依赖（构建 UI 时）：GTK3、WebKitGTK 4.1、librsvg2、libayatana-appindicator3、OpenSSL、patchelf 等；具体包名见 `.github/workflows/release.yml`。
- CLI：`cargo build -p voxlink-cli --release`（或对应的 `--target`）。
- UI：`cd app/rust/desktop/src-tauri && cargo tauri build --no-bundle`，产物 `target/release/voxlink-desktop`。
- 发布版 Linux UI 由 `.github/workflows/release.yml` 的 `ui-linux-amd64` job 构建。
- 完整说明见 [`docs/zh-CN/README.md`](../../../../../docs/zh-CN/README.md)，构建/测试速查在 [`docs/zh-CN/engineering.md`](../../../../../docs/zh-CN/engineering.md)。