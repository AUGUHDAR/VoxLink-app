# VoxLink App 开发文档

对应仓库当前 `main` 分支的 Rust 版代码。`app/legacy-go/` 是停用的旧 Go/Wails 实现，只留作对照，不参与构建和发版。

## 项目结构

只有一套联机核心 `voxlink-core`，外面有三个入口：

- **桌面版**：Tauri 2 窗口程序。`src-tauri` 通过 `bridge_call` 调核心，前端是 `app/rust/desktop/frontend/` 里的手写 HTML/CSS/JS，没有 npm 构建步骤。
- **CLI**：`voxlink-cli` 编译出的 `voxlink`，纯 Rust，无图形依赖。每条命令输出一行 JSON，长任务加 `--events ndjson` 持续推事件。
- **安卓版**：`app/rust/android/platforms` 的 Kotlin 工程。联机逻辑不在 Kotlin 里，而是把同一个 CLI 交叉编译成可执行文件，改名为 `libvoxlink.so`，启动后跑 `ui serve`。App 界面是 WebView，加载 `127.0.0.1` 上引擎提供的移动端页面；悬浮窗也直接调这个本地 HTTP 接口。

先记住两件事：

- `libvoxlink.so` 是可执行文件（ELF PIE），不是 JNI 库，不能 `System.loadLibrary` 调用。它和发布资产里的 `VoxLink-CLI-android-arm64` 逐字节相同。
- `frontend/` 和 `frontend-mobile/dist/` 是两份前端副本。大部分业务 JS/CSS 一样，差异在 `index.html`、`mobile-layout.css`、`mobile-shim.js`、`update.js`；改公共文件两边都要改。

```text
VoxLink-app/
├── Cargo.toml
├── app/
│   ├── legacy-go/                     # 已停用
│   └── rust/
│       ├── desktop/
│       │   ├── crates/voxlink-core/   # 核心库 + ui_server
│       │   ├── crates/voxlink-cli/    # CLI
│       │   ├── src-tauri/             # 桌面壳
│       │   ├── frontend/              # 桌面前端
│       │   ├── frontend-mobile/dist/  # 移动端前端（编进 ui_server）
│       │   └── lang/                  # 13 种语言
│       └── android/platforms/         # 安卓 Gradle 工程
├── docs/development.md
├── scripts/
├── .github/workflows/{ci,release}.yml
├── changelog-<版本>.md
└── dist/                              # 构建产物，不进 git
```

协议版本在 `voxlink-core/src/lib.rs`：`CLIENT_PROTOCOL_VERSION = 7`，默认服务器 `https://link.voxdev.top`。

## 环境

- Rust 1.85+（stable），要装 rustfmt 和 clippy。
- Windows 要 Visual Studio 2022 Build Tools（MSVC）和 Windows SDK。`scripts/*.cmd` 里写死了本机路径，换机器要按实际安装位置改。
- 桌面版要装 Tauri CLI：`cargo install tauri-cli --version '^2' --locked`。Linux 另外要 GTK3、WebKitGTK 4.1 等系统库（包名见 `.github/workflows/release.yml`）；macOS 要 Xcode 命令行工具。
- 安卓版要 JDK 17、Android SDK（compileSdk 34）、NDK `26.3.11579264`（r26d）。脚本默认用 `D:/Env/android/sdk`、`D:/Env/jdk/jdk-17`、`D:/Cache/gradle`，可以用环境变量覆盖。
- 安卓签名用的 `keystore.properties` 和 `keystore/` 已被 gitignore。正式发版要固定用一套密钥；`build-android.sh` 缺配置时会自动生成新的，签名一变旧版本就没法覆盖安装。

## 构建

在仓库根目录执行：

```bash
# 格式 + 静态检查
cargo fmt --all -- --check
cargo clippy -p voxlink-core -p voxlink-cli --all-targets -- -D warnings

# 单测
cargo test -p voxlink-core -p voxlink-cli --no-fail-fast
# Windows 用这个包一层，它会加载 MSVC/SDK 环境并设 CARGO_INCREMENTAL=0
cmd /c "scripts\cargo-host-test.cmd" -p voxlink-core -p voxlink-cli
```

Windows 直接 `cargo test` 可能报 `dbghelp.lib` 之类的链接错误，用 `cargo-host-test.cmd` 就行。

**CLI**：

```bash
cargo build -p voxlink-cli --release
./target/release/voxlink describe --json
```

Windows 也可以用 `cmd /c scripts\cargo-host-build.cmd x86_64-pc-windows-msvc`。

**桌面版**：

