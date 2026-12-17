## English

# VoxLink App

The standalone client for VoxLink — no mod needed. It's available for Windows, Linux, macOS and Android, plus a command-line build for launchers and scripts. If you're hosting with the VoxLink mod, app users can join your room, and app hosts show up in the mod's lobby too.

## Links

| | |
|---|---|
| Official Website | https://link.voxdev.top/ |
| VoxLink mod (GitHub) | https://github.com/AUGUHDAR/VoxLink |
| VoxLink mod (Gitee) | https://gitee.com/AUGUHDAR/VoxLink |
| MC Wiki (mcmod.cn) | https://www.mcmod.cn/class/28295.html |
| Modrinth | https://modrinth.com/mod/voxlink |
| CurseForge | https://www.curseforge.com/minecraft/mc-mods/voxlink |
| QQ Group | https://qm.qq.com/cgi-bin/qm/qr?k=OEkk9L8m8jdFMkbGDhKZs0u2U0azLAPo&jump_from=webapi |
| Discord | https://discord.gg/XaAFxvzPDS |

## Download (Gitee direct links)

**Desktop app**

| Platform | Download |
|---|---|
| Windows (x64) | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-UI-windows-amd64-v1.0.3.exe |
| Linux (x64) | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-UI-linux-amd64-v1.0.3 |
| macOS (Apple Silicon) | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-UI-darwin-arm64-v1.0.3 |

**Android app**

| Platform | Download |
|---|---|
| Android (arm64) | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-App-android-v1.0.3.apk |

**Command-line build** (for launchers / scripts / headless machines)

| Platform | Download |
|---|---|
| Windows (x64) | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-windows-amd64-v1.0.3.exe |
| Linux (x64) | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-linux-amd64-v1.0.3 |
| Linux (arm64) | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-linux-arm64-v1.0.3 |
| macOS (Apple Silicon) | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-darwin-arm64-v1.0.3 |
| macOS (Intel) | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-darwin-amd64-v1.0.3 |
| Android (arm64) | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-android-arm64-v1.0.3 |
| Android (armv7a) | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-android-armv7a-v1.0.3 |

Checksums:

- Desktop / CLI: https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/SHA256SUMS-v1.0.3.txt
- Android: https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/SHA256SUMS-android-v1.0.3.txt

