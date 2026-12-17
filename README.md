## English

# VoxLink App

The standalone client of VoxLink — desktop, Android and CLI. **No mod required** — it exists for the Minecraft versions the mod doesn't cover, and for any other game that speaks TCP/UDP over a local port. Play with mod users: rooms are interoperable in both directions.

Version **1.0.3** ships the Rust-rewritten tunneling engine and CLI, plus a standalone Android app with an in-game overlay.

## Links

| | |
|---|---|
| Official Website | https://link.voxdev.top/ |
| VoxLink mod (GitHub) | https://github.com/AUGUHDAR/VoxLink |
| MC Wiki (mcmod.cn) | https://www.mcmod.cn/class/28295.html |
| Modrinth | https://modrinth.com/mod/voxlink |
| CurseForge | https://www.curseforge.com/minecraft/mc-mods/voxlink |
| QQ Group | https://qm.qq.com/cgi-bin/qm/qr?k=OEkk9L8m8jdFMkbGDhKZs0u2U0azLAPo&jump_from=webapi |
| Discord | https://discord.gg/XaAFxvzPDS |
| Releases | https://github.com/AUGUHDAR/VoxLink-app/releases (Gitee mirror) |
| Development guide | [docs/development.md](docs/development.md) |
| CLI / launcher integration | [docs/cli-integration.md](docs/cli-integration.md) |
| Android acceptance checklist | [docs/android-acceptance-checklist.md](docs/android-acceptance-checklist.md) |

---

## Two builds

| | **UI build** | **CLI build** |
|---|---|---|
| What it is | Windowed app, click and play | Same engine, no window, made to be driven by a launcher |
| For whom | Players | Third-party launchers (PCL, WUHUICL, HMCL…), scripts, headless boxes |
| Size | full | much smaller than the UI build |
| Platforms | Windows / Linux / macOS (`VoxLink-UI-*`) + Android (`VoxLink-App-android-*.apk`) | Windows / Linux / macOS / Android (arm64, armv7a) |

Both are single files — no installer, nothing in your registry, no runtime to install. Same room format, same features; the CLI build is not a stripped-down client. One Rust core (`voxlink-core`) powers the desktop UI, the CLI, and the Android app.

## What's new in 1.0.3

- **Android release**: standalone portrait client — create/join rooms without the mod, plus an **in-game overlay** that floats over Minecraft (FCL / Pojav) for creating/joining rooms and copying the local server address.
- **Networking engine rewritten in Rust**: hole punching, reliable UDP transport, TURN/peer relay and failover all run on the new implementation.
- **CLI rewritten in Rust**: same command surface (37 commands) and JSON/NDJSON contract, ready for launchers.
- Fixes: host-role signalling for joiners, admin room-name blocking, IPv6-less network hosting, TURN local bridge port, stray failover requests, incomplete ModSync manifest caching.
- Improvements: background path upgrade from relay to direct P2P, faster segmented/resumable ModSync downloads, richer connection logs, distinct log-upload client types.

Full notes: [changelog-1.0.3.md](changelog-1.0.3.md).

## How to play

**Hosting**: start Minecraft (LAN world or your own server), open the app, create a room, get a **6-digit code**, send it to your friends. No port forwarding, no router config, no server rental, you don't need to know what a public IP is.

**Joining**: type in the code you got. Once the tunnel is up the app hands you an address — `127.0.0.1:<port>` or `hostIp:port` — and you add it in Minecraft's *Multiplayer → Add Server*. That's it.

**On Android**: install the APK, grant notifications (and optionally "display over other apps" for the overlay), start a world in FCL/Pojav, then create or join a room from the app or from the floating ball while still in game. Because Android isolates `/proc/net` per UID, the port picker is manual on Android.

Rooms created by the mod and rooms created by the app join each other's lobbies, and since **1.2.0** rooms can also be mirrored onto **Happy Link**, so Bedrock-side and Happy Link players can drop into your vanilla room.

## Fallback & relay

When direct punching fails, VoxLink doesn't just give up — and since **1.2.0** it handles this on its own, no buttons to press:

- **TURN relay** — a standard RFC 5766 relay node run by VoxLink carries the traffic.
- **Peer relay** — a suitable Cone-NAT player currently online in the lobby forwards your packets. This traffic **never touches the server**, and the relay player barely notices.
- **Seamless lane change** — a relay that came up but is quietly dead gets detected within seconds and swapped, without dropping the bytes you already sent. After that it goes back to punching.