```bash
cmd /c scripts\tauri-build.cmd
# 等价于在 app/rust/desktop/src-tauri 下跑 cargo tauri build --no-bundle
# 产物：target/release/voxlink-desktop.exe
```

`tauri.conf.json` 里 `frontendDist` 指向 `../frontend`，`bundle.active` 为 `false`，只出单文件；CSP 只允许本地回环和 `ipc:`。`scripts/build-all.sh <版本>` 可以一次编本机已装 target 的 CLI 和 Windows 桌面版，但开头会删掉 `dist/VoxLink-*`。

**安卓版**：

```bash
bash scripts/build-android.sh
SKIP_RUST_BUILD=1 bash scripts/build-android.sh   # 跳过 Rust 交叉编译
```

脚本依次做这几件事：

1. 用 `scripts/cargo-android-build.cmd` 编 `aarch64-linux-android`、`armv7-linux-androideabi`、`x86_64-linux-android`，产物是 `dist/VoxLink-CLI-android-*`（x86_64 带 `-TEST`，只给模拟器）。
2. 把 arm64 CLI 复制成 `app/rust/android/platforms/app/src/main/jniLibs/arm64-v8a/libvoxlink.so`。
3. 把 Android 工程复制到纯 ASCII 目录（默认 `D:/Cache/voxlink-android-stage`，aapt2 处理中文路径有问题），跑 Gradle 构建。
4. 产出 `dist/VoxLink-App-android-v<版本>.apk`（目前只有 `arm64-v8a`）和 x86_64 测试包，写 `SHA256SUMS-android-v<版本>.txt`。

`build.gradle` 的 `useLegacyPackaging = true` 和 Manifest 的 `extractNativeLibs="true"` 必须保留，否则 `.so` 不会被解压到 `nativeLibraryDir`，`ProcessBuilder` 没法执行。当前 NDK r26 产物按 4KB 页对齐；如果以后要支持 Android 15 的 16KB 页设备或上架 Google Play，需要加 `-Wl,-z,max-page-size=16384` 或升 NDK r27+。

## CI 和发布

- `ci.yml`：push `main` 或 PR 时跑 fmt、clippy、Linux/Windows 单测，以及一次 Android arm64 CLI 交叉编译检查（不跑 Gradle）。失败会自动开 issue 贴日志尾巴。
- `release.yml`：推 tag（`1.0.3` 或 `v1.0.3` 都认）或手动触发。构建 5 个 CLI（Windows amd64、Linux amd64/arm64、macOS arm64/amd64）和 3 个桌面 UI（Windows amd64、Linux amd64、macOS arm64）；CLI 过 UPX，UI 不压。最后生成 `SHA256SUMS-v<版本>.txt`（13 个文件），用 `changelog-<版本>.md` 加下载说明发 GitHub Release。手动触发时 `draft` 默认 `true`，推 tag 时不是草稿。
- 安卓包不在 workflow 里，本地跑 `scripts/build-android.sh` 后手动传 Release。Gitee 镜像同样手动同步，覆盖时先删后传，别漏掉安卓包和校验和。

## 代码结构

### 核心 `voxlink-core`

`ServiceState`（`service.rs`）把各项服务拼在一起：`Lobby`、`ApiClient`、`LogUploadManager`、`UpdateManager`、`ModSyncService`、`EventBus`、`SessionCoordinator` 和最近的 `ConnState`。构造时还挂了传输层活跃/断链钩子、STUN 日志和拓扑客户端，改 `service.rs`、`events.rs` 或日志模块前先看谁在用它。

按职责分块：

- `session/`、`engine/`：建房/加房/退房、信令（WebSocket，断了退回 HTTP 轮询）、心跳；连接引擎、打洞调度、房主应答、桥接。`conn:state` 的 `p2p` / `direct` / `prelay` / `turn` / `fed` 由这里推进。
- `protocol/`、`transport/`、`punch*.rs`：STUN 探测和 NAT 分类、打洞认证、TURN 客户端（含 TCP/TLS 和标准 TURN）、RUDP 消息、可靠 UDP 传输、打洞策略和参数。
- `relay/`：房内候选、大厅全局候选池、注册续约、自动中继编排、后台路径升级。
- `net/`、`fed/`：本地端口桥接、语音/对等转发、端口探测、UPnP；Happy Link 互联隧道。
- 业务：`lobby.rs` / `api.rs`（大厅和房间）、`modsync/`（房主模组清单、差异、Modrinth/CurseForge、分段下载缓存）、`overlay/`（房名审核、NAT 文案、拓扑）、`update.rs`、`ticket.rs`、`feedback.rs`、`logfile.rs`、`logupload.rs`、`settings.rs`、`language.rs`、`platform.rs`。
- `ui_server.rs`：`127.0.0.1` 上的 HTTP/WS 服务，路由有 `/api/{method}`、`/api/lang`、`/api/upload`、`/ws`，其余请求返回内嵌的 `frontend-mobile/dist` 静态文件。桌面和安卓的接口本质上是同一批方法的两套转发。

