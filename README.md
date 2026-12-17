## English

# VoxLink App

VoxLink App lets you play with friends without installing the mod. It works with Minecraft on any version, and with any other game that opens a local TCP/UDP port. Builds are available for Windows, Linux, macOS and Android, plus a CLI build for launchers. App rooms and mod rooms can join each other.

## Links

| | |
|---|---|
| Official Website | https://link.voxdev.top/ |
| VoxLink App (Gitee) | https://gitee.com/AUGUHDAR/VoxLink-app |
| VoxLink mod (GitHub) | https://github.com/AUGUHDAR/VoxLink |
| VoxLink mod (Gitee) | https://gitee.com/AUGUHDAR/VoxLink |
| MC Wiki (mcmod.cn) | https://www.mcmod.cn/class/28295.html |
| Modrinth | https://modrinth.com/mod/voxlink |
| CurseForge | https://www.curseforge.com/minecraft/mc-mods/voxlink |
| QQ Group | https://qm.qq.com/cgi-bin/qm/qr?k=OEkk9L8m8jdFMkbGDhKZs0u2U0azLAPo&jump_from=webapi |
| Discord | https://discord.gg/XaAFxvzPDS |

## How to use

Open your world to LAN (or start your own server), create a room in the app, and send the 6-digit room code to your friend. Once they enter it and the tunnel connects, you get an address like `127.0.0.1:<port>` or `hostIp:port`. Put that in Minecraft's server address field and join.

On Android, while you're in Minecraft (FCL, Pojav, etc.), a floating ball appears on the edge of the screen after you switch away from the app. Tap it to create a room, join a room or copy the address. You need to allow "display over other apps" in Settings → 游戏内悬浮窗 first. Hosting on a phone requires entering the port yourself; FCL shows it when opening a world to LAN.

## When a direct connection fails

VoxLink tries a direct connection first. If the two networks can't connect, it switches to a relay automatically: the official TURN relay, or another player online in the lobby acting as a peer relay. Nothing to click. It keeps trying to punch a direct path in the background and switches back without dropping the connection once it succeeds.

You can turn off "peer relay" in settings. With it off, you won't relay traffic for others, and you can't use other players as relays either. TURN relay keeps working.

## Host's mods

When joining a room, the app fetches the host's mod list and shows the mods you're missing, with names, icons and download links. Restart Minecraft after downloading. It only checks required mods and versions; it can't detect mod conflicts or guarantee the game won't crash. Use a clean client for strangers' rooms, or turn this off in settings.

## Rooms and lobby

Public rooms show up in the lobby with tags, game version and host info. Room names and tags are checked by AI before being shown. The lobby never shows real IPs. Happy Link rooms appear in the lobby too, and players from either side can join each other.

## Requirements

- Desktop: Windows x64, Linux x64, macOS Apple Silicon. Single file, no installer. Linux needs GTK3 and WebKitGTK 4.1. There's no Intel Mac desktop build yet; Intel Macs can use the CLI build.
- Android: Android 8.0 or newer, arm64 APK only for now.
- The interface supports 13 languages.

## Found a bug?

Use the in-app ticket system first. It attaches your connection log automatically, and you can reply or retract your own messages. You can also open an issue on [GitHub](https://github.com/AUGUHDAR/VoxLink-app/issues) or [Gitee](https://gitee.com/AUGUHDAR/VoxLink-app/issues).

Include both sides' network environment (home broadband, campus WiFi, phone hotspot, etc.) and logs from the host and the joiner. Connection logs are uploaded automatically to help improve connection success; no private info is uploaded, and you can turn it off in settings.

## For launcher developers

See [docs/en/README.md](docs/en/README.md) for CLI, events and Android integration.

---

## 中文

# VoxLink 应用端

VoxLink 的独立客户端，不装模组也能联机。Minecraft 什么版本都能用，也可以拿来联其他在本地开 TCP/UDP 端口的游戏。支持 Windows、Linux、macOS 和 Android，另有给启动器用的 CLI 版。应用端和模组的房间互通。

## 相关链接

| | |
|---|---|
| 官网 | https://link.voxdev.top/ |
| VoxLink 应用端（Gitee） | https://gitee.com/AUGUHDAR/VoxLink-app |
| VoxLink 模组（GitHub） | https://github.com/AUGUHDAR/VoxLink |
| VoxLink 模组（Gitee） | https://gitee.com/AUGUHDAR/VoxLink |
| MC百科 | https://www.mcmod.cn/class/28295.html |
| Modrinth | https://modrinth.com/mod/voxlink |
| CurseForge | https://www.curseforge.com/minecraft/mc-mods/voxlink |
| QQ群 | https://qm.qq.com/cgi-bin/qm/qr?k=OEkk9L8m8jdFMkbGDhKZs0u2U0azLAPo&jump_from=webapi |
| Discord | https://discord.gg/XaAFxvzPDS |

## 怎么用

房主开好局域网或自己的服务器，在应用里建房，把 6 位房号发给朋友。朋友输入房号，等隧道连上后拿到 `127.0.0.1:<端口>` 或 `hostIp:端口`，填进 MC 的服务器地址就能进。

安卓版玩 MC 时（FCL、Pojav 等），切出应用后屏幕边缘会出现悬浮球，点开能直接建房、加房、复制地址。悬浮球要先在设置里授权「显示在其他应用上层」。手机建房要自己填端口，FCL 开局域网时会给端口号。

## 直连不上时

会先尝试直连。连不上就自动走中继（官方 TURN，或者大厅里在线玩家帮忙转发），不用手动操作。中继连上后后台还会继续打洞，直连打通了会自动切过去，不断线。

设置里可以关闭「玩家中继」：关了就不帮别人转发，也用不了别人的中继，TURN 中继不受影响。

## 房主的模组

加房时会拉取房主的模组列表，缺的模组会显示名字、图标和下载链接，下载完需要重启游戏。这里只检查必装模组和版本，不管模组冲突，也不保证不崩。进陌生人房间建议用纯净客户端，也可以在设置里关掉这个功能。

## 房间和大厅

公开房间会进大厅，带标签、游戏版本和房主信息。房间名和标签会先过 AI 审核再展示，大厅不显示真实 IP。Happy Link 的互通房间也会出现在大厅，两边可以互相加入。

## 系统要求

- 桌面版：Windows x64、Linux x64、macOS Apple Silicon，单文件免安装。Linux 需要 GTK3 和 WebKitGTK 4.1。Intel Mac 暂时没有桌面版，可以先用 CLI 版。
- 安卓版：Android 8.0 及以上，目前只有 arm64 安装包。
- 界面支持 13 种语言。

## 遇到 BUG

应用里有工单，会自动带上连接日志，也能继续回复或撤回。也可以去 GitHub 或 Gitee 提 issue。

请说明双方网络环境（家用宽带、校园网、手机热点等），并附上房主和房客两边的日志。连接日志会自动上传用于改善打洞成功率，不含隐私信息，设置里可以关闭。

## 给启动器开发者

CLI、事件和安卓接入文档看 [docs/zh-CN/README.md](docs/zh-CN/README.md)。