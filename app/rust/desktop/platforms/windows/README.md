# Windows 平台构建说明

共享的 Rust 核心与 Tauri 2 桌面壳在 `app/rust/desktop/`，不按平台复制源码。

- 环境：Rust 1.85+、Visual Studio 2022 Build Tools（MSVC）+ Windows SDK。
- CLI：`cargo build -p voxlink-cli --release`，或 `cmd /c scripts\cargo-host-build.cmd x86_64-pc-windows-msvc`。
- UI：`cmd /c scripts\tauri-build.cmd`，产物为 `target/release/voxlink-desktop.exe`（单文件便携，无安装包）。
- 完整开发、测试与发布说明见 [`docs/development.md`](../../../../../docs/development.md)。