一次连接大概这样走：房主 `room create`、房客 `room join` 后，会话层连信令服务器交换地址和打洞候选。房客侧 `engine` 先 STUN 探测 NAT，再按策略打洞；直连通了由 `net::bridge` 在本地开端口桥接游戏流量，状态进 `direct`。打洞失败就进中继：先试标准 TURN（RFC 5766），不行就从大厅候选池找合适玩家做中继，对应 `prelay` / `turn`。连上中继后后台还会继续打洞，成功后切回 `direct`，不丢已发数据。游戏流量走 `transport` 的可靠 UDP。信令服务器只交换连接前的地址，不经手游戏数据。

### 返回格式和事件

接口统一返回：

```json
{"ok":true,"data":{...}}
{"ok":false,"error":"ROOM_NOT_FOUND","code":"ROOM_NOT_FOUND","message":"房号不存在或密码不对"}
```

程序判断看 `code`，`message` 只给人看。错误码定义在 `contract.rs`。

事件走 `EventBus`（`events.rs`，容量 1024 的 broadcast），公开事件列在 `known_events()`：

- `session:state`：`state` 为 `idle` / `hosting` / `in_room`，`room` 是房间信息。
- `conn:state`：`phase`、`status`、`address`（本地桥接地址）、`detail`、`nat`、`progress`。
- `net:log`：`level` + `msg`。
- `modsync:progress` / `modsync:download` / `modsync:resolve` / `modsync:resolved`、`log:uploaded`、`update:progress` / `update:failed` / `update:ready`、`signal`。

同一条事件在三处格式不同：CLI 的 NDJSON 会把对象 `data` 摊平到顶层（`{event,...,ts}`）；`/ws` 发 `{event,data,ts}`；桌面 Tauri 直接 `emit(event.event, data)`。

### 桌面端

前端 `VL.api(...)` → `window.go.main.App.<方法>` → `tauri-shim.js` 转成 `core.invoke("bridge_call", {method, args})` → `src-tauri/src/commands.rs::dispatch` → `ServiceState`。后端事件由 `run()` 里订阅 `EventBus` 的循环 `app.emit` 出去。关闭窗口时先等 `shutdown(&business)` 清掉会话再退出。

容易踩的坑：

- `event.listen` 依赖 capability。`capabilities/default.json` 要给 `"main"` 窗口 `"core:default"`，`tauri.conf.json` 的 `capabilities` 也要包含 `"default"`。少了它事件全被 ACL 拒掉，界面会卡在"打洞中"、退出也没回执。
- 前端传参经常是 JSON 字符串，比如 `VL.api("ListRooms", JSON.stringify({...}))`。`dispatch` 要先用 `parse_json_argument` / `serde_json::from_str` 解包；安卓的 `ui_server::api_output` 也是先 `serde_json::from_str(body)`，两边要一致，不然会出现一端正常一端报参数错误。
- 多参数方法（如 `RememberUpdateChoice("later", version)`）传的是 `args` 数组；移动端 `mobile-shim.js` 在参数多于一个时发 JSON 数组，`ui_server` 要兼容数组/对象/纯字符串。`updatePromptAt` 存 `later` 或 `skip:<版本>`。
- `commands.rs::dispatch` 和 `ui_server.rs::api_output` 的方法基本一一对应，加方法或改参数两边都要动。桌面多了窗口控制、原生目录/文件选择、文件拖放解析；安卓用内置 `FsList` 代替目录选择。

### 安卓端

`VoxLinkService` 是前台服务，负责引擎进程：启动 `nativeLibraryDir/libvoxlink.so ui serve --portfile <filesDir>/voxlink.port`，设 `VOXLINK_HOME=filesDir`、`VOXLINK_EXT_ROOT=外部存储根`，把引擎输出打到 logcat（tag `VoxLink`），最多等 10 秒读 `voxlink.port`（`{"port","token"}`）写进 `EngineHolder`。停服务先 `destroy()`，3 秒不退再强杀。

