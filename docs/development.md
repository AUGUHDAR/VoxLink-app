# VoxLink App 开发文档

这是 VoxLink App 的开发说明，对应仓库当前 `main` 分支（Rust 版）。老的 Go/Wails 代码在 `app/legacy-go/`，已经停用，只留着对照，不参与构建和发版。

## 整体是什么样

工程里只有一套联机核心 `voxlink-core`，外面套了三个壳：

- **桌面版**：Tauri 2 窗口程序，前端是 `app/rust/desktop/frontend/` 里的手写 HTML/CSS/JS，没有 npm 构建步骤。`src-tauri` 通过 `bridge_call` 调核心，后端事件通过 Tauri event 推给页面。
- **命令行版**：`voxlink-cli` 编译出的 `voxlink`，纯 Rust，没有图形依赖。每条命令输出一行 JSON，建房/加房这类长任务用 `--events ndjson` 持续推事件。
- **安卓版**：`app/rust/android/platforms` 里的 Kotlin 工程。它自己不带联机逻辑，而是把同一个 `voxlink-cli` 交叉编译成安卓可执行文件，改名叫 `libvoxlink.so`，启动后跑 `ui serve`。App 界面其实是个 WebView，加载 `127.0.0.1` 上由引擎提供的移动端页面；悬浮窗也是直接调这个本地 HTTP 接口。

几个容易搞混的点：

- `libvoxlink.so` 是**可执行文件**（ELF PIE），不是 JNI 库，不能用 `System.loadLibrary` 加载后再调函数。它和发布资产里的 `VoxLink-CLI-android-arm64` 是同一个文件。
- 桌面端和安卓端前端是两份物理副本：`frontend/` 和 `frontend-mobile/dist/`。大部分业务 JS/CSS 完全一样，差别在 `index.html`、`mobile-layout.css`、`mobile-shim.js`、`update.js`。改公共代码要两边一起改。
- 协议号现在是 `CLIENT_PROTOCOL_VERSION = 7`（`voxlink-core/src/lib.rs`），默认服务器 `https://link.voxdev.top`。

目录大致是这样：

```text
VoxLink-app/
├── Cargo.toml
├── app/
│   ├── legacy-go/                       # 停用的 Go 代码，仅作参考
│   └── rust/
│       ├── desktop/
│       │   ├── crates/voxlink-core/     # 核心库 + ui_server
│       │   ├── crates/voxlink-cli/      # CLI
│       │   ├── src-tauri/               # 桌面壳（Tauri 2）
│       │   ├── frontend/                # 桌面前端源码
│       │   ├── frontend-mobile/dist/    # 移动端前端（会被编进 ui_server）
│       │   └── lang/                    # 13 种语言 JSON
│       └── android/platforms/           # 安卓 Gradle 工程
├── docs/development.md
├── scripts/
├── .github/workflows/{ci,release}.yml
├── changelog-<版本>.md
└── dist/                                # 构建产物，不进 git
```

## 环境准备

- Rust 1.85+（stable），要装 `rustfmt` 和 `clippy`。
- Windows：Visual Studio 2022 Build Tools（MSVC）和 Windows SDK。仓库里的 `scripts/*.cmd` 写死了本机的 VS 和 SDK 路径，换电脑要按实际安装位置改一下。
- 桌面版构建：装 Tauri CLI，`cargo install tauri-cli --version '^2' --locked`。Linux 还要 GTK3、WebKitGTK 4.1 这些系统库，具体包名看 `.github/workflows/release.yml`；macOS 要 Xcode 命令行工具。
- 安卓版：JDK 17、Android SDK（compileSdk 34）、NDK `26.3.11579264`（r26d）。脚本里默认路径是 `D:/Env/android/sdk`、`D:/Env/jdk/jdk-17`，Gradle 缓存默认 `D:/Cache/gradle`，可以通过环境变量覆盖。
- 安卓签名文件 `keystore.properties` 和 `keystore/voxlink-release.jks` 是本地文件，已经被 `.gitignore` 忽略。正式发版一定要用固定密钥；`build-android.sh` 发现没有 `keystore.properties` 会自动生成一套新的，签名变了就覆盖安装不了旧版。

## 构建和测试

在仓库根目录执行：

