# VoxLink App 开发文档

> 适用版本：**1.0.3**（Rust 重写后的工程，2026-12）。  
> 本文以当前仓库代码、脚本和 CI 配置为准。`app/legacy-go/` 是已停用的旧 Go/Wails 实现，仅作历史对照，不参与任何构建和发布。

## 1. 工程全貌

VoxLink App 是 VoxLink 的独立客户端，目标是不装模组也能建房、加房，并与 VoxLink 模组双向互通。工程里只有**一套联机引擎**（Rust `voxlink-core`），外面套了三种壳：

| 产物 | 源码入口 | 形态 | 说明 |
|---|---|---|---|
| **UI 桌面版** | `app/rust/desktop/src-tauri` + `app/rust/desktop/frontend` | Tauri 2 单文件可执行 | 玩家用；通过 `bridge_call` 调核心、通过 Tauri event 收推送 |
| **CLI 版** | `app/rust/desktop/crates/voxlink-cli` | 纯 Rust 无窗口可执行 `voxlink` | 给启动器/脚本/无界面机器用；JSON 信封 + NDJSON 事件流 |
| **Android 版** | `app/rust/android/platforms`（Kotlin）+ 交叉编译的 CLI | APK（WebView + 前台服务 + 悬浮窗） | 把同一个 CLI 二进制改名成 `libvoxlink.so` 当 sidecar 启动，跑 `ui serve` |
| **共享核心** | `app/rust/desktop/crates/voxlink-core` | `rlib` 库 | 引擎、会话、打洞/中继、ModSync、工单、设置、更新、UI HTTP 服务都在这里 |

几个关键事实：

- `voxlink-core` 目前是普通 Rust 库（**不是** `cdylib`/JNI 库）。桌面端直接链接调用；CLI 链接后编译成可执行文件；Android 运行的是**可执行型 `.so`**（ELF PIE，`ProcessBuilder` 启动，不是 `System.loadLibrary`）。
- 当前协议号 `CLIENT_PROTOCOL_VERSION = 7`，默认信令/API 地址 `DEFAULT_SERVER_URL = "https://link.voxdev.top"`（`voxlink-core/src/lib.rs`）。
- 桌面端与 Android 端共用同一套业务前端：`app/rust/desktop/frontend/` 是桌面静态页，`app/rust/desktop/frontend-mobile/dist/` 是移动版静态副本（由 `ui_server.rs` 用 `rust-embed` 编进二进制）；两边业务 JS/CSS 基本一致，移动端用 `mobile-shim.js` 替换 Wails 运行时。
- 1.0.3 的 Android 产物是独立 APK（`VoxLink-App-android-*.apk`），并且同一份 Android arm64 引擎也以 `VoxLink-CLI-android-arm64-*` 发布，两者字节一致。

## 2. 目录结构

```text
VoxLink-app/
├── Cargo.toml                              # Rust workspace（version = 1.0.3）
├── app/
│   ├── legacy-go/                          # 已停用的 Go/Wails 源码（历史对照，不参与构建）
│   └── rust/
│       ├── desktop/
│       │   ├── crates/
│       │   │   ├── voxlink-core/           # 共享核心库 + ui_server（内嵌移动端静态资源）
│       │   │   └── voxlink-cli/            # CLI 可执行 voxlink
│       │   ├── src-tauri/                  # Tauri 2 桌面壳（bridge_call、窗口事件、设置存储）
│       │   ├── frontend/                   # 桌面静态前端（手写 HTML/CSS/JS，无 npm 构建）
│       │   ├── frontend-mobile/dist/       # 移动端静态前端（index.html + mobile-shim.js）
│       │   ├── lang/                       # 13 种语言 JSON（编译期内嵌）
│       │   └── platforms/{windows,linux,macos}/README.md
│       └── android/platforms/              # Android Gradle 工程（Kotlin）
├── docs/
│   ├── development.md                      # 本文
│   ├── cli-integration.md                  # CLI / 启动器 / Android sidecar 接入说明
│   └── android-acceptance-checklist.md     # 安卓真机验收清单
├── scripts/                                # 本地构建/测试/安卓辅助脚本
├── .github/workflows/{ci,release}.yml      # CI 与多平台发布
├── changelog-1.0.3.md                      # 版本更新说明（release 正文来源）
├── dist/                                   # 构建产物（gitignored）
├── build/                                  # 本地旧构建/临时目录（不参与当前构建）
└── voxlink-lab/                            # 本地联调运行记录（非构建必需）
```

> 前端是免构建的手写原生 HTML/CSS/JS。`frontend/` 与 `frontend-mobile/dist/` 是两份物理副本：
> 目前大部分业务 JS/CSS 完全一致，差异集中在 `index.html`、`mobile-layout.css`、`mobile-shim.js`、`update.js`。
> 修改共享业务文件时**两边都要同步**，并分别验证桌面 Tauri 与 Android WebView 两条路径。

## 3. 环境要求