`MainActivity` 用 WebView 加载 `http://127.0.0.1:<port>/?token=<token>`，通过 `addJavascriptInterface(Native(), "VoxLinkNative")` 提供悬浮窗和存储权限开关。`mobile-shim.js` 把 `window.go.main.App` 转成带 `X-VoxLink-Token` 的 `POST /api/<方法>`，把 `EventsOn` 接到 `/ws?token=...`；对话框方法改成内置 `FsList` 浏览页。

`OverlayService` 是另一个前台服务（`specialUse`），画悬浮球和面板，共用 `EngineHolder` 的端口/token 调 `/api/GetSessionState`、`/api/CreateRoom`、`/api/JoinRoom` 等。应用在前台时隐藏，`onPause` 切去游戏时显示，`onResume` 回来隐藏；两个服务都设了 `stopWithTask="false"`，划掉任务卡不会停引擎。

安卓限制：

- `/proc/net` 按 UID 隔离，`net ports` 返回 `DETECT_FAILED`，UI 改成手动填端口。
- `Android/data/<别的包名>` 读不到，除非启动器自己 exec 引擎（同 UID）；公共存储和 `VOXLINK_MODS_DIR` 不受影响。
- 安卓自更新不生效，`CheckUpdate` 只返回提示。
- 包内 `.so` 目前只有 `arm64-v8a`，x86_64 只是模拟器测试包。

### CLI

入口在 `voxlink-cli/src/main.rs`。`--help`、`--version`、`describe --json` 单独处理，其余由 `commands.rs` 解析参数、`exec.rs` 执行。当前 37 条命令，分 `room`、`lobby`、`settings`、`relay`、`net`、`ticket`、`modsync` 和 `ui serve`。用 `describe --json` 能拿到实时的命令表、协议号和能力列表。

- 全局参数：`--events ndjson`、`--timeout <时长>`（`90s`、`5m`，`0` 不限）、`--json <对象>`。
- 一次性命令打印结果后就退出，但会话只活在当前进程里。要持续操作房间，必须让带 `--events ndjson` 的进程活着（配 `--timeout 0`），退出时它才会发 `/room/leave`；进程死掉后房间靠服务端心跳 TTL（约 5 分钟）过期。
- 退出码：`0` 成功，`1` 业务失败（`INVALID_PARAMS`、`ROOM_NOT_FOUND` 等），`2` 用法错误（命令不存在/解析失败）。`1` 和 `2` 要分开处理。
- `room create --client-tag` 最长 10 个字（中文一字算一个），只允许字母、数字、下划线、连字符、中文和空格；也可以用 `settings save --client-tag` 固定。不传显示 `APP`。
- 其它限制：`settings save --theme` 只收 `light`/`dark`；`--language` 只收 `auto` 或 `settings get` 里的列表；`serverUrl` 不可改；`net stun` 返回服务端看到的公网 IP，NAT 分级看 `net:log` 的 `stun_probe_done nat=...`；`net ports` 只列按命令行特征识别出的 MC Java 进程。

NDJSON 格式（字段见上面的事件列表）：

```json
{"event":"session:state","state":"joining","room":{...},"ts":1730000000000}
{"event":"conn:state","phase":"p2p","status":"trying","address":"","detail":"","ts":1730000000000}
{"event":"conn:state","phase":"direct","status":"success","address":"127.0.0.1:51234","detail":"","ts":1730000001000}
{"event":"net:log","level":"info","msg":"...","ts":1730000001000}
```

`room create`/`room join` 的结果行和事件都按行解析 JSON，靠 `event` 字段区分，不要假设固定行号；`address` 出来后可能从 `turn` 切到 `direct`，持续监听即可。

#### 安卓启动器接入

`VoxLink-CLI-android-arm64` / `armv7a` 可以直接放进自己 App 的 `jniLibs/<abi>/libvoxlink.so`（需要 `useLegacyPackaging = true`）或私有目录，作为子进程启动：

```java
ProcessBuilder pb = new ProcessBuilder(
    new File(getApplicationInfo().nativeLibraryDir, "libvoxlink.so").getAbsolutePath(),
    "room", "join", "--code", "ABC123", "--events", "ndjson", "--timeout", "0");
pb.environment().put("VOXLINK_HOME", getFilesDir().getAbsolutePath());
pb.environment().put("VOXLINK_EXT_ROOT", Environment.getExternalStorageDirectory().getAbsolutePath());
pb.environment().put("VOXLINK_MODS_DIR", myMinecraftDir + "/mods"); // 可选
pb.redirectErrorStream(true);
Process p = pb.start();
```

