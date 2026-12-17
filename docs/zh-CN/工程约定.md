# 工程约定

给改 VoxLink App 源码的人看。对外接入文档从 [README](README.md) 开始。

## 仓库结构

只有一套 Rust 核心 `voxlink-core`，外面三个壳：

- **桌面版**：`app/rust/desktop/src-tauri` 的 Tauri 2 窗口；界面在 `app/rust/desktop/frontend/`，手写 HTML/CSS/JS，没有 npm 构建。`bridge_call` 转发核心调用，Tauri 事件转发 `EventBus`。
- **CLI**：`app/rust/desktop/crates/voxlink-cli`，二进制名 `voxlink`，无图形依赖。命令表在 `commands.rs`，执行在 `exec.rs`，信封/NDJSON/退出码在 `output.rs`。
- **安卓版**：`app/rust/android/platforms` 的 Kotlin 工程。Rust CLI 交叉编译后改名 `libvoxlink.so`，以 `ui serve` 运行；WebView 加载 `ui_server` 内嵌的移动端页面；`OverlayService` 调同一套本地 HTTP API。

`app/legacy-go/` 的旧 Go/Wails 代码已停用，只作对照。

```text
app/rust/desktop/
├── crates/voxlink-core/src/   # 核心 + ui_server + events + protocol + session + modsync ...
├── crates/voxlink-cli/src/    # commands.rs, exec.rs, output.rs, modsync.rs, ui.rs, settings.rs
├── src-tauri/                 # commands.rs（分发）、capabilities/default.json、tauri.conf.json
├── frontend/                  # 桌面前端
├── frontend-mobile/dist/      # 被 ui_server 用 RustEmbed 内嵌的移动端前端
└── lang/                      # 13 份语言 JSON
```

协议常量在 `voxlink-core/src/lib.rs`：`APP_VERSION`、`CLIENT_PROTOCOL_VERSION = 7`、`DEFAULT_SERVER_URL`。

## 核心模块

`service.rs` 的 `ServiceState` 组装 `Lobby`、`ApiClient`、`LogUploadManager`、`UpdateManager`、`ModSyncService`、`EventBus`、`SessionCoordinator`、`ConnState` 和传输层钩子。

- `session/`、`engine/`：建房/加房/退房、信令（WebSocket，失败退回 HTTP 轮询）、心跳、连接引擎、房主应答、端口桥接。
- `protocol/`、`transport/`、`punch*.rs`：STUN/NAT 探测、打洞认证、TURN 客户端、RUDP 消息、可靠 UDP 传输、打洞策略。
- `relay/`、`net/`、`fed/`：房内/大厅中继候选、自动中继编排、路径升级、本地端口桥接、UPnP、Happy Link 隧道。
- `lobby.rs`、`api.rs`、`modsync/`、`overlay/`、`update.rs`、`ticket.rs`、`feedback.rs`、`logfile.rs`、`logupload.rs`、`settings.rs`、`language.rs`、`platform.rs`：服务端接口和业务功能。
- `ui_server.rs`：`127.0.0.1` 上的 axum 服务，内嵌 `frontend-mobile/dist`，路由 `/api/{method}`、`/api/lang`、`/api/upload`、`/ws`，带 token 鉴权。

连接流程：STUN 探测/NAT 分类 → 按策略打洞（`p2p`）→ 直连桥接（`direct`），或退回 TURN/玩家中继（`prelay`/`turn`）→ 后台继续打洞成功后切回 `direct`。游戏流量走可靠 UDP 传输，信令只交换地址。

## 约定和易踩点

**信封**：`{ok:true,data}` 或 `{ok:false,error,code,message}`；`code` 给程序判断，`message` 给人看。CLI 会把键排序并按 Go 风格做 HTML 转义，保持和旧版逐字节兼容，改 `output.rs` 时注意别破坏。

**事件**：`EventBus` 是容量 1024 的 broadcast。核心会发 `session:state`、`conn:state`、`signal`、`net:log`、`modsync:*`、`log:uploaded`、`update:*`。CLI NDJSON 把对象 `data` 摊平；`/ws` 包成 `{event,data,ts}`；桌面端用事件名做 Tauri emit。`ui_server` 的 token 可走 `?token=` 或请求头 `X-VoxLink-Token`；未知方法返回 `NO_SUCH_METHOD`。

**CLI 兼容**：`commands.rs` 大体复刻旧 Go CLI/启动器约定（参数解析、两词匹配、默认值、错误码、`describe --json` 字段、`knownDefects`）。不要悄悄修已知怪癖，要改就同步更新 `describe` 和启动器预期。