```bash
# 格式和静态检查
cargo fmt --all -- --check
cargo clippy -p voxlink-core -p voxlink-cli --all-targets -- -D warnings

# 单测（Linux/macOS，或 CI）
cargo test -p voxlink-core -p voxlink-cli --no-fail-fast

# Windows 上要包一层 cmd 脚本，它会先加载 MSVC 和 Windows SDK 环境
cmd /c "scripts\cargo-host-test.cmd" -p voxlink-core -p voxlink-cli
```

Windows 直接跑 `cargo test` 有时会报找不到 `dbghelp.lib` 之类的链接错误，用 `cargo-host-test.cmd` 就好；这个脚本还会设置 `CARGO_INCREMENTAL=0`，避免损坏的增量缓存让 rustc 崩掉。

### 命令行版

```bash
cargo build -p voxlink-cli --release
# 产物在 target/release/voxlink（Windows 是 voxlink.exe）

# 快速看命令表和协议号
./target/release/voxlink describe --json
./target/release/voxlink --version
```

Windows 也可以用 `cmd /c scripts\cargo-host-build.cmd x86_64-pc-windows-msvc`。

### 桌面版

```bash
cmd /c scripts\tauri-build.cmd
# 等价于在 app/rust/desktop/src-tauri 下执行 cargo tauri build --no-bundle
# 产物：target/release/voxlink-desktop.exe（单文件，不出安装包）
```

`tauri.conf.json` 里 `frontendDist` 是 `../frontend`，`bundle.active` 是 `false`，`withGlobalTauri` 是 `true`。CSP 只放开本地回环和 `ipc:`，不要随便加外部脚本或外域。

`scripts/build-all.sh <版本>` 能在本机一次构建 CLI（已安装的 Rust target）和 Windows 桌面版，产物放 `dist/`。注意它开头会删掉 `dist/VoxLink-*`，别在还有用的时候跑。

### 安卓版

```bash
bash scripts/build-android.sh
# 引擎已经编好时可以跳过 Rust 交叉编译
SKIP_RUST_BUILD=1 bash scripts/build-android.sh
```

脚本会做这些事：

1. 用 `scripts/cargo-android-build.cmd` 编 `aarch64-linux-android`、`armv7-linux-androideabi` 和 `x86_64-linux-android`，输出 `dist/VoxLink-CLI-android-*`（x86_64 的带 `-TEST`，只给模拟器用）。
2. 把 arm64 CLI 复制到 `app/rust/android/platforms/app/src/main/jniLibs/arm64-v8a/libvoxlink.so`。
3. 检查/生成签名配置，把 Android 工程复制到纯 ASCII 路径（默认 `D:/Cache/voxlink-android-stage`，aapt2 对中文路径有问题），然后用 Gradle wrapper 构建。
4. 产出 `dist/VoxLink-App-android-v<版本>.apk`（目前只打 `arm64-v8a`，32 位 APK 需要自己给 Gradle 加 abiFilters 和 jniLibs）和 x86_64 测试包，最后写 `dist/SHA256SUMS-android-v<版本>.txt`。

`app/build.gradle` 的 `packaging.jniLibs.useLegacyPackaging = true` 和 Manifest 的 `extractNativeLibs="true"` 不能删：`.so` 必须被系统解压到 `nativeLibraryDir` 才有执行权限，引擎就是靠 `ProcessBuilder` 从那里启动的。

另外，现在 NDK r26 编出来的 `.so` 按 4KB 页对齐（`0x1000`）。以后如果要面向 Android 15 的 16KB 页设备或者上 Google Play，要加链接参数 `-Wl,-z,max-page-size=16384`，或者升 NDK r27+。

## CI 和发布