引擎继承启动器的 UID，读自己的 `Android/data/<包名>` 不需要额外权限。`conn:state` 里的 `address` 给 MC 用。启动器不需要装官方 APK，两者互不影响。

自己做界面/悬浮窗可以直接调本地接口 `/api/GetSessionState`、`/api/GetConnState`、`/api/CreateRoom`、`/api/JoinRoom`、`/api/LeaveRoom`，格式和桌面一致，参数看 `ui_server.rs`。

核对文件：

```bash
file VoxLink-CLI-android-arm64-v1.0.3
sha256sum VoxLink-CLI-android-arm64-v1.0.3
unzip -p VoxLink-App-android-v1.0.3.apk lib/arm64-v8a/libvoxlink.so | sha256sum
```

## 配置和数据

`VOXLINK_HOME` 指定数据目录，没设时用系统配置目录下的 `VoxLinkApp`（Windows 是 `%APPDATA%\VoxLinkApp`，Linux 是 `~/.config/VoxLinkApp`，macOS 是 `~/Library/Application Support/VoxLinkApp`）。安卓固定传 `filesDir`。

- `settings.json`：主题、语言、客户端标签、中继/UPnP/自动更新/日志上传开关、`updatePromptAt` 等；`serverUrl` 读取时会强制改回内置地址。
- `tickets.json`、`attachments/`：工单和附件。
- `logs/`：运行日志和上传样本。
- `modsync.json`、`modsync_cache.json` 和下载缓存。
- 安卓的 `filesDir/voxlink.port` 只是启动时写的 `{port, token}`。

环境变量：

| 变量 | 用途 |
|---|---|
| `VOXLINK_HOME` | 数据目录；安卓必须传 |
| `VOXLINK_EXT_ROOT` | 公共存储根，目录浏览和实例探测范围；空则不探测 |
| `VOXLINK_MODS_DIR` | 直接指定 mods 目录 |
| `VOXLINK_CLIENT_TYPE` | 日志上报的客户端类型；CLI 默认 `cli`，桌面默认 `app` |

## 改代码时

**加/改后端方法**：逻辑写在 `voxlink-core` 并返回 `Envelope`；桌面 `commands.rs::dispatch` 和移动 `ui_server.rs::api_output` 两处都要接；桌面端解开 JSON 字符串参数，移动端加进 `mobile-shim.js` 的 `APP_METHODS`（对话框加 `DIALOG_METHODS`）；新事件加进 `events.rs::known_events()`；补单测，`ui_server.rs` 里有 loopback 测试可参考。

**前端**：改 `frontend/` 的公共 JS/CSS 要同步到 `frontend-mobile/dist/`；移动端独有文件只改 `mobile-shim.js`、`mobile-layout.css`、`index.html`、`update.js`。新增 JS 文件两边 `index.html` 都按顺序引入，shim 要在 `core.js` 前。语言文案改 `app/rust/desktop/lang/` 下 13 个 JSON。

**Tauri / 安卓**：页面里用 Tauri API 先确认 `capabilities/default.json` 权限；`bridge_call` 是唯一注册的 command。安卓引擎必须保持 PIE、命名为 `lib*.so`、放 `jniLibs/`，保留 `useLegacyPackaging`/`extractNativeLibs`；改权限或前台服务类型同步 `AndroidManifest.xml`。

**版本号**：改 `Cargo.toml` 的 `[workspace.package] version`、`voxlink-core/src/lib.rs` 的 `APP_VERSION`、`tauri.conf.json` 的 `version`、`android/.../build.gradle` 的 `versionName` 和 `versionCode`，再写 `changelog-<版本>.md`。

**发版**：跑检查、单测和本地构建（安卓改动上真机验证）；提交打 tag 推 GitHub 等 `release.yml` 完成；把本地安卓 APK、安卓 CLI 和 `SHA256SUMS-android-v<版本>.txt` 传 Release；最后同步 Gitee。

## 常见问题

- 桌面大厅加载失败提示参数错误：查 `commands.rs` 里 `ListRooms` 有没有解包字符串参数。
- 桌面卡在"打洞中"、退出无反应、日志不动：查 `capabilities/default.json` 和 `tauri.conf.json` 的 capabilities，确认 `event.listen` 没被 ACL 拒。
- Windows 单测链接失败：用 `scripts\cargo-host-test.cmd`。
- 安卓引擎起不来：`adb logcat -s VoxLink`，检查 `nativeLibraryDir/libvoxlink.so`、`useLegacyPackaging`、`voxlink.port` 是否可写。
- `target/` 缓存很大，清理前确认没有本地构建在跑。