**桌面端坑点**：
- `event.listen` 要 capability 权限。`src-tauri/capabilities/default.json` 给 `main` 窗口 `"core:default"`，`tauri.conf.json` 的 `capabilities` 包含 `"default"`。少了它所有后端事件都会被 ACL 拒掉，界面看起来像卡死。
- 前端桥经常把参数作为 JSON 字符串传进来；`dispatch` 要先 `parse_json_argument` 解包（和 `ui_server` 的 `serde_json::from_str(body)` 对齐），否则会一端正常一端报 `INVALID_PARAMS`。
- 多参数方法以数组传入；`mobile-shim.js` 在参数多于一个时发数组。`RememberUpdateChoice` 兼容数组/对象/字符串，`updatePromptAt` 存 `later` 或 `skip:<版本>`。
- `commands.rs::dispatch` 和 `ui_server.rs::api_output` 的共享方法要保持一一对应。桌面独有：窗口控制、原生文件/目录选择、拖放解析；移动端把对话框换成 `FsList` 和文件输入。
- 关窗口前会先 `shutdown(&business)` 清会话。

**前端副本**：`frontend/` 和 `frontend-mobile/dist/` 是两份副本，公共 JS/CSS 双向同步；移动端独有文件是 `mobile-shim.js`、`mobile-layout.css`、`index.html`、`update.js`。新增 JS 要按顺序加进两边 `index.html`，shim 在 `core.js` 前加载。语言文案在 `app/rust/desktop/lang/`（13 份），按点号展平。

**安卓坑点**：
- `VoxLinkService` 启动 `nativeLibraryDir/libvoxlink.so ui serve --portfile <filesDir>/voxlink.port`，设 `VOXLINK_HOME`、`VOXLINK_EXT_ROOT`，输出打到 logcat tag `VoxLink`，最多等 10 秒读 `voxlink.port`。
- 保持 PIE、`lib*.so` 命名、放 `jniLibs/`、`useLegacyPackaging = true` 和 `extractNativeLibs="true"`。NDK r26 产物按 4KB 页对齐；要支持 16KB 页设备或 Google Play 需要加 `-Wl,-z,max-page-size=16384` 或升 NDK r27+。
- `MainActivity` 的 WebView 加载 `http://127.0.0.1:<port>/?token=...`，暴露 `window.VoxLinkNative`；`mobile-shim.js` 把 `window.go.main.App` 映射到 `POST /api/{method}`，`EventsOn` 接到 `/ws?token=...`。
- `OverlayService` 是共用 `EngineHolder` 的 `specialUse` 前台服务；两个服务都设了 `stopWithTask="false"`。
- `/proc/net` 按 UID 限制（`DETECT_FAILED`）；读不到别的应用的 `Android/data/<package>`；安卓不启用应用内更新。

## 改动清单

**加/改后端方法**
1. 逻辑写在 `voxlink-core`，返回 `Envelope`；错误用 `ErrorCode`/`APIError`。
2. 桌面 `src-tauri/src/commands.rs::dispatch` 和移动 `ui_server.rs::api_output` 两处都要接；保持两边 JSON 字符串解包一致。
3. 移动端新方法加进 `frontend-mobile/dist/assets/js/mobile-shim.js` 的 `APP_METHODS`（对话框相关的在 shim 或 `DIALOG_METHODS` 里处理，`SelectDirectory` 等是前端 shim 行为）。
4. 新事件通过 `ServiceState.events` 发，并登记到 `events.rs::known_events()`；只有属于稳定启动器契约的才加到 CLI 的 `output::known_events()`。
5. 补测试（各模块 `*_tests.rs`、`ui_server` 回环测试、`cli_tests`）。

**版本与发布**
版本号在 `Cargo.toml` 的 `[workspace.package] version`、`voxlink-core/src/lib.rs` 的 `APP_VERSION`、`src-tauri/tauri.conf.json`、`app/rust/android/platforms/app/build.gradle`（`versionName` 和 `versionCode`）四处，再写 `changelog-<版本>.md`。

`ci.yml` 跑 fmt/clippy/单测 + Android arm64 CLI 交叉编译检查。`release.yml` 构建 5 个 CLI 和 3 个桌面 UI，生成 `SHA256SUMS-v<版本>.txt`，推 tag 时发 GitHub Release。安卓 APK/CLI 和安卓校验和手动上传；Gitee 同名文件也手动同步。

## 构建和测试（简短版）

```bash
cargo fmt --all -- --check
cargo clippy -p voxlink-core -p voxlink-cli --all-targets -- -D warnings
cargo test -p voxlink-core -p voxlink-cli --no-fail-fast
# Windows：cmd /c "scripts\cargo-host-test.cmd" -p voxlink-core -p voxlink-cli

cargo build -p voxlink-cli --release             # target/release/voxlink
cmd /c scripts\tauri-build.cmd                    # target/release/voxlink-desktop.exe
bash scripts/build-android.sh                     # 需要 JDK 17、SDK 34、NDK r26d
```

`scripts/*.cmd` 里硬编码了本机 Windows 的 VS/SDK 路径；安卓 SDK/JDK/Gradle 默认路径也在脚本里，按机器改或设环境变量。`scripts/build-all.sh <版本>` 会先删掉 `dist/VoxLink-*`。安卓签名配置（`keystore.properties`、`keystore/`）在本地且被 gitignore，换密钥会导致无法覆盖安装。