- `.github/workflows/ci.yml`：推送到 `main` 或 PR 时跑 lint（fmt + clippy）、Linux/Windows 单测，以及一个 `aarch64-linux-android` 的交叉编译检查（只编 CLI，不跑 Gradle）。失败会自动把日志尾巴开成 issue，没权限下 Actions 日志时看 issue 就行。
- `.github/workflows/release.yml`：推 tag（`1.0.3` 或 `v1.0.3` 都认）或手动触发。它构建 5 个 CLI（Windows amd64、Linux amd64/arm64、macOS arm64/amd64）和 3 个桌面 UI（Windows amd64、Linux amd64、macOS arm64），CLI 会过一遍 UPX，桌面 UI 不压。最后汇总生成 `SHA256SUMS-v<版本>.txt`（13 个文件），把 `changelog-<版本>.md` 加上下载说明发到 GitHub Release。
- 安卓产物不在这个 workflow 里，是本地跑 `scripts/build-android.sh` 后手动传到 Release 的。Gitee 镜像也要手动同步同名文件和校验和；覆盖旧文件时先删后传，注意别把没变的安卓包弄丢。

手动触发 `release.yml` 时 `draft` 默认是 `true`，推 tag 触发时不是草稿。

## 代码从哪看起

### 核心 `voxlink-core`

`ServiceState`（`service.rs`）把各个服务拼在一起：`Lobby`、`ApiClient`、`LogUploadManager`、`UpdateManager`、`ModSyncService`、`EventBus`、`SessionCoordinator`、最近的 `ConnState`。构造时还要安装传输层活跃/断链钩子、STUN 日志和拓扑客户端。

模块按职责大概分这几块：

- **会话和连接**：`session/` 管建房、加房、退房、WebSocket 信令（断了用 HTTP 轮询兜底）、心跳；`engine/` 是连接引擎本体，负责打洞调度、房主应答、桥接，`conn:state` 里的 `p2p`/`direct`/`prelay`/`turn`/`fed` 就是这里推的。
- **打洞和传输**：`protocol/` 里是 STUN 探测/NAT 分类、打洞认证、TURN 客户端（含 TCP/TLS 和标准 TURN）、RUDP 消息；`transport/` 是可靠 UDP 传输运行时和中继复用；`punch*.rs` 是打洞策略、参数和探测。
- **中继**：`relay/` 包括房内候选、大厅全局候选池、候选注册续约、自动中继编排、黄金打洞和后台路径升级。
- **本地网络**：`net/` 管本地端口桥接、对等转发、端口探测、UPnP；`fed/` 是 Happy Link 的互联隧道。
- **业务功能**：`lobby.rs`/`api.rs` 查大厅和房间；`modsync/` 是房主模组清单、差异解析、Modrinth/CurseForge 查询、分段下载与缓存；`overlay/` 管房名审核、NAT 文案和拓扑；`update.rs` 检查/下载更新；`ticket.rs`、`feedback.rs`、`logfile.rs`、`logupload.rs` 是工单、反馈和日志；`settings.rs`、`language.rs`、`platform.rs` 管配置、13 种语言包和平台工具。
- **外壳层**：`ui_server.rs` 是 `127.0.0.1` 上的 HTTP/WS 服务，路由有 `/api/{method}`、`/api/lang`、`/api/upload`、`/ws`，其余请求回内嵌的 `frontend-mobile/dist` 静态文件。桌面端和安卓端的接口本质上是同一批方法的两套转发。

`ServiceState::new()` 里挂了不少全局回调和钩子，改 `events.rs`、`service.rs` 或者日志模块前先看清楚谁在用它。

### 一次连接大概怎么走

房主执行 `room create`、房客执行 `room join` 后，会话层连上信令服务器（优先 WebSocket，断了退回 HTTP 轮询），交换房间信息、双方地址和打洞候选。房客侧的 `engine` 先做 STUN 探测拿到公网映射和 NAT 类型，再选打洞策略发探测包；直连打通后由 `net::bridge` 在本地开一个端口桥接游戏流量，`conn:state` 进入 `direct` 阶段。打洞失败或超时，会话进入中继流程：优先试标准 TURN（RFC 5766），不行就从大厅候选池里挑合适的在线玩家做玩家中继，对应 `prelay` / `turn` 阶段。连上中继以后后台还会继续打洞，成功就切回 `direct`，已经发出的数据不会丢。游戏数据在直连或中继上都走 `transport` 里的可靠 UDP 传输。信令服务器只参与连接前的地址交换，不经手游戏数据。

### 返回格式和事件

所有接口统一返回：

```json
{"ok":true,"data":{...}}
{"ok":false,"error":"ROOM_NOT_FOUND","code":"ROOM_NOT_FOUND","message":"房号不存在或密码不对"}
```