| 目标 | 要求 |
|---|---|
| Rust 工具链 | Rust **1.85+**（见 `Cargo.toml` 的 `rust-version`），stable；需要 `rustfmt`、`clippy` |
| Windows 本地构建 | Visual Studio 2022 Build Tools（MSVC）+ Windows SDK；`scripts/*.cmd` 里固定了本机路径，换机器需按实际安装位置调整 |
| Tauri 桌面 UI | `cargo install tauri-cli --version '^2' --locked`；Windows 需要 WebView2（Win10/11 通常自带） |
| Linux 桌面 UI | GTK3 + WebKitGTK 4.1 等（CI 安装：`build-essential pkg-config file zip libgtk-3-dev libwebkit2gtk-4.1-dev librsvg2-dev libayatana-appindicator3-dev libssl-dev patchelf`） |
| macOS 桌面 UI | Xcode 命令行工具（CI 用 `macos-latest`） |
| Android APK | JDK 17、Android SDK（compileSdk 34）、Android NDK **26.3.11579264**（r26d）、Gradle Wrapper；本机默认路径见 `scripts/build-android.sh` |
| 脚本 Bash 环境 | Windows 上用 Git Bash 执行 `scripts/*.sh`；`.cmd` 脚本在仓库根目录用 `cmd /c ...` 调用 |

Android 签名材料（`app/rust/android/platforms/keystore.properties` 与 `keystore/voxlink-release.jks`）是**本地文件，已被 `.gitignore` 忽略**，不要提交、不要外泄。正式发布务必固定使用同一套密钥：`scripts/build-android.sh` 发现 `keystore.properties` 缺失时会自动生成一套新密钥（会导致覆盖安装签名不一致）；只直接跑 Gradle 且缺该文件时则退回 debug 签名。

## 4. 构建、运行与测试

### 4.1 常用命令速查

| 目的 | 命令（在 `VoxLink-app/` 根目录执行） | 产物 / 说明 |
|---|---|---|
| 格式化检查 | `cargo fmt --all -- --check` | CI lint 必过项 |
| 静态检查 | `cargo clippy -p voxlink-core -p voxlink-cli --all-targets -- -D warnings` | CI lint 必过项 |
| 跑核心 + CLI 单测（Windows） | `cmd /c "scripts\cargo-host-test.cmd" -p voxlink-core -p voxlink-cli` | 自动注入 MSVC/Windows SDK 环境，设 `CARGO_INCREMENTAL=0` |
| 跑核心 + CLI 单测（Linux/macOS/CI） | `cargo test -p voxlink-core -p voxlink-cli --no-fail-fast` | 当前用例数 800+，包含真实 loopback socket 用例 |
| 只跑某个测试 | `cargo test -p voxlink-core <测试名> -- --nocapture` | 本地可用 `cargo-host-test.cmd` 包一层 |
| 构建 CLI（主机） | `cargo build -p voxlink-cli --release` 或 `cmd /c scripts\cargo-host-build.cmd x86_64-pc-windows-msvc` | `target/release/voxlink(.exe)` |
| 构建桌面 UI（Windows） | `cmd /c scripts\tauri-build.cmd` | `target/release/voxlink-desktop.exe`（`--no-bundle` 单文件） |
| 本地多平台脚本 | `bash scripts/build-all.sh 1.0.3` | 会**先清空 `dist/VoxLink-*`**；只构建本机已装 target 的 CLI + Windows UI，适合本地预检 |
| 构建 Android | `bash scripts/build-android.sh`（或 `SKIP_RUST_BUILD=1 bash scripts/build-android.sh`） | 见 4.3，产出 Android CLI、APK 与 `SHA256SUMS-android-v1.0.3.txt` |
| 验 CLI 契约 | `./dist/VoxLink-CLI-windows-amd64-v1.0.3.exe describe --json` | 机器可读命令表、协议号、能力清单、事件表 |

> **Windows 直接跑 `cargo test` 链接失败（找不到 `dbghelp.lib` 等）** 是环境问题，不是代码问题：用 `scripts\cargo-host-test.cmd` 包一层即可。  
> 桌面 UI 必须在 `app/rust/desktop/src-tauri` 目录跑 `cargo tauri build --no-bundle`（或直接用 `scripts/tauri-build.cmd`），因为 `frontendDist` 相对 `tauri.conf.json` 解析。

### 4.2 CLI 开发

- 入口：`app/rust/desktop/crates/voxlink-cli/src/main.rs`。
  - 顶层特殊命令：`--help` / `-h` / `help`、`--version` / `version`、`describe --json`。
  - 其余命令由 `commands.rs::parse_args` 解析，`build_payload` 产出 JSON 字段，交给 `exec.rs::run` 执行；`modsync.rs` 专门处理 ModSync 子命令，`ui.rs` 处理 `ui serve`。
  - 全局参数：`--events ndjson`（长任务事件流）、`--timeout <duration>`（例如 `90s`、`5m`、`0` 不限时）、`--json <json>`（直接传参数 JSON 对象）。
- 当前共有 **37 条命令**（以 `describe --json` 的实时输出为准）：
  - `room create/join/leave/status/info/update/mods`
  - `lobby list/categories`
  - `settings get/save`
  - `relay status/list`
  - `net stun/ports`
  - `ticket list/poll/submit/detail/reply/retract/viewed/delete`
  - `modsync gate/download/state/wait/cancel/bypass/clear/skipped/note/host-status/rebuild/settings/settings save`
  - `ui serve`（本机回环 HTTP/WS 宿主，Android 和移动端 WebView 用）
- CLI 退出码：`0` 成功；`1` 业务失败（参数值不合法、当前状态不允许、服务端拒绝等）；`2` 用法错误（命令不存在或参数解析失败）。不要合并 `1` 和 `2`。
- 一次性命令与驻留进程的边界、NDJSON 字段说明见 [`docs/cli-integration.md`](cli-integration.md)。

