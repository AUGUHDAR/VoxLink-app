# macOS 平台构建说明

共享的 Rust 核心与 Tauri 2 桌面壳在 `app/rust/desktop/`，不按平台复制源码。

- CLI：`cargo build -p voxlink-cli --release --target aarch64-apple-darwin`；`x86_64-apple-darwin` 在 arm64 runner 上交叉编译并用 Rosetta 冒烟验证。
- UI：`cd app/rust/desktop/src-tauri && cargo tauri build --no-bundle`，产物 `target/release/voxlink-desktop`；发布版由 `.github/workflows/release.yml` 的 `ui-macos-arm64` job 构建。
- 完整说明见 [`docs/zh-CN/README.md`](../../../../../docs/zh-CN/README.md)，构建/测试速查在 [`docs/zh-CN/engineering.md`](../../../../../docs/zh-CN/engineering.md)。