`code` 给程序判断用，`message` 给人看，别拿 `message` 做逻辑判断。错误码在 `contract.rs` 里（`INVALID_PARAMS`、`ROOM_NOT_FOUND`、`PORT_NOT_LISTENING`、`NETWORK_ERROR` 等）。

事件都走 `EventBus`（`events.rs`，容量 1024 的 broadcast）。对外公开的事件在 `known_events()` 里：

- `session:state`：`state` 是 `idle` / `hosting` / `in_room`，`room` 是房间信息。
- `conn:state`：`phase` 是 `p2p` / `direct` / `prelay` / `turn` / `fed`，`status` 是 `trying` / `failed` / `success` / `idle`，`address` 是给游戏填的本地桥接地址，还有 `detail`、`nat`、`progress`。
- `net:log`：`level` + `msg`，打洞失败原因、NAT 判定、中继选择都在这。
- `modsync:progress` / `modsync:download` / `modsync:resolve` / `modsync:resolved`、`log:uploaded`、`update:progress` / `update:failed` / `update:ready`、`signal`。

同一个事件，三个地方的格式不完全一样：CLI 的 NDJSON 会把对象形式的 `data` 摊平到顶层（`{event,...,ts}`）；`/ws` 发的是 `{event,data,ts}`，`data` 不摊平；桌面 Tauri 用事件名直接 `emit(event.event, data)`。

### 桌面端

流程是：前端 `VL.api(...)` 调 `window.go.main.App.<方法>`，`tauri-shim.js` 把它转成 `window.__TAURI__.core.invoke("bridge_call", {method, args})`，进入 `src-tauri/src/commands.rs` 的 `dispatch`，再调 `ServiceState`。后端事件由 `run()` 里订阅 `EventBus` 的循环 `app.emit` 出去。

这里踩过几个坑，改桌面端时要记住：

1. **`event.listen` 需要 capability**。`src-tauri/capabilities/default.json` 里必须给 `"main"` 窗口 `"core:default"` 权限，`tauri.conf.json` 的 `app.security.capabilities` 也要有 `"default"`。如果少了，后端事件全部被 Tauri ACL 拒掉，界面就会一直显示"打洞中"，退出房间也收不到回执，看起来像卡死。
2. **前端传来的参数经常是 JSON 字符串**。比如 `VL.api("ListRooms", JSON.stringify({...}))`，`dispatch` 拿到的第一个参数是字符串。要用 `parse_json_argument` / `serde_json::from_str` 解开后再交给结构体反序列化。安卓的 `ui_server::api_output` 也是先 `serde_json::from_str(body)` 再分发，两边要一致，不然就会出现"手机正常、电脑报参数错误"。
3. **多参数方法传的是数组**。比如 `RememberUpdateChoice("later", version)`，桌面端从 `args[0]`、`args[1]` 取；移动端 `mobile-shim.js` 在参数多于一个时会发 JSON 数组，`ui_server` 里要兼容数组/对象/纯字符串。`updatePromptAt` 存在 `settings.json` 里，值是 `later` 或 `skip:<版本>`。
4. **桌面和安卓的方法要对齐**。`commands.rs::dispatch` 和 `ui_server.rs::api_output` 基本一一对应：设置/语言、大厅、会话、工单、日志上传、更新、ModSync、文件浏览等。桌面多了窗口控制、原生目录/文件选择和文件拖放解析；安卓把目录选择换成了内置的 `FsList` 浏览器。加方法或改参数时两边都要动。

`tauri.conf.json` 里 `bundle.active: false`，只出单文件 exe。关窗口时 `CloseRequested` 会先等 `shutdown(&business)` 把会话清掉再退出。

### 安卓端

`VoxLinkService` 是前台服务，负责引擎进程的生命周期：启动 `nativeLibraryDir/libvoxlink.so ui serve --portfile <filesDir>/voxlink.port`，设置 `VOXLINK_HOME=filesDir`、`VOXLINK_EXT_ROOT=外部存储根`，把引擎输出逐行打到 logcat（tag 是 `VoxLink`），最多等 10 秒轮询 `voxlink.port`（JSON：`{"port", "token"}`），拿到后写进 `EngineHolder`。停服务时会先 `destroy()`，3 秒不退再强杀。