### 4.3 Android 构建

入口：`scripts/build-android.sh`，流程：

1. 用 `scripts/cargo-android-build.cmd` 交叉编译三个 target（NDK clang API 21 链接器）：
   - `aarch64-linux-android` → `dist/VoxLink-CLI-android-arm64-v$VER`
   - `armv7-linux-androideabi` → `dist/VoxLink-CLI-android-armv7a-v$VER`
   - `x86_64-linux-android` → `dist/VoxLink-CLI-android-x86_64-TEST-v$VER`（只给模拟器测试）
2. 把 arm64 CLI 复制到 `app/rust/android/platforms/app/src/main/jniLibs/arm64-v8a/libvoxlink.so`。
3. 生成/复用本地 release keystore（缺失时会自动生成，见 3 的说明）。
4. 把 Android 工程复制到 ASCII 暂存目录（默认 `D:/Cache/voxlink-android-stage`；aapt2/lint 对中文路径不友好），执行 `gradlew.bat assembleRelease --no-daemon`，产出：
   - `dist/VoxLink-App-android-v$VER.apk`（正式包，当前只含 `arm64-v8a` 的 `libvoxlink.so`）
   - `dist/VoxLink-App-android-x86_64-TEST-v$VER.apk`（模拟器测试包）
5. 生成 `dist/SHA256SUMS-android-v$VER.txt`（覆盖 arm64 CLI、armv7a CLI、正式 APK）。

其他注意：

- `SKIP_RUST_BUILD=1` 可以跳过约 10 分钟的 Rust 交叉编译，但前提是 `target/<triple>/release/voxlink` 已经是最新。
- Android 工程是**零第三方依赖**的 Kotlin（framework API 自足），Gradle 使用仓库内 wrapper；`local.properties` 由脚本写入。
- `app/build.gradle` 的 `packaging.jniLibs.useLegacyPackaging = true` 与 Manifest 的 `android:extractNativeLibs="true"` 是**必须项**：`libvoxlink.so` 需要被解压到 `nativeLibraryDir` 才有执行权限供 `ProcessBuilder` 启动。
- 当前 APK 只内置 arm64-v8a；`VoxLink-CLI-android-armv7a-*` 作为独立资产发布，需要 32 位 APK 时要自行扩展 Gradle abiFilters/jniLibs。
- 当前 NDK r26 产物 LOAD 对齐是 4KB（`0x1000`）。如果后续要面向 Android 15 的 16KB 页设备或上架 Google Play，应在链接参数补 `-Wl,-z,max-page-size=16384`（或升级 NDK r27+）。

### 4.4 CI 与发布流水线

**`ci.yml`**（push `main` / PR 触发）：

- `lint`：`cargo fmt --all -- --check` + `cargo clippy -p voxlink-core -p voxlink-cli --all-targets -- -D warnings`。
- `test`：Ubuntu + Windows 两个 runner 跑 `cargo test -p voxlink-core -p voxlink-cli --no-fail-fast`。
- `android-arm64-smoke`：Ubuntu 上装 NDK r26d，只验证 `aarch64-linux-android` 能交叉编出 CLI（不跑 Gradle、不产 APK）。
- 失败时 workflow 会自动把日志尾巴开成 issue；Actions 日志下载受限时看 issue 即可。

**`release.yml`**（push tag `v*` 或 `[0-9]*`，或手动 `workflow_dispatch`（输入 `version`、`draft`，`draft` 默认 `true`））：

- `build` 矩阵 8 个 job：
  - CLI × 5：Windows amd64、Linux amd64、Linux arm64、macOS arm64、macOS amd64（macOS amd64 交叉构建 + Rosetta 冒烟，`experimental`）
  - UI × 3：Windows amd64、Linux amd64、macOS arm64
- CLI 产物过 UPX（失败自动保留未压缩产物）；UI 为 `cargo tauri build --no-bundle` 单文件，不压 UPX、不出安装包。
- `release` job 汇总产物到 `out/`，生成 `SHA256SUMS-v${VER}.txt`（覆盖 13 个 CI 文件），以 `changelog-${VER}.md` 为正文主体并追加下载说明，由 `softprops/action-gh-release@v2` 发布。
- **Android 资产不在这个 workflow 里**：APK 和 Android CLI 由本机 `scripts/build-android.sh` 构建后手动追加到 Release。
- 发布资产命名：
  - `VoxLink-CLI-<windows|linux|darwin>-<amd64|arm64>-v<VER>[.exe]`（CLI 另有同名 `.zip` 副本）
  - `VoxLink-UI-windows-amd64-v<VER>.exe`、`VoxLink-UI-linux-amd64-v<VER>`、`VoxLink-UI-darwin-arm64-v<VER>`
  - `VoxLink-App-android-v<VER>.apk`、`VoxLink-CLI-android-<arm64|armv7a>-v<VER>`
  - `SHA256SUMS-v<VER>.txt`、`SHA256SUMS-android-v<VER>.txt`

## 5. 架构与数据流

### 5.1 共享核心 `voxlink-core`

`ServiceState`（`service.rs`）是核心运行时聚合：`Lobby`、`ApiClient`、`LogUploadManager`、`UpdateManager`、`ModSyncService`、`EventBus`、`SessionCoordinator`、`Arc<RwLock<ConnState>>`、工单路径。构造时同时安装传输层活跃/判死钩子、STUN 探针日志、拓扑客户端等跨模块桥接。

