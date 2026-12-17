## English

# VoxLink App

VoxLink App lets you play with friends without installing the mod. It works with Minecraft and any other game that opens a local TCP/UDP port. Builds are available for Windows, Linux, macOS and Android, plus a CLI build for launchers. App rooms and mod rooms can join each other.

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

## Download

Latest builds are on [GitHub Releases](https://github.com/AUGUHDAR/VoxLink-app/releases) and [Gitee 发行版](https://gitee.com/AUGUHDAR/VoxLink-app/releases). Desktop builds are single files you can run directly. Android comes as an APK.

## How to use

Open your world to LAN (or start your own server), create a room in the app, and send the 6-digit room code to your friend. Once they enter it and the tunnel connects, you'll get an address like `127.0.0.1:<port>` or `hostIp:port`. Put that into the game's server address field.

On Android the layout is portrait. The first launch asks for notification permission; allow it. When you switch away to Minecraft (FCL, Pojav and so on), a floating ball appears on the edge of the screen. Tap it to create a room, join a room or copy the address without leaving the game. To show it, allow "display over other apps" in Settings → 游戏内悬浮窗. Android doesn't let apps check which ports other processes are listening on, so when hosting on a phone you have to enter the port yourself. FCL shows it when you open a world to LAN.

## When a direct connection fails

VoxLink tries a direct connection first. If the two networks can't connect, it switches to a relay on its own, either the official TURN relay or another player online in the lobby acting as a peer relay. There's no button to press. It keeps trying to build a direct path in the background and switches back without dropping the connection once punching succeeds.

You can turn off "peer relay" in settings. With it off, you won't relay traffic for others, and you can't use other players as relays either. TURN relay still works.

## Host's mods

When joining a room, the app fetches the host's mod list and shows the missing mods with names, icons and download links. Restart Minecraft after downloading. This only checks whether required mods are missing or have the wrong version; it can't detect conflicts between mods or guarantee the game won't crash. Use a clean client for strangers' rooms, or turn this feature off in settings.

## Rooms and lobby

Public rooms appear in the lobby with tags, game version and host info. Room names and tags are checked by AI before being shown. The lobby never shows anyone's real IP. Happy Link rooms show up in the lobby too, and players on that side can join your room.

## Requirements and compatibility

- Desktop: Windows x64, Linux x64 and macOS Apple Silicon. There is no Intel Mac desktop build yet; Intel Macs can use the CLI build. Linux desktop needs GTK3 and WebKitGTK 4.1 installed.
- Android: Android 8.0 or newer, arm64 APK only for now.
- App rooms and mod rooms use the same protocol and can join each other. Any Minecraft version works, and so does any other game with a local TCP/UDP port.
- The interface supports 13 languages.

## Found a bug?

Use the in-app ticket system first. It attaches your connection log automatically, and you can reply or retract your own messages. You can also open an issue on [GitHub](https://github.com/AUGUHDAR/VoxLink-app/issues) or [Gitee](https://gitee.com/AUGUHDAR/VoxLink-app/issues).

Tell us what both sides' networks look like (home broadband, campus WiFi, phone hotspot, etc.) and include logs from both the host and the joiner. The app uploads connection logs automatically to help improve connection success. It doesn't upload private info, and you can turn it off in settings.

## For launcher developers

See [docs/development.md](docs/development.md) for the CLI and Android integration.

---

## 中文

# VoxLink 应用端

VoxLink 应用端不用装模组，打开就能和朋友联机。支持 Minecraft，也支持其他在本地开 TCP/UDP 端口的游戏。Windows、Linux、macOS 和安卓都能用，另外有给启动器用的命令行版。模组房和应用端房可以互相加入。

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

## 下载

最新版本在 [GitHub Releases](https://github.com/AUGUHDAR/VoxLink-app/releases) 和 [Gitee 发行版](https://gitee.com/AUGUHDAR/VoxLink-app/releases) 下载。桌面版是单文件，打开就能用；安卓版装 APK。

## 怎么用

房主把存档对局域网开放，或者开自己的服务器，然后在应用里创建房间，拿到 6 位房号发给朋友。朋友填好房号，等隧道连上后会给出 `127.0.0.1:<端口>` 或 `hostIp:端口` 这样的地址，填进游戏的服务器地址就行。

手机端是竖屏界面，第一次打开会要通知权限，允许就行。玩 MC 时切出应用（FCL、Pojav 这些启动器都可以），屏幕边缘会出现悬浮球，点开就能建房、加房、复制地址，不用来回切应用。悬浮窗要先去「设置 → 游戏内悬浮窗」授权「显示在其他应用上层」才会出现。安卓系统不让应用查看别的进程监听的端口，所以手机建房要自己填端口，FCL 开局域网的时候会显示。

## 直连不上怎么办

先尝试直连。两边网络连不上时会自动切到中继，可能是官方的 TURN 中继，也可能是大厅里某个网络合适的在线玩家帮忙转发，不用手动点。连上中继以后，后台还会继续尝试打洞，什么时候直连打通了就自动切回去，不会断线。

设置里的「玩家中继」可以关掉。关了就不会帮别人转发，也用不了别人的中继，TURN 中继不受影响。

## 房主的模组

加房时会获取房主的模组列表，缺少的模组会显示名字、图标和下载链接，可以直接下载，下完要自己重启游戏。这个功能只检查必装模组有没有缺、版本对不对，查不出模组之间的冲突，也不能保证游戏不崩。进陌生人房间建议用干净客户端，或者在设置里关掉这个功能。

## 房间和大厅

公开房间会显示在大厅里，带标签、游戏版本和房主信息。房间名和标签在展示前会经过 AI 审核。大厅不会显示任何人的真实 IP。大厅里也能看到 Happy Link 的互通房间，那边的玩家可以加入你的房间。

## 系统要求和兼容性

- 桌面版支持 Windows x64、Linux x64 和 macOS Apple Silicon。目前没有 Intel Mac 的桌面版，Intel Mac 可以用命令行版。Linux 桌面版需要系统装有 GTK3 和 WebKitGTK 4.1。
- 安卓版需要 Android 8.0 及以上，目前只提供 64 位（arm64）APK。
- 应用端和模组端使用同一套协议，房间可以互相加入。Minecraft 不限版本，其他在本地开 TCP/UDP 端口的游戏也能用。
- 界面支持 13 种语言。

## 遇到 BUG

优先用应用里的工单，提交时会自动带上连接日志，也能继续回复和撤回。也可以去 [GitHub](https://github.com/AUGUHDAR/VoxLink-app/issues) 或 [Gitee](https://gitee.com/AUGUHDAR/VoxLink-app/issues) 提 issue。

请说明双方是什么网络环境（家用宽带、校园网、手机热点之类），再把房主和房客两边的日志带上。应用会自动上传连接日志帮助改善打洞成功率，不会上传隐私信息，不想要的话可以在设置里关掉。

## 给启动器开发者

CLI 和安卓接入方式见 [docs/development.md](docs/development.md)。