The app keeps trying to upgrade you to a direct P2P path in the background; when it succeeds, the switch is smooth and you keep playing. There is one switch in settings — **peer relay**: off means you won't relay for others and you can't use anyone else's either (TURN relay is unaffected). Fair enough right?

## Rooms

Room names are AI-checked before going public. Public rooms show up in the lobby with tags, game version and host info, and the lobby **never exposes anyone's real IP**. Your app rooms appear in the mod's lobby too.

## Compatibility

The app speaks the exact same wire protocol as the mod — same hole punching, same reliable UDP transport, byte for byte — so a 1.20.1 mod host and a 1.21.11 app host can play together. Mod sync is built in: the host publishes its mod list, guests get a diff with real names, real icons and direct downloads before they join.

Multilingual, same 13 languages as the mod: English, Simplified Chinese, Traditional Chinese, Japanese, Korean, French, German, Spanish, Russian, Portuguese (Brasil), Arabic, Classical Chinese (Wenyanwen), Latin.

## For launcher developers

The CLI build is meant to be embedded: every command answers with a single JSON line, long-running work (creating/joining a room) streams NDJSON events, and `voxlink-cli describe --json` hands you the machine-readable command table, protocol number and capability list so your launcher can check itself before launching. See [docs/cli-integration.md](docs/cli-integration.md).

For Android launchers, the same Rust engine is shipped as `VoxLink-CLI-android-arm64` / `armv7a` — a PIE executable that can be bundled as `jniLibs/<abi>/libvoxlink.so` (byte-identical to the `lib/arm64-v8a/libvoxlink.so` inside the official APK) and executed as a sidecar process. It is not a JNI library; no `System.loadLibrary` needed. Integration details and the same-UID file-access trick are in [docs/cli-integration.md](docs/cli-integration.md).

## For developers

The repository is a Cargo workspace with a shared Rust core and three shells:

- **`voxlink-core`** (`app/rust/desktop/crates/voxlink-core`) — engine, session/signalling, punch/relay/RUDP/TURN, ModSync, tickets, settings, updater, and the loopback UI server.
- **`voxlink-cli`** (`app/rust/desktop/crates/voxlink-cli`) — the `voxlink` binary; also cross-compiled to Android and run as `libvoxlink.so ui serve`.
- **Desktop UI** (`app/rust/desktop/src-tauri` + `app/rust/desktop/frontend`) — Tauri 2 shell with a hand-written HTML/CSS/JS frontend (no Node build step).
- **Android app** (`app/rust/android/platforms`) — zero-dependency Kotlin shell, foreground service, WebView and overlay, running the same Rust engine as a bundled executable.

Requirements: Rust 1.85+, Visual Studio 2022 Build Tools + Windows SDK on Windows, `cargo-tauri` v2 for desktop builds; JDK 17 + Android SDK + NDK 26.3.11579264 for the APK. Tests run with `cargo-host-test.cmd` on Windows or `cargo test -p voxlink-core -p voxlink-cli` elsewhere.

Start here: **[docs/development.md](docs/development.md)** — full architecture, directory map, build/test/CI instructions, IPC & event contracts, Android/Tauri pitfalls, versioning and release checklist.

## Found a bug?

Use the ticket system inside the app — it attaches your connection log automatically, and you can keep replying and retracting your own messages. Or open an issue at `https://github.com/AUGUHDAR/VoxLink-app/issues`.

Please say what your network looks like — home broadband? Campus WiFi? Phone hotspot? — and bring both sides' logs, host and joiner. Without logs I'm just guessing what happened on your end.

## How it works

**UDP hole punching + STUN** for NAT detection and punching, a custom **reliable UDP transport** carrying game traffic once the path is up, **standard TURN (RFC 5766)** and **peer relay** as fallbacks. The signaling server only swaps addresses during the handshake; game data stays P2P. Written in Rust (Tauri 2 desktop, CLI has no GUI dependency at all); the Android app is a Kotlin shell that runs the same Rust engine as a bundled sidecar. Some code generated with AI help.

Website: `https://link.voxdev.top/`

---

## 中文

# VoxLink 应用端

VoxLink 的独立客户端——桌面端、安卓端与 CLI。**不需要装模组**。它为模组覆盖不到的 Minecraft 版本准备，也给别的游戏用——只要它在本地开一个端口。和模组房双向互通，你建房模组玩家能进，模组建房你也能进。

**1.0.3** 带来了 Rust 重写的联机引擎与 CLI，以及带游戏内悬浮窗的独立安卓客户端。

## 相关链接