主要模块划分：

| 模块 | 职责 |
|---|---|
| `engine/`（`engine.rs`、`peer.rs`、`signals.rs`） | 连接引擎主体：会话生命周期、信令分派、房客打洞、房主应答与桥接；`conn:state` 的 `p2p`/`direct`/`prelay`/`turn`/`fed` 阶段由这里推进 |
| `session/`（`coordinator.rs`、`runtime.rs`、`signaling.rs`、`transport/`、`heartbeat.rs`、`model.rs`） | 房间创建/加入/离开、会话运行循环、WebSocket 信令 + HTTP 轮询兜底、心跳与拓扑上报 |
| `relay/`（`auto.rs`、`candidates.rs`、`global.rs`、`pool.rs`、`golden.rs`、`precollect.rs`、`prewarm.rs`、`trickle.rs`、`trigger_v2.rs`） | 玩家中继自动编排（房内候选 + 全局大厅池）、候选池注册续约、黄金打洞/后台升级、热备与中继切换 |
| `protocol/`（`stun*.rs`、`punch_auth.rs`、`turn*.rs`、`std_turn.rs`、`rudp.rs`） | UDP STUN 探测/NAT 分类、打洞认证、TURN 客户端（RFC 5766 及 TCP/TLS 变体）、可靠 UDP 协议消息 |
| `transport/`（`rudp_conn.rs`、`udp_path.rs`） | 可靠 UDP 传输运行时、中继复用（relay mux）、路径切换与收发钩子 |
| `net/`（`bridge.rs`、`peer_server.rs`、`port_status.rs`、`udp_forward.rs`、`upnp.rs`） | 本地端口桥、语音/对等转发、`/info` 服务、监听端口探测、UPnP |
| `modsync/`（`env.rs`、`manifest.rs`、`resolver.rs`、`download.rs`、`segmented.rs`、`guest.rs`、`facade.rs`、`modrinth.rs`、`curseforge.rs`、`turn_mods.rs` 等） | 实例推断、房主清单发布、房客差异门控、双源解析、分段下载与缓存、直传/中继补模 |
| `overlay/`（`overlay.rs`、`topology.rs`、`name_moderation.rs`、`nat_display.rs`、`nat_labels.rs`） | 覆盖网络链路认证/分帧、拓扑调度、房名审核状态、NAT 展示文案 |
| `fed/`（`connect.rs`、`tunnel.rs`） | Happy Link 互通：房客直连桥与房主隧道 |
| `lobby.rs` / `api.rs` | 大厅/分类/房间列表/中继状态查询；对服务端 HTTP API 客户端与错误映射 |
| `update.rs` | 版本检查（GitHub / Gitee 双源）、下载、SHA-256 校验、安全替换与更新事件 |
| `settings.rs` / `language.rs` / `platform.rs` | `AppSettings` 持久化与校验；13 种语言包加载/匹配；端口探测、地址与平台工具 |
| `logfile.rs` / `logupload.rs` / `ticket.rs` / `feedback.rs` | 日志文件、日志上传样本、工单系统、匿名反馈 |
| `punch.rs` / `punch_driver.rs` / `punch_profile.rs` / `address_blacklist.rs` / `host_stun_array.rs` | 打洞策略与驱动、NAT 分级/参数调节、地址过滤、房主 STUN 数组 |
| `events.rs` / `contract.rs` / `service.rs` | 事件总线与事件格式、统一信封/错误码、服务状态装配 |
| `ui_server.rs` | 本机回环 HTTP/WS 服务器，内嵌 `frontend-mobile/dist` 静态资源，供 Android WebView/悬浮窗及 CLI `ui serve` 使用 |

> `voxlink-core` 中很多注释和常量对照 Go 版同名源文件保留语义（尤其是打洞时序、事件字段、错误码）；改这些常数前先看对应测试与 `engine_tests.rs`。

### 5.2 统一信封与事件契约

所有后端方法返回统一 JSON 信封（`contract.rs`）：

```json
{"ok":true,"data":{...}}
{"ok":false,"error":"ROOM_NOT_FOUND","code":"ROOM_NOT_FOUND","message":"房号不存在或密码不对"}
```

- `ErrorCode` 常用值：`NETWORK`、`INTERNAL`、`USAGE`、`INVALID_PARAMS`、`UNAUTHORIZED`、`BIND_FAILED`、`IO`、`ROOM_NOT_FOUND`、`SESSION_ACTIVE`、`PORT_NOT_LISTENING`、`BRIDGE_ERROR`、`NO_BACKEND`、`NETWORK_ERROR`、`NOT_IMPLEMENTED`。
- 事件总线 `EventBus` 是容量 1024 的 `tokio::sync::broadcast`；事件为 `{event, data, ts}`。经 CLI/NDJSON 输出时，对象形式的 `data` 会被**摊平**成 `{event,...,ts}`（键排序）；移动端 WebSocket 发送的是 `{event,data,ts}`（`data` 不摊平），由 `mobile-shim.js` 分发给 `window.runtime.EventsOn` 回调；桌面 Tauri 则以事件名 `event.event` 推送 payload `data`。
- `known_events()` 声明的公开事件：