`MainActivity` 用 WebView 加载 `http://127.0.0.1:<port>/?token=<token>`，通过 `addJavascriptInterface(Native(), "VoxLinkNative")` 给页面挂悬浮窗和存储权限的开关。页面里的 `mobile-shim.js` 把 `window.go.main.App` 转成 `POST /api/<方法>`（带 `X-VoxLink-Token`），把 `EventsOn` 接到 `/ws?token=...`。目录选择这类对话框方法被它改成内置的 `FsList` 浏览界面。

`OverlayService` 是另一个前台服务（`specialUse`），画悬浮球和面板。它和主界面共用 `EngineHolder` 里的端口/token，直接 `HttpURLConnection` 调 `/api/GetSessionState`、`/api/CreateRoom`、`/api/JoinRoom` 这些方法。应用在前台时悬浮窗隐藏，`onPause` 切去游戏时显示，`onResume` 回来时隐藏；两个服务都是 `stopWithTask="false"`，划掉任务卡不会停引擎。

安卓上的限制：

- `/proc/net` 按 UID 隔离，`net ports` 返回 `DETECT_FAILED`，这是正常的，UI 改成手动填端口。
- `Android/data/<别的包名>` 读不到，除非启动器自己 exec 引擎（同 UID）。公共存储或 `VOXLINK_MODS_DIR` 不受影响。
- 安卓自更新不生效，`CheckUpdate` 只返回提示文字。
- 包里的 `.so` 目前只有 `arm64-v8a`；x86_64 只是模拟器测试变体。

### 命令行版

入口在 `voxlink-cli/src/main.rs`。`--help`、`--version`、`describe --json` 在入口单独处理，其余命令由 `commands.rs` 解析参数、`exec.rs` 执行。当前一共 37 条命令，分几组：`room`（create/join/leave/status/info/update/mods）、`lobby`（list/categories）、`settings`（get/save）、`relay`（status/list）、`net`（stun/ports）、`ticket`（list/poll/submit/detail/reply/retract/viewed/delete）、`modsync`（gate/download/state/wait/cancel/bypass/clear/skipped/note/host-status/rebuild/settings/settings save）、`ui serve`。

- 全局参数：`--events ndjson`、`--timeout <时长>`（如 `90s`、`5m`，`0` 表示不限）、`--json <对象>`。
- 一次性命令打印结果后立刻退出，但会话活在进程里，别的进程看不到。所以想持续操作房间，必须让带 `--events ndjson` 的那个进程活着（配 `--timeout 0`），退出时它才会发 `/room/leave`。房间在进程死掉后不会立刻消失，靠服务端心跳 TTL（约 5 分钟）过期。
- 退出码：`0` 成功；`1` 业务失败（`INVALID_PARAMS`、`ROOM_NOT_FOUND`、当前状态不允许等）；`2` 用法错误（命令不存在或参数解析失败）。`1` 和 `2` 别混在一起处理。
- `room create` 可以带 `--client-tag`，最长 10 个字（中文一字算一个），只能有字母、数字、下划线、连字符、中文和空格，大厅和服务器后台会显示这个标签；也可以在 `settings save --client-tag` 里设成固定的。不传就是 `APP`。
- 参数限制：`settings save --theme` 只接受 `light`/`dark`，`--language` 只接受 `auto` 或 `settings get` 返回的列表，`serverUrl` 改不了，永远是编译时写死的生产地址。`net stun` 返回服务端看到的公网 IP，NAT 分级看 `net:log` 里的 `stun_probe_done nat=...`。`net ports` 只列按命令行特征识别出来的 MC Java 进程。

NDJSON 事件格式（字段见上面的“事件”一节）：

```json
{"event":"session:state","state":"joining","room":{...},"ts":1730000000000}
{"event":"conn:state","phase":"p2p","status":"trying","address":"","detail":"","ts":1730000000000}
{"event":"conn:state","phase":"direct","status":"success","address":"127.0.0.1:51234","detail":"","ts":1730000001000}
{"event":"net:log","level":"info","msg":"...","ts":1730000001000}
```

`room create`/`room join` 的结果行和事件都按行解析 JSON，用 `event` 字段区分类型，不要假设固定行号；`address` 出来后随时可能从 `turn` 切到 `direct`，监听变化就好。

