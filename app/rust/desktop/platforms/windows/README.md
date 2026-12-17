# Windows 平台构建说明

共享的 Rust 核心与 Tauri 2 桌面壳在 `app/rust/desktop/`，不按平台复制源码。

- 环境：Rust 1.85+、Visual Studio 2022 Build Tools（MSVC）+ Windows SDK。
- CLI：`cargo build -p voxlink-cli --release`，或 `cmd /c scripts\cargo-host-build.cmd x86_64-pc-windows-msvc`。
- UI：`cmd /c scripts\tauri-build.cmd`，产物为 `target/release/voxlink-desktop.exe`（单文件便携，无安装包）。
- 完整接入、构建与工程约定见 [`docs/zh-CN/README.md`](../../../../../docs/zh-CN/README.md)，构建/测试速查在 [`docs/zh-CN/engineering.md`](../../../../../docs/zh-CN/engineering.md)。