| 事件 | 关键字段 | 说明 |
|---|---|---|
| `session:state` | `state`（`idle`/`hosting`/`in_room`）、`room` | 会话/房间状态变化；退出房间必须能收到 `idle` 回执 |
| `conn:state` | `phase`（`p2p`/`direct`/`prelay`/`turn`/`fed`）、`status`（`trying`/`failed`/`success`/`idle`）、`address`、`detail`、`nat`、`progress` | 连接流程；`address` 是给游戏填的本地桥接地址 |
| `signal` | `type`、`from`、`data`、`timestamp` | 原始信令（调试用） |
| `net:log` | `level`、`msg`、`ts` | 诊断日志，打洞失败原因/NAT/中继决策 |
| `modsync:progress` / `modsync:download` / `modsync:resolve` / `modsync:resolved` | `overallPct`/`done`/`total`/`current` 等 | ModSync 进度、下载结果、解析状态 |
| `log:uploaded` | `scope`、`ok`、`size` | 日志上传结果 |
| `update:progress` / `update:failed` / `update:ready` | `progress` / `error` / `version` | 应用更新流程 |

### 5.3 桌面端（Tauri 2）

数据流：

```text
frontend/*.js
  └─ VL.api → window.go.main.App.<Method>(...args)      [tauri-shim.js]
       └─ window.__TAURI__.core.invoke("bridge_call", { method, args })
            └─ src-tauri/src/commands.rs::bridge_call → dispatch(method, args)
                 └─ voxlink-core::ServiceState / SessionCoordinator / Engine / ...
  事件方向：EventBus → app.emit(event.event, data) → event.listen → window.runtime.EventsOn 回调
```

- `src-tauri/src/main.rs` 启动 `commands::run()`；`commands::run()` 管理三个状态：`BackendState`（`settings.json` 读写与语言包）、`LangStore`（嵌入 `app/rust/desktop/lang/*.json`）、`BusinessState`（`Arc<ServiceState>`）。
- `tauri.conf.json`：`frontendDist: "../frontend"`、`withGlobalTauri: true`、CSP 只允许 self / 内联样式 / `ipc:` / 本地回环、`bundle.active: false`（单文件便携 exe）、窗口 label 为 `"main"`。
- 桌面专属事件：`voxlink:ready`（前端 `RuntimeReady` 握手）、`voxlink:file-drop` + `voxlink:file-drop-target`（文件拖放目标解析）、`voxlink:window-close`（关闭前通知前端）。
- 窗口关闭：`CloseRequested` 会等 `shutdown(&business)` 完成（离开房间、清理会话）后再退出；`CloseWindow`/`QuitApp`/`Shutdown` 走 `shutdown_app`。

**桌面端适配必须记住的坑（1.0.3 修过一轮）：**

1. **Tauri event ACL**：`event.listen` 需要 capability 权限。`src-tauri/capabilities/default.json` 里必须有 `"windows": ["main"]` + `"permissions": ["core:default"]`（提供 `core:event:default`），且 `tauri.conf.json` 的 `app.security.capabilities` 包含 `"default"`。少了它，所有 `event.listen` 会被 ACL 拒绝，表现就是：后端正常打洞/切换中继/退房，但前端永远卡在"P2P 打洞进行中"、点离开也不回大厅。
2. **JSON 字符串参数要拆包**：前端 `VL.api("ListRooms", JSON.stringify({...}))` 传进来的第一个参数是**字符串**；桌面 `dispatch` 必须用 `parse_json_argument` / `serde_json::from_str` 解成对象后再交给 `lobby.list_rooms_value` 等结构体反序列化逻辑。Android 的 `ui_server::api_output` 也是先 `serde_json::from_str(body)` 再分发——两端必须按同一规则处理，否则会出现"手机正常、电脑报参数错误"的分裂。
3. **多参数调用**：`RememberUpdateChoice(choice, version)` 这类多参数方法，桌面 `bridge_call` 收到的是 `args` 数组（取 `args[0]`/`args[1]`）；移动端 `mobile-shim.js` 在 `args.length > 1` 时会发 JSON 数组，`ui_server::remember_update_choice` 要兼容数组/对象/纯字符串三种形态。`updatePromptAt` 写入 `settings.json`，取值 `later` 或 `skip:<version>`。
4. **方法对齐**：桌面 `commands.rs::dispatch` 与移动 `ui_server.rs::api_output` 的方法名/参数语义基本一一对应（设置、语言、大厅、会话、工单、日志上传、更新、ModSync、文件浏览等）。桌面额外有窗口控制、原生目录/文件选择、文件拖放解析；移动端把目录选择替换成内置 `FsList` 浏览器。新增/修改方法两边都要改，别只改一边。

`dispatch` 中的常用方法族（完整列表直接搜 `match method`）：