#### 安卓启动器接入

发布出来的 `VoxLink-CLI-android-arm64` / `armv7a` 就是同一个可执行文件。把它放进自己 App 的 `jniLibs/<abi>/libvoxlink.so`（加 `useLegacyPackaging = true`）或私有目录，然后当子进程启动：

```java
ProcessBuilder pb = new ProcessBuilder(
    new File(getApplicationInfo().nativeLibraryDir, "libvoxlink.so").getAbsolutePath(),
    "room", "join", "--code", "ABC123", "--events", "ndjson", "--timeout", "0");
pb.environment().put("VOXLINK_HOME", getFilesDir().getAbsolutePath());
pb.environment().put("VOXLINK_EXT_ROOT", Environment.getExternalStorageDirectory().getAbsolutePath());
pb.environment().put("VOXLINK_MODS_DIR", myMinecraftDir + "/mods"); // 可选，直接指定 mods 目录
pb.redirectErrorStream(true);
Process p = pb.start();
```

这样引擎会继承启动器自己的 UID，读启动器自己的 `Android/data/<包名>` 不需要额外权限，弹窗也没有。从 `conn:state` 里拿 `address` 填到 MC 就行。启动器不需要装官方 APK，两者可以同时装，各自独立。

想做自己的悬浮窗/界面，可以直接调本地接口：`/api/GetSessionState`、`/api/GetConnState`、`/api/CreateRoom`、`/api/JoinRoom`、`/api/LeaveRoom`，请求/返回格式和桌面端一样，详情和参数看 `ui_server.rs`。

核对二进制：

```bash
file VoxLink-CLI-android-arm64-v1.0.3
sha256sum VoxLink-CLI-android-arm64-v1.0.3
unzip -p VoxLink-App-android-v1.0.3.apk lib/arm64-v8a/libvoxlink.so | sha256sum
```

## 配置和数据放哪

`VOXLINK_HOME` 可以指定数据目录，没设时用系统的配置目录下的 `VoxLinkApp`（Windows 一般是 `%APPDATA%\VoxLinkApp`，Linux 是 `~/.config/VoxLinkApp`，macOS 是 `~/Library/Application Support/VoxLinkApp`）。安卓必须由 `VoxLinkService` 传 `VOXLINK_HOME=filesDir`。

数据目录里的东西：

- `settings.json`：主题、语言、客户端标签、中继开关、自动 UPnP、自动更新、日志上传、`updatePromptAt` 等。`serverUrl` 读的时候会被强制改回内置地址。
- `tickets.json`、`attachments/`：工单和工单附件。
- `logs/`：运行日志和上传样本。
- `modsync.json`、`modsync_cache.json` 和下载缓存：ModSync 设置和缓存。
- 安卓的 `filesDir/voxlink.port` 只是引擎启动时写的 `{port, token}`，不是配置。

环境变量：

| 变量 | 用途 |
|---|---|
| `VOXLINK_HOME` | 数据根目录；安卓必须传 |
| `VOXLINK_EXT_ROOT` | 公共存储根，目录浏览和实例探测的范围；空就不探测 |
| `VOXLINK_MODS_DIR` | 直接指定 mods 目录，跳过自动推断 |
| `VOXLINK_CLIENT_TYPE` | 日志上报的客户端类型；CLI 启动时默认填 `cli`，桌面默认 `app`，安卓构建另有平台标记 |

## 改代码时注意什么

### 加/改后端方法

1. 逻辑写在 `voxlink-core`，返回 `Envelope`，错误用 `CoreError`/`ErrorCode`。
2. 两处分发都要接：桌面 `src-tauri/src/commands.rs::dispatch`，移动/安卓 `ui_server.rs::api_output`。
3. 桌面端如果前端传进来的是 JSON 字符串，先用 `parse_json_argument` 解包；`ui_server` 端先 `serde_json::from_str(body)`。两边参数格式不一致是之前"电脑大厅不加载"的根因。
4. 移动端要能调的新方法，记得加进 `frontend-mobile/dist/assets/js/mobile-shim.js` 的 `APP_METHODS`（弹对话框的加进 `DIALOG_METHODS`）。
5. 新事件用 `ServiceState.events.emit` 发，并把字段加进 `events.rs::known_events()`。桌面 `run()` 里的循环会自动转发成 Tauri 事件。
6. 补测试。核心测试在对应模块的 `*_tests.rs`，`ui_server.rs` 里有 loopback HTTP/WS 的测试可以参考。