| | |
|---|---|
| 官网 | https://link.voxdev.top/ |
| VoxLink 模组（GitHub） | https://github.com/AUGUHDAR/VoxLink |
| MC百科 | https://www.mcmod.cn/class/28295.html |
| Modrinth | https://modrinth.com/mod/voxlink |
| CurseForge | https://www.curseforge.com/minecraft/mc-mods/voxlink |
| QQ群 | https://qm.qq.com/cgi-bin/qm/qr?k=OEkk9L8m8jdFMkbGDhKZs0u2U0azLAPo&jump_from=webapi |
| Discord | https://discord.gg/XaAFxvzPDS |
| 下载（Releases） | https://github.com/AUGUHDAR/VoxLink-app/releases（Gitee 有同步镜像） |
| 开发文档 | [docs/development.md](docs/development.md) |
| CLI / 启动器接入 | [docs/cli-integration.md](docs/cli-integration.md) |
| 安卓真机验收清单 | [docs/android-acceptance-checklist.md](docs/android-acceptance-checklist.md) |

---

## 两个版本

| | **UI 版** | **CLI 版** |
|---|---|---|
| 是什么 | 有窗口，点开就用 | 同一套引擎，无窗口，给启动器调用 |
| 给谁用 | 玩家 | 第三方启动器（PCL、WUHUICL、HMCL…）、脚本、无界面机器 |
| 体积 | 完整 | 比 UI 版小很多 |
| 平台 | Windows / Linux / macOS（`VoxLink-UI-*`）+ Android（`VoxLink-App-android-*.apk`） | Windows / Linux / macOS / Android（arm64、armv7a） |

都是单文件——不用安装、不写注册表、不需要额外运行时。**联机引擎、房间格式、协议能力两边是同一份代码**；
桌面版、CLI 和安卓端共用同一个 Rust 核心 `voxlink-core`。差别只在"要动窗口"的那几件事：浏览目录的原生对话框、模组同步的选择与下载进度、逐屏语言切换，CLI 没有对应命令（清单与边界见 `docs/cli-integration.md`）。

## 1.0.3 更新亮点

- **安卓版正式发布**：独立竖屏客户端，不装模组也能建房加房；带**游戏内悬浮窗**，玩着 MC（FCL / Pojav）也能看大厅、建房、加房、复制本机地址。
- **联机引擎全面重写为 Rust**：打洞、可靠 UDP 传输、TURN / 玩家中继与热备全部换成新实现。
- **CLI 改用 Rust 重写**：命令表与 JSON/NDJSON 契约保持不变（37 条命令），给启动器嵌入用。
- 修复：房主角色的信令误拦、管理员屏蔽房名不生效、无公网 IPv6 建房失败、中继本地端口连不进、热备请求空发、ModSync 清单不完整缓存；优化：中继后台升级直连、分段续传下载提速、连接日志更完整、日志上传区分客户端类型。

完整更新说明见 [changelog-1.0.3.md](changelog-1.0.3.md)。

## 如何游玩

**建房**：开好 MC（局域网存档或你自己的服务端），打开应用端建房，拿到一个 **6 位房间码**，发给好友。无需端口映射，无需改路由器，无需服务器，你甚至不需要知道公网 IP 是什么。

**加房**：输入好友给的房号。隧道打通后应用端会给你一个地址——`127.0.0.1:<端口>` 或 `hostIp:端口`——在 MC 的「多人游戏 → 添加服务器」里填进去就完事。

**安卓端**：装 APK，允许通知（要用悬浮窗再开「显示在其他应用上层」）；在 FCL/Pojav 开好世界后，切回 VoxLink 或在游戏内点悬浮球，就能建房 / 加房 / 看状态。安卓的 `/proc/net` 按 UID 隔离，探测不到游戏端口，所以端口需要手动填。

应用端建的房会出现在模组大厅里，模组建的房也能在应用端大厅看到。从 **1.2.0** 起房间还能镜像到 **Happy Link**，那边（含基岩版侧）的玩家可以直接进你的原版房。

## 后备与中继

直连打洞失败时 VoxLink 不会放弃，而且从 **1.2.0** 起这件事它自己判断、自己处理，界面上没有按钮要你点：

- **TURN 中继** — 由 VoxLink 自建的标准 RFC 5766 中继节点承载流量。
- **玩家中继** — 从当前在线的公开大厅玩家里挑一个网络条件合适的 Cone-NAT 玩家做转发节点。这条流量 **绝不经过服务器**，中继的玩家本身几乎无感知。
- **无缝换道** — 中继建起来了但其实已经死了的，几秒内会被发现并立刻换到另一条道，已经发出去的数据不丢。两条道都用不了就回头继续打洞。