- 设置/语言：`GetSettings`、`SaveSettings`、`GetLangPack`
- 大厅/网络：`ListRooms`、`GetCategories`、`RoomInfo`、`RelayStatus`、`RelayList`、`GetStun`、`DetectMcPorts`
- 会话：`GetSessionState`、`GetConnState`、`CreateRoom`、`JoinRoom`、`LeaveRoom`、`SendRoomUpdate`、`GetRoomMods`
- 工单/反馈：`TicketList`、`TicketPoll`、`TicketSubmit`、`TicketDetail`、`TicketReply`、`TicketRetract`、`TicketViewed`、`TicketDelete`、`FeedbackSubmit`
- 日志与更新：`LogUploadStatus`、`LogUploadSetEnabled`、`CheckUpdate`、`GetUpdateState`、`StartUpdateDownload`、`ApplyUpdate`、`RememberUpdateChoice`、`AutoUpdateOnBoot`
- ModSync：`GetModSyncSettings`、`SaveModSyncSettings`、`InferInstanceFromDir`、`ModSyncGate`、`ModSyncBypass`、`ModSyncClearGate`、`ModSyncMarkSkipped`、`ModSyncTakePendingNote`、`ModSyncDownload`、`ModSyncCancelDownload`、`ModSyncDownloadState`、`ModSyncHostStatus`、`ModSyncRebuild`
- 桌面壳：`SelectModsDir`、`SelectDirectory`、`TicketPickFiles`、`FsList`、`OpenInBrowser`、`ResolveFileDropTarget`、`MinimizeWindow`、`ToggleMaximizeWindow`、`CloseWindow`/`QuitApp`/`Shutdown`、`Ready`/`RuntimeReady`/`FrontendReady`

### 5.4 Android 端（Kotlin 壳 + `libvoxlink.so`）

数据流：

```text
VoxLinkService（前台服务，dataSync）
  └─ ProcessBuilder(nativeLibraryDir/libvoxlink.so, "ui", "serve", "--portfile", filesDir/voxlink.port)
       env: VOXLINK_HOME=filesDir, VOXLINK_EXT_ROOT=/sdcard(外部存储根)
       └─ libvoxlink.so 是交叉编译的 voxlink-cli（ELF PIE，非 JNI 库）
            ├─ 监听 127.0.0.1:<随机端口>，原子写入 portfile: {"port":..., "token":...}
            ├─ GET /（rust-embed 提供 frontend-mobile/dist 静态页）
            ├─ POST /api/{method}（X-VoxLink-Token 或 ?token=，统一 JSON 信封）
            ├─ GET /api/lang、POST /api/upload（multipart，≤200MB）
            └─ GET /ws?token=...（推送事件，mobile-shim.js 分发）
MainActivity
  └─ WebView.loadUrl("http://127.0.0.1:<port>/?token=<token>")
       注入 addJavascriptInterface(Native(), "VoxLinkNative") 提供悬浮窗/存储权限开关
OverlayService（前台服务，specialUse）
  └─ OverlayApi → HttpURLConnection POST 127.0.0.1/api/{method}（直接复用同一后端）
```

- `VoxLinkService` 是引擎生命周期的唯一持有者：`startForegroundService` 拉起，读 stdout 逐行打 `LogVoxLink` 日志（`adb logcat -s VoxLink`），轮询 portfile 最多 10 秒（40 × 250ms），拿到端口/令牌后写 `EngineHolder`；`stopEngine` 先 `destroy()`，3 秒不退再 `destroyForcibly()`。
- `MainActivity` 只负责 WebView、附件选择、外链交给系统浏览器，以及根据生命周期通知 `OverlayService` 显隐：应用在前台时悬浮窗隐藏，`onPause`（切去 FCL/Pojav 等）时显示，`onResume` 时隐藏；`onDestroy` **不**停引擎服务。
- `VoxLinkService.stopWithTask="false"`、`OverlayService.stopWithTask="false"`：划掉应用卡片后房间仍由前台服务保活。
- 权限：`INTERNET`、`FOREGROUND_SERVICE` + `FOREGROUND_SERVICE_DATA_SYNC` / `FOREGROUND_SERVICE_SPECIAL_USE`、`POST_NOTIFICATIONS`、`SYSTEM_ALERT_WINDOW`、`MANAGE_EXTERNAL_STORAGE`（ModSync 浏览目录用，运行时引导用户去系统设置授权）。
- `OverlayService` 面板与设置页卡片：`mobile-shim.js` 检测 `window.VoxLinkNative` 后注入"游戏内悬浮窗"开关与"游戏文件访问权限"卡片；悬浮窗里的操作（大厅、建房、加房、地址复制、离开）全走本机 HTTP API。
- `mobile-shim.js` 还负责：从 URL/sessionStorage/cookie 取 token（并清理 URL 里的 token）；把 `SelectDirectory`/`SelectModsDir`/`TicketPickFiles` 映射到内置 `FsList` 目录浏览器（WebView 里没有原生对话框）；多参数调用序列化为 JSON 数组；`window.runtime.EventsOn` 通过 WebSocket 收事件并重连。

**Android 已知限制（设计使然或技术债）：**

- `/proc/net` 按 UID 隔离 → `net ports` 在 Android 上返回 `DETECT_FAILED`，UI 改为手填端口；建房需要显式 `--port`。
- `Android/data/<别的包名>/` 受跨 UID 隔离：只有启动器自己 exec 引擎（同 UID）才读得到其私有游戏目录，或者把目录放到公共存储/用 `VOXLINK_MODS_DIR` 指定。
- 安卓自更新不生效（`CheckUpdate` 只返回提示），升级由应用商店/手动安装负责。
- 当前 Gradle 配置只打 `arm64-v8a` 包；x86_64 只是模拟器测试变体。
- NDK r26 产物为 4KB 页对齐；面向 Android 15 16KB 页设备/Google Play 需补 `max-page-size=16384`。

### 5.5 CLI 与 `ui serve`