### 前端

- 改 `frontend/` 里的公共 JS/CSS，要同步复制到 `frontend-mobile/dist/`（比如 `core.js`、`app.js`、`lobby.js`、`room.js`、`settings.js`、`modsync.js`、`ticket.js` 这些）；移动端独有的东西只改 `mobile-shim.js`、`mobile-layout.css`、`index.html`、`update.js`。
- 新增 JS 文件的话两边 `index.html` 都要按顺序引入，`mobile-shim.js` / `tauri-shim.js` 必须在 `core.js` 前面。
- 加语言文案要改 `app/rust/desktop/lang/` 下的 13 个 JSON。嵌套 key 会被 `LanguageStore` 用 `.` 展平，桌面和核心内嵌的是同一目录。

### Tauri

- 从页面里用 Tauri 的 API（事件监听、对话框、opener 等）之前，先看 `capabilities/default.json` 里有没有对应权限，并在 `tauri.conf.json` 注册。Rust 那边直接调插件扩展不受这个限制。
- `bridge_call` 是唯一注册的 Tauri command；新增窗口事件也要在 `tauri-shim.js` 里兼容层里处理。

### 安卓

- 引擎必须是 PIE、文件名是 `lib*.so`、放在 `jniLibs/<abi>/`，并且保留 `useLegacyPackaging = true` / `extractNativeLibs = true`。不要放外部存储执行。
- 主界面走 `mobile-shim.js` 到 `/api/{method}`，悬浮窗走 `OverlayApi`，两边共用 `EngineHolder` 的端口和 token，不用改传输层。
- 改权限或前台服务类型要同步 `AndroidManifest.xml`；界面里控制悬浮窗和存储授权的入口在 `MainActivity` 的 `Native` 类（页面里叫 `window.VoxLinkNative`）。

### 版本号和发版

版本号在 5 个地方，要一起改：

1. `Cargo.toml` 的 `[workspace.package] version`
2. `voxlink-core/src/lib.rs` 的 `APP_VERSION`
3. `src-tauri/tauri.conf.json` 的 `version`
4. `android/platforms/app/build.gradle` 的 `versionName`（同时把 `versionCode` 加 1）
5. 写一个 `changelog-<版本>.md`

发版流程：

1. 跑 fmt、clippy、单测；Windows 上顺便用 `scripts\tauri-build.cmd` 和 `scripts\build-android.sh` 各出一次包，安卓改动要装到真机上点一遍。
2. 提交代码，打 tag（`1.0.x` 或 `v1.0.x` 都行），推到 GitHub，等 `release.yml` 跑完。核对 `SHA256SUMS-v<版本>.txt` 和 Release 上的文件大小/摘要。
3. 把本地构建的安卓 APK、安卓 CLI 和 `SHA256SUMS-android-v<版本>.txt` 传到 Release。
4. 同步 Gitee 的同名 Release 文件。替换旧文件先删再传，保留没改动的安卓包。

## 常见问题

- **桌面大厅加载失败，提示参数错误**：先看 `commands.rs` 里 `ListRooms` 有没有把字符串参数解包，和 `ui_server::api_output` 对比。
- **桌面卡在"打洞中"、点离开没反应、日志和进度都不动**：检查 `capabilities/default.json` 和 `tauri.conf.json` 的 `capabilities`，确认 `core:default` 生效，页面里 `event.listen` 没被拒。
- **Windows 单测链接失败**：用 `scripts\cargo-host-test.cmd`，别直接裸跑 `cargo test`。
- **安卓引擎起不来**：看 `adb logcat -s VoxLink`，检查 `nativeLibraryDir` 里有没有 `libvoxlink.so`、`useLegacyPackaging` 是否开着、`voxlink.port` 能不能写。
- **C 盘/D 盘空间**：`target/` 里 debug 和 release 缓存很大，CI 的缓存在线，不在仓库里。要清理的话先确认没有本地构建在跑。