连上之后应用端还会在后台继续尝试升级成直连，成功了就平滑切换，你这边不用重连。设置里有一个"玩家中继"开关，管两头：关了就不为别人中继、也用不了别人的中继，挺公平（TURN 兜底不受它影响，仍然自动）。

## 房间

房间名在大厅公开展示前会经过 AI 审核。公开房间带标签、游戏版本与房主信息进大厅，大厅 **不暴露任何人的真实 IP**，全程 P2P。

## 兼容性

应用端和模组说的是同一套线上协议——打洞、可靠 UDP 传输逐字节一致——所以 1.20.1 的模组房主和 1.21.11 的应用端房主可以互相进房。模组同步内置：房主发布清单，房客进房前拿到差异对比，带真名、真图标和直链下载。

多语言，与模组同源 13 种：English、简体中文、繁體中文、日本語、한국어、Français、Deutsch、Español、Русский、Português (Brasil)、العربية、文言文、拉丁文。

## 给启动器开发者

CLI 版就是为被集成而生的：每条命令回答一行 JSON，建房/加房这类长任务用 NDJSON 逐行推事件，`voxlink-cli describe --json` 直接把机器可读的命令表、协议号和能力清单交给你，启动器可以在拉起之前自检。详见 [docs/cli-integration.md](docs/cli-integration.md)。

安卓启动器可以直接复用同一份引擎：发布资产里的 `VoxLink-CLI-android-arm64` / `armv7a` 是 PIE 可执行文件，改名为 `jniLibs/<abi>/libvoxlink.so` 后作为子进程启动即可（与官方 APK 里的 `lib/arm64-v8a/libvoxlink.so` 逐字节相同），**不是 JNI 库**，不需要 `System.loadLibrary`。同 UID 读取自己游戏目录、环境变量与注意事项都在 [docs/cli-integration.md](docs/cli-integration.md) 的安卓章节。

## 开发与贡献

仓库是 Cargo workspace，一份 Rust 核心套三种壳：

- **`voxlink-core`**（`app/rust/desktop/crates/voxlink-core`）——联机引擎、会话/信令、打洞/中继/RUDP/TURN、ModSync、工单、设置、更新与本机回环 UI 服务。
- **`voxlink-cli`**（`app/rust/desktop/crates/voxlink-cli`）——`voxlink` 可执行文件；也交叉编译到 Android 后以 `libvoxlink.so ui serve` 运行。
- **桌面 UI**（`app/rust/desktop/src-tauri` + `app/rust/desktop/frontend`）——Tauri 2 壳 + 手写原生 HTML/CSS/JS 前端（无需 Node 构建）。
- **安卓 App**（`app/rust/android/platforms`）——零第三方依赖的 Kotlin 壳、前台服务、WebView 与悬浮窗，运行同一份 Rust 引擎。

环境要求：Rust 1.85+；Windows 需要 VS 2022 Build Tools + Windows SDK；桌面构建需要 `cargo-tauri` v2；安卓 APK 需要 JDK 17 + Android SDK + NDK 26.3.11579264。Windows 测试用 `scripts\cargo-host-test.cmd`，其他平台直接 `cargo test -p voxlink-core -p voxlink-cli`。

先从 **[docs/development.md](docs/development.md)** 开始：完整架构、目录说明、构建/测试/CI、IPC 与事件契约、Tauri/Android 踩坑清单、版本与发布流程都在里面。

## 遇到 BUG 怎么办

优先用应用内的工单系统——它会自动带上你的连接日志，你可以继续追问、也能撤回自己发的最后一条。或者去 `https://github.com/AUGUHDAR/VoxLink-app/issues` 开 issue。

请说明你们的网络环境——家用宽带？校园网？手机热点？——并带上双方的日志。没有日志我只能猜你们那边发生了什么。

## 技术原理

**UDP 打洞 + STUN** 做 NAT 探测与打洞，链路建立后用自研 **可靠 UDP 传输** 承载游戏流量，失败时由 **标准 TURN（RFC 5766）** 与 **玩家中继** 兜底。信令服务器仅在握手阶段交换地址，游戏数据不经过服务器。核心用 Rust 实现（桌面端 Tauri 2，CLI 版零 GUI 依赖）；安卓端是 Kotlin 原生壳，把同一份 Rust 引擎作为随包 sidecar 运行。部分代码由 AI 辅助生成。

官网：`https://link.voxdev.top/`