- CLI 即 Android 侧的 `libvoxlink.so`，也作为 `VoxLink-CLI-*` 独立发布；CLI 进程内 `SessionCoordinator` 持有当前会话，**没有跨进程 IPC**：一次性命令退出即丢会话，只有带 `--events ndjson` 且保持存活的进程才能持续操作房间（客户端断开后服务端靠心跳 TTL 过期）。
- `ui serve`（`voxlink-cli/src/ui.rs` + `voxlink-core/src/ui_server.rs`）：
  - 参数：`port`（默认 0 自动选端口）、`portfile`（可选，写 JSON `{port, token}`）、`token`（可选，否则随机 32 位 hex；随机源只用于守回环）。
  - 监听 `127.0.0.1`；路由 `/ws`、`/api/upload`、`/api/lang`、`/api/{method}`，其余 GET 走 `MobileAssets`（`frontend-mobile/dist` 编译期内嵌）。
  - 除静态资源外所有 `/api`、`/api/lang`、`/api/upload`、`/ws` 都要 token；`/api/{method}` 的 body 是参数 JSON/字符串/数组，统一由 `api_output` 映射到与桌面相同的信封。
  - 就绪日志输出到 stderr；stdout 保留信封与事件。
- `--client-tag`（≤10 字）、`serverUrl` 固定为编译期生产地址等参数边界见 `docs/cli-integration.md`。

## 6. 配置、环境变量与运行数据

### 6.1 环境变量

| 变量 | 作用 | 未设置时 |
|---|---|---|
| `VOXLINK_HOME` | 数据根目录（`settings.json`、`tickets.json`、`logs/`、`attachments/`、ModSync 配置/缓存等） | `dirs::config_dir()/VoxLinkApp`（Windows 通常 `%APPDATA%\VoxLinkApp`，Linux `~/.config/VoxLinkApp`，macOS `~/Library/Application Support/VoxLinkApp`） |
| `VOXLINK_EXT_ROOT` | 公共存储根目录，目录浏览与实例候选探测边界 | 空 = 不启用公共存储探测；Android 由 `VoxLinkService` 传外部存储根 |
| `VOXLINK_MODS_DIR` | 直接指定 mods 目录，跳过实例推断 | 按默认 `.minecraft/mods` / 启动器目录探测 |
| `VOXLINK_CLIENT_TYPE` | 日志上报客户端类型（`app`/`cli`/`mod`；Android 构建另有 `cfg!(target_os = "android")` 标记） | CLI 入口启动时自动设为 `cli`；桌面/安卓走默认 |

### 6.2 数据文件

| 路径（相对 `VOXLINK_HOME`） | 内容 |
|---|---|
| `settings.json` | `AppSettings`：`theme`、`language`、`clientTag`、`relayEnabled`、`autoUPnP`、`autoUpdate`、`logUploadEnabled`、`updatePromptAt` 等；`serverUrl` 读取时强制覆盖为 `DEFAULT_SERVER_URL`，不可改 |
| `tickets.json` | 本地工单列表（工单同步密钥/状态也在其中） |
| `logs/` | 运行日志与日志上传样本（`latest.log` 等） |
| `attachments/` | 工单附件（`/api/upload` 保存位置） |
| `modsync.json` / `modsync_cache.json` | ModSync 实例/目录设置与清单缓存状态，另含下载缓存目录 |
| Android `filesDir/voxlink.port` | 引擎启动时原子写入的 `{"port","token"}`，不是持久配置 |

`.gitignore` 明确禁止把 `dist/`、`build/source`、`*.exe`、`*.so`、日志、keystore、`*.syso` 以及运行期个人数据入库。**`frontend/` 与 `frontend-mobile/dist/` 是源码**，不要被根目录的 `/dist/` 规则误导。

## 7. 开发约定与变更清单

### 7.1 新增/修改后端方法

1. 在 `voxlink-core` 实现逻辑并返回 `Envelope`（错误用 `CoreError`/`ErrorCode`，不要自己拼错误 JSON）。
2. 同时接两处分发：
   - 桌面：`app/rust/desktop/src-tauri/src/commands.rs::dispatch`
   - 移动/Android：`app/rust/desktop/crates/voxlink-core/src/ui_server.rs::api_output`
3. 参数格式保持一致：`ui_server` 对 body 做 `serde_json::from_str`；桌面第一个参数如果是前端 `JSON.stringify` 出来的字符串，用 `parse_json_argument` 解包，不要直接交给结构体 `from_value`。
4. 前端通过 `VL.api("MethodName", ...)` 调用；若新方法需要在 Android 上可用，把它加进 `frontend-mobile/dist/assets/js/mobile-shim.js` 的 `APP_METHODS`（对话框类加 `DIALOG_METHODS`）。
5. 新增推送事件：走 `ServiceState.events.emit(name, data)`，并把字段加进 `events.rs::known_events()`；桌面 `serve` 循环会自动 `app.emit(event.event, data)`。
6. 补测试：核心单测放模块内 `*_tests.rs`；`ui_server.rs` 已有 loopback 握手/API 测试可参照；桌面设置/分发测试在 `src-tauri` 对应模块。

### 7.2 前端改动