Linux and macOS builds need `chmod +x` after downloading. Older versions, zip copies of the CLI and file lists are on the [Gitee releases page](https://gitee.com/AUGUHDAR/VoxLink-app/releases) and [GitHub Releases](https://github.com/AUGUHDAR/VoxLink-app/releases).

## How to play

Open your singleplayer world to LAN (or start your own server), open VoxLink App, create a room, and you'll get a **6-digit room code**. Send it to your friend, they enter it, wait for the tunnel to come up, and they'll get an address like `127.0.0.1:<port>` or `hostIp:port`. Put that into Minecraft's *Multiplayer → Add Server* and you're in. No port forwarding, no router setup, no server rental — you don't even need to know what a public IP is.

On Android, install the APK and use it just like the desktop app. While you're in Minecraft (FCL, Pojav, etc.), a small floating ball stays on the edge of the screen — tap it to create a room, join a room, or copy the address without switching apps. Android doesn't let apps inspect other processes' listening ports, so you have to type the port in yourself when hosting (FCL shows it when you open a world to LAN).

## When direct connection fails

VoxLink tries UDP hole punching first. If two networks just won't connect directly, it falls back automatically to a TURN relay or to another player online in the lobby acting as a peer relay. There's no button to press. After a relay is up, VoxLink keeps trying to punch a direct path in the background and switches back smoothly once it succeeds.

There's a "peer relay" switch in settings: turn it off and you won't relay traffic for others, but you also can't use other players as relays. TURN relay is not affected.

## Host's mods

When joining a room, the app fetches the host's mod list and shows what you're missing — real names, icons and download links. You'll need to restart Minecraft after downloading. It only checks whether required mods are present and whether versions match; it can't tell if two mods will conflict or crash. If you're joining a stranger's room with lots of mods, consider using a clean client or turning this off.

## Rooms and lobby

Public rooms show up in the lobby with tags, game version and host info. Room names and custom tags are checked before being shown. The lobby never reveals anyone's real IP.

## Compatibility and languages

App rooms and mod rooms use the same protocol, so they can join each other, and the app works with any Minecraft version — or any other game that listens on a local TCP/UDP port. The interface is available in 13 languages: English, Simplified Chinese, Traditional Chinese, Japanese, Korean, French, German, Spanish, Russian, Portuguese (Brasil), Arabic, Classical Chinese and Latin.

## Found a bug?

Use the in-app ticket system — it attaches your connection log automatically, and you can reply or retract your own messages. Or open an issue on [GitHub](https://github.com/AUGUHDAR/VoxLink-app/issues) / [Gitee](https://gitee.com/AUGUHDAR/VoxLink-app/issues).

Please tell us what your network looks like (home broadband, campus WiFi, phone hotspot, etc.) and include logs from both the host and the joiner. With only one side's log it's hard to tell what went wrong.

## For launcher developers

The CLI build prints one JSON line per command, streams NDJSON events with `--events ndjson`, and `voxlink-cli describe --json` gives you the full command table, protocol version and capabilities. Android launchers can also bundle `VoxLink-CLI-android-arm64` / `armv7a` as `libvoxlink.so` and run it as a child process — it's the same executable as the `lib/arm64-v8a/libvoxlink.so` inside the official APK, not a JNI library.

Build instructions, project layout, CLI/launcher integration and release steps are all in [docs/development.md](docs/development.md).

## How it works

VoxLink checks your network and NAT type before punching and picks a strategy based on that. Direct connections use UDP hole punching with STUN, and game traffic runs over a custom reliable UDP transport. When punching fails, a standard TURN relay (RFC 5766) or a peer relay takes over. The signaling server only swaps addresses during connection setup — game data stays peer-to-peer and doesn't go through the server.

The desktop app and CLI are written in Rust (Tauri 2 for the desktop UI, no GUI dependencies in the CLI). The Android app is a Kotlin shell that runs the same Rust engine as `libvoxlink.so`. Some code was written with AI help.

Website: `https://link.voxdev.top/`

---

## 中文

# VoxLink 应用端

VoxLink 的独立客户端，不用装模组也能和朋友联机。Windows、Linux、macOS 和安卓都能用，另外还有给启动器准备的命令行版。模组建的房应用端能进，应用端建的房模组也能进，两边互通。

## 相关链接

| | |
|---|---|
| 官网 | https://link.voxdev.top/ |
| VoxLink 模组（GitHub） | https://github.com/AUGUHDAR/VoxLink |
| VoxLink 模组（Gitee） | https://gitee.com/AUGUHDAR/VoxLink |
| MC百科 | https://www.mcmod.cn/class/28295.html |
| Modrinth | https://modrinth.com/mod/voxlink |
| CurseForge | https://www.curseforge.com/minecraft/mc-mods/voxlink |
| QQ群 | https://qm.qq.com/cgi-bin/qm/qr?k=OEkk9L8m8jdFMkbGDhKZs0u2U0azLAPo&jump_from=webapi |
| Discord | https://discord.gg/XaAFxvzPDS |

## 下载（Gitee 直链）

**桌面版**

| 平台 | 下载地址 |
|---|---|
| Windows（x64） | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-UI-windows-amd64-v1.0.3.exe |
| Linux（x64） | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-UI-linux-amd64-v1.0.3 |
| macOS（Apple Silicon） | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-UI-darwin-arm64-v1.0.3 |

**安卓版**

| 平台 | 下载地址 |
|---|---|
| Android（arm64） | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-App-android-v1.0.3.apk |

**命令行版**（给启动器、脚本或无界面机器用）

| 平台 | 下载地址 |
|---|---|
| Windows（x64） | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-windows-amd64-v1.0.3.exe |
| Linux（x64） | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-linux-amd64-v1.0.3 |
| Linux（arm64） | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-linux-arm64-v1.0.3 |
| macOS（Apple Silicon） | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-darwin-arm64-v1.0.3 |
| macOS（Intel） | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-darwin-amd64-v1.0.3 |
| Android（arm64） | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-android-arm64-v1.0.3 |
| Android（armv7a） | https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/VoxLink-CLI-android-armv7a-v1.0.3 |

校验和：

- 桌面版 / 命令行版：https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/SHA256SUMS-v1.0.3.txt
- 安卓版：https://gitee.com/AUGUHDAR/VoxLink-app/releases/download/1.0.3/SHA256SUMS-android-v1.0.3.txt

Linux 和 macOS 下载后记得先 `chmod +x`。旧版本、命令行版的 zip 压缩包和完整文件列表在 [Gitee 发行版](https://gitee.com/AUGUHDAR/VoxLink-app/releases) 和 [GitHub Releases](https://github.com/AUGUHDAR/VoxLink-app/releases) 页面。

## 怎么玩

打开你的存档并「对局域网开放」（或者开你自己的服务器），打开 VoxLink 应用端，创建房间，会得到一个 **6 位房间码**。把房号发给朋友，朋友填进去，等隧道打通，会拿到一个像 `127.0.0.1:<端口>` 或 `hostIp:端口` 的地址。把它填进 MC 的「多人游戏 → 添加服务器」就能进。不用配端口映射，不用改路由器，不用租服务器，也不用懂公网 IP 是什么。

安卓版装好 APK 用法一样，界面是竖屏的。玩 MC 的时候（FCL、Pojav 这些），屏幕边上会有一个悬浮球，不用切出游戏，点开就能建房、加房、复制连接地址。安卓系统不让应用读取别的进程监听的端口，所以安卓上建房需要自己填端口（FCL 开局域网的时候会显示）。

## 直连不上怎么办

默认会先尝试 UDP 打洞直连。实在连不上，会自动走 TURN 中继，或者从在线的大厅玩家里找一个网络合适的做玩家中继，不用你手动点。连上中继以后，后台还会继续尝试打洞，什么时候直连打通了就自己切回去，不会断线。

设置里的「玩家中继」可以关：关掉之后不帮别人转发，也用不了别人的中继，TURN 中继不受影响。

## 房主的模组

加房的时候会拉取房主的模组列表，告诉你缺哪些，带真实名字、图标和下载链接，勾选后可以直接下，下完要自己重启游戏。这个功能只检查模组有没有缺、版本对不对，查不出模组之间的冲突，也保证不了不会崩。进陌生人房间的话，建议用只装了 VoxLink 和 Fabric API 的干净客户端，或者在设置里把这个功能关掉。

## 房间和大厅

公开房间会显示在大厅里，带标签、游戏版本和房主信息。房间名和自定义标签公开前会先过一遍 AI 审核。大厅不会暴露任何人的真实 IP。

## 兼容性和语言

应用端和模组用的是同一套协议，模组建的房应用端能进，应用端建的房模组也能进，MC 什么版本都行，也可以拿来联其他在本地开 TCP/UDP 端口的游戏。界面支持 13 种语言：English、简体中文、繁體中文、日本語、한국어、Français、Deutsch、Español、Русский、Português (Brasil)、العربية、文言文、拉丁文。

## 遇到 BUG 怎么办

优先用应用里的工单，它会自动带上你的连接日志，你还可以继续回复或者撤回自己发错的那条。也可以去 [GitHub](https://github.com/AUGUHDAR/VoxLink-app/issues) 或 [Gitee](https://gitee.com/AUGUHDAR/VoxLink-app/issues) 提 issue。

麻烦说一下双方是什么网络环境（家用宽带、校园网、手机热点之类），再把房主和房客两边的日志都带上。只有一边的日志的话，基本只能靠猜。

## 给启动器开发者

命令行版每条命令输出一行 JSON，建房/加房这类长任务加 `--events ndjson` 会一直推事件，`voxlink-cli describe --json` 能拿到完整的命令表、协议号和能力列表。安卓启动器也可以直接把 `VoxLink-CLI-android-arm64` / `armv7a` 改名为 `libvoxlink.so` 放进自己的包里当子进程启动——它和官方 APK 里的 `lib/arm64-v8a/libvoxlink.so` 是同一个文件，不是 JNI 库，不需要 `System.loadLibrary`。

怎么构建、代码怎么组织、CLI 和安卓 sidecar 怎么接、怎么发版，都写在 [docs/development.md](docs/development.md) 里了。

## 技术原理

打洞前会先探测网络环境和 NAT 类型，再选择最合适的打洞方式，用的是 UDP 打洞 + STUN，打洞策略参考了 EasyTier 的思路。连上以后游戏流量走自研的可靠 UDP 传输。直连失败时由标准 TURN（RFC 5766）或玩家中继兜底。信令服务器只在连接阶段交换地址，游戏数据全程 P2P 直连，不经过服务器。

桌面端和命令行版是 Rust 写的（桌面用 Tauri 2，命令行版没有图形依赖）；安卓 App 是 Kotlin 壳，里面跑的是同一份 Rust 引擎，也就是包里的 `libvoxlink.so`。部分代码由 AI 辅助生成。

官网：`https://link.voxdev.top/`