- 桌面与移动前端是两份副本：改共享文件（`core.js`、`app.js`、`lobby.js`、`room.js`、`modsync.js` 等）时同步 `frontend/` 与 `frontend-mobile/dist/`，并只把移动差异留在 `mobile-shim.js` / `mobile-layout.css` / `index.html` / `update.js`。
- 新加 JS 文件要在两边的 `index.html` 都按顺序引入（`mobile-shim.js` / `tauri-shim.js` 必须先于 `core.js`）。
- 不要在桌面页面引入 npm/构建步骤；`tauri.conf.json` 的 CSP 默认禁止外部脚本与外部网络，只允许 `ipc:` 和本地回环（`http://127.0.0.1:*` / `localhost`）。
- 新增语言 key：同步更新 `app/rust/desktop/lang/` 下 13 个 JSON（嵌套 JSON 会被 `LanguageStore` 以 `.` 展平）；`lang.rs` 与 `language.rs` 内嵌的是同一目录，测试会检查 13 个包。

### 7.3 Tauri 权限与桌面壳

- 从 WebView/JS 侧使用任何 Tauri 插件/核心 API（事件监听、对话框、opener 等）前，确认 `src-tauri/capabilities/default.json` 有对应 permission，并在 `tauri.conf.json` 的 `capabilities` 注册；`tauri-build` 会生成 `gen/schemas/`。Rust 侧直接调用插件扩展（如 `commands.rs` 里的目录选择）不走 JS ACL。
- `bridge_call` 是唯一注册的 Tauri command；其他能力都通过它按方法名分发。新增窗口事件要同时考虑 `tauri-shim.js` 中的 Wails 兼容层。
- 修改 CSP 时保持最小权限，不要引入 `unsafe-eval` 或任意外部域。

### 7.4 Android 改动

- 引擎二进制必须是 PIE、命名为 `lib*.so`、放进 `jniLibs/<abi>/`，并保持 `useLegacyPackaging = true` / `extractNativeLibs = true`；执行前禁止放在外部存储。
- 主界面走 `mobile-shim.js` → `/api/{method}`；悬浮窗走 `OverlayApi` 的 `HttpURLConnection`。两者共用 `EngineHolder` 的端口/token，新增 API 无需改传输层。
- 前台服务类型、权限变更要同步 `AndroidManifest.xml` 与通知渠道；用户可见的悬浮窗/存储授权入口在 `MainActivity.Native`（暴露为 `window.VoxLinkNative`）。
- 改 `build.gradle` 版本时同时改 `versionCode`（递增整数）和 `versionName`。

### 7.5 版本号与发布检查清单

版本号出现在 5 处，必须同步：

1. `Cargo.toml` 的 `[workspace.package] version`
2. `app/rust/desktop/crates/voxlink-core/src/lib.rs` 的 `APP_VERSION`
3. `app/rust/desktop/src-tauri/tauri.conf.json` 的 `version`
4. `app/rust/android/platforms/app/build.gradle` 的 `versionName`（并递增 `versionCode`）
5. `changelog-<version>.md`（release 正文来源；CI 会追加下载说明）

发布步骤：

1. 跑 `cargo fmt --all -- --check`、`cargo clippy ... -D warnings`、核心+CLI 测试（Windows 用 `scripts\cargo-host-test.cmd`）。
2. 本地 `cmd /c scripts\tauri-build.cmd` 验证桌面 exe；Android 改动用 `bash scripts/build-android.sh` 出包并按 [`android-acceptance-checklist.md`](android-acceptance-checklist.md) 真机验收。
3. 提交并打 tag（`1.0.x` 或 `v1.0.x`，CI 两形态都收），推送到 GitHub 触发 `release.yml`；等 8 个 build + release job 成功，核对 `SHA256SUMS-v<ver>.txt` 与线上资产大小/摘要。
4. 把本地产出的 Android 资产（APK、arm64/armv7a CLI、`SHA256SUMS-android-v<ver>.txt`）补到 Release。
5. Gitee 镜像需要另行同步同名 Release 资产和校验和文件；替换旧资产时注意先删后传并保留未变更的 Android 资产。

## 8. 排障与相关文档

| 现象 | 先查什么 |
|---|---|
| 桌面端大厅不加载、提示参数错误 | `commands.rs::dispatch` 的 `ListRooms` 是否拆包 JSON 字符串；对照 `ui_server::api_output` |
| 桌面端卡在"打洞中"、点离开没反应、所有进度/日志不刷新 | `src-tauri/capabilities/default.json` 与 `tauri.conf.json` 的 `capabilities`；确认 `core:default` 生效、`event.listen` 可用 |
| Windows 测试链接报 `dbghelp.lib` | 用 `scripts\cargo-host-test.cmd`，不要直接裸 `cargo test` |
| Android 引擎起不来 | `adb logcat -s VoxLink`；检查 `nativeLibraryDir/libvoxlink.so` 是否存在、`useLegacyPackaging`、portfile 权限与 10 秒超时 |
| Windows 构建磁盘占用大 | `target/` 的 debug/release 缓存很大，CI 缓存在线，不在仓库里；清理前确认无本地任务占用 |

相关文档：

- [`docs/cli-integration.md`](cli-integration.md)：CLI 契约、NDJSON 事件、启动器与 Android sidecar 接入。
- [`docs/android-acceptance-checklist.md`](android-acceptance-checklist.md)：安卓真机验收项与已知限制。
- [`changelog-1.0.3.md`](../changelog-1.0.3.md)：1.0.3 变更说明。
- Issue：`https://github.com/AUGUHDAR/VoxLink-app/issues`（附双方日志与网络环境）。