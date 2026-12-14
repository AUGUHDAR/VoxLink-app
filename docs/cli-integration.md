# VoxLink CLI 调用说明

> 面向启动器与脚本作者。CLI 版与 UI 版**编译同一份联机引擎**（Rust `crates/voxlink-core` 的
> `engine`、`punch_driver`、`protocol::stun`、`transport::rudp_conn`、`relay`、`net::bridge`、
> `protocol::std_turn`、`relay::auto`、`session` 全部无 feature 门控，两个产物都链进去），
> 打洞、TURN、中继、互通的行为逐语句一致。
> **功能面对齐情况**（2026-11-03 复核，命令 36 条）：
> 模组同步已补齐全套（`modsync gate/download/state/wait/cancel/bypass/clear/skipped/note/
> host-status/rebuild/settings/settings save`），`room join` 默认就走必装模组门控
> （`--modsync gate|apply|skip|off`，默认 `gate`）。
> 仍属 UI 专有的只有"需要图形环境"的几项：原生目录选择框、工单附件选择框、开浏览器。
> 这些在 CLI 下用路径参数替代（`--files`、`modsync settings save --json` 里给 `modsDir`）。
> CLI 另有 UI 前端未用的 `relay status` / `relay list` / `ticket viewed`。
> 目标是**尽量向后兼容**：命令与字段以本文与 `describe --json` 为准，我们会避免破坏性改动；
> 若确有需要调整，会在同一版本线上保留兼容路径，并在发版说明里标注。

## 基本形态

发布资产名是 `VoxLink-CLI-<os>-<arch>-v<版本>`，可执行文件名是 `voxlink`（下文示例统一写作 `voxlink-cli`，指的就是这个可执行文件，重命名不影响行为）。

```
voxlink-cli <域> <动作> [参数]        # 一次性命令，stdout 输出一行 JSON 后退出
voxlink-cli <域> <动作> --events ndjson  # 长任务：先一行结果，随后逐行推送事件流
voxlink-cli describe --json          # 机器可读：命令表 + 协议号 + 能力清单 + 常量
voxlink-cli --version                # 版本与协议号
```

## 统一信封

除事件流外，所有输出都是一行 JSON：

```json
{"ok":true,"data":{…}}
{"ok":false,"error":"ROOM_NOT_FOUND","code":"ROOM_NOT_FOUND","message":"房号不存在或密码不对"}
```

`code` 是机器可读错误码（与 VoxLink 服务端同源），启动器按码分支即可，`message` 是按 `--lang` 渲染的人话，不要拿去匹配。

## 事件流

`--events ndjson` 时，每行一个事件对象：

```json
{"event":"state","phase":"p2p","status":"trying","ts":…}
{"event":"state","phase":"relay","status":"success","address":"127.0.0.1:51234","ts":…}
{"event":"log","level":"info","msg":"…","ts":…}
```

`phase` 取 `p2p` / `direct` / `relay`，`status` 取 `trying` / `success` / `failed`。拿到 `address` 就写进 MC 服务器地址。

## 典型集成流程

```
voxlink-cli room create --name "我的服" --port 25565 --events ndjson
voxlink-cli room join --code AB12CD --events ndjson
voxlink-cli room leave
```

## 让别人看出这是你的启动器（--client-tag）

`room create` 可以带一个来源标签，服务器后台与大厅的"标签"行会原样显示它——
模组房显示的是 `forge` / `neoforge` 这类加载器名，你的启动器房显示的就是你给的这个词：

```
voxlink-cli room create --name "我的服" --port 25565 --client-tag "星光启动器"
```

规则（`describe --json` 里也能查到）：

- 最长 **10 个字**，中文一个字算一个；超了直接报 `INVALID_PARAMS`，不会静默丢掉。
- 允许：字母、数字、下划线、连字符、中文、单个空格；大小写不敏感（存的是小写形式）。
- 引号、尖括号、控制字符会被剔掉，剔完什么都不剩则视为没传。
- 只想长期固定一个标签：`voxlink-cli settings save --client-tag pcl2`；
  建房时带 `--client-tag` 则以当次的为准，不影响持久值。
- 不带这个参数时，应用端房在后台显示为 "APP"（按客户端类型自动标的）。

日志、工单、中继开关等其余命令请用 `describe --json` 枚举——那一份是实时从程序里出来的，永远比文档准。

## 退出码（2026-10-11 逐条实测）

| 退出码 | 含义 | 例子 |
|---|---|---|
| `0` | `{"ok":true,…}` | 正常返回 |
| `1` | 业务错误：参数值不合法、当前状态做不了这件事、服务端拒绝 | `INVALID_PARAMS`、`NO_SESSION`、`TICKET_NOT_FOUND`、`TICKET_MSG_NOT_FOUND`、`ROOM_NOT_FOUND` |
| `2` | 用法错误：命令本身不存在或命令行解析失败 | `USAGE`（`voxlink-cli room nope`） |

**别把 `1` 和 `2` 合并处理**：`2` 说明你拼错了命令，升级 CLI 时会静默失效；
`1` 说明命令是对的、只是这次不该做。两种都要在启动器里显示不同的话术。

## 一次性调用 ≠ 能操作别人的会话（最容易踩的一条）

会话（房号、token、信令连接、打洞状态）**活在那个进程里**，进程之间没有 IPC。所以：

```bash
voxlink-cli room create --name 房名 --port 25565            # 打印结果后立刻退出
voxlink-cli room status                                     # → {"room":null,"state":"idle"}
voxlink-cli room update --name 新名                          # → NO_SESSION
```

上面那三条不会报错，但也不会生效——因为每条都开了一个新进程、各自没有会话。
**要持续操作一个房间，就必须在带 `--events ndjson` 的那个进程存活期间操作它**；
进程退出后房间不会立刻消失，而是靠服务端心跳 TTL（约 300 秒）自然过期，
所以别指望"再开一个进程去改名/退房"。

- 让进程活着：`--events ndjson`（结果行之后持续推事件）+ `--timeout 0`（不限时长），
  收 `SIGINT`/`SIGTERM` 会优雅离场并发 `/room/leave`。
- 只要一次性快照（查大厅、查房、查工单）：不带 `--events` 就够，退出即结束。

## 事件流字段口径（NDJSON）

| 事件 | 用途 | 要注意的字段 |
|---|---|---|
| `session:state` | 会话/房间状态变化 | `state`=`idle`/`creating`/`hosting`/`joining`/`in_room`；`room.*` 是服务端回包 |
| `conn:state` | 连接流程（打洞/中继） | **`address` 是本机桥接口**（`127.0.0.1:<随机端口>`），MC 客户端要连这个地址，不是房主公网地址；`phase`=`p2p`/`turn`/`prelay`/`direct`/`fed`，`status`=`trying`/`success`/`failed` |
| `net:log` | 逐行诊断日志 | `level`/`msg`；打洞失败原因、NAT 分级、中继决策都在这里 |
| `signal` | 原始信令（调试用） | `type`/`from`/`data` |

`room create`/`room join` 的**结果行**先出，事件随后；解析时按行 JSON 读，不要按"第一行是结果"写死偏移。

## 参数校验的边界（实测）

- `--client-tag`：≤10 个字（中文一字算一个），超了 `INVALID_PARAMS` 并告诉你当前几个字。
- `settings save --theme`：只接受 `light`/`dark`，其它值 `INVALID_PARAMS`（不会静默落盘）。
- `settings save --language`：只接受 `auto` 或 `settings get` 返回的 `languages` 里的代码。
- `serverUrl`：**不可改**，永远等于编译期内置的生产地址；`settings.json` 里存的历史自定义值读进来会被丢弃。
- `net stun`：返回**服务端看到的公网 IP**（不含 NAT 分级）。要看 NAT 分级，读驻留进程事件流里的
  `stun_probe_done nat=…`（或 `net stun` 之后的 `room create` 日志）。
- `net ports`：只列 **MC 的 java 进程**在监听的端口（按命令行特征识别），别的程序占着 25565 不会出现在这里。


---

# Android 启动器适配（v1.0.3+）

安卓产物是**同一个二进制**，两种放法任选：

| 产物 | 用途 |
|---|---|
| `VoxLink-CLI-android-arm64-vX.Y.Z` | 独立可执行（Termux / 启动器私有目录） |
| `VoxLink-CLI-android-armv7a-vX.Y.Z` | 32 位设备（NDK clang 外部链接构建） |
| APK 内 `lib/arm64-v8a/libvoxlink.so` | 与 arm64 产物**逐字节相同**（可校验 SHA-256） |

## 一、同 UID 直读：启动器最省事的一条路

**启动器 exec 本引擎 → 引擎继承启动器的 UID → 直接 `os.ReadDir` 启动器自己的游戏目录，
零权限、零弹窗，ModSync 完整可用。**

这是安卓上唯一不需要「所有文件访问」权限就能读到 `Android/data/<包名>/` 的做法，
因为那个目录的隔离是按 UID 做的，不是按路径。所以推荐启动器把二进制放进自己的
`nativeLibraryDir`（`lib/xxx.so` 会被系统解压到可执行位）或私有目录，然后：

```java
ProcessBuilder pb = new ProcessBuilder(
    new File(getApplicationInfo().nativeLibraryDir, "libvoxlink.so").getAbsolutePath(),
    "room", "join", "--code", "ABC123", "--events", "ndjson", "--timeout", "0");
pb.environment().put("VOXLINK_HOME", getFilesDir().getAbsolutePath());
pb.environment().put("VOXLINK_EXT_ROOT", Environment.getExternalStorageDirectory().getAbsolutePath());
pb.environment().put("VOXLINK_MODS_DIR", myMinecraftDir + "/mods");  // 可选：直接指定
pb.redirectErrorStream(true);
Process p = pb.start();
```

拿地址给 MC：读 `conn:state` 事件里的 `address`（`127.0.0.1:<随机端口>`），
把它塞进启动器自己的"服务器地址"字段即可，**不用等打洞完成才读，事件会持续推送**。

## 二、环境变量

| 变量 | 含义 | 缺省行为 |
|---|---|---|
| `VOXLINK_HOME` | 设置/日志/工单/ModSync 配置根目录 | 桌面沿用 `os.UserConfigDir()`；**安卓必须传**（系统不给该 API） |
| `VOXLINK_EXT_ROOT` | 公共存储根（目录浏览与实例候选的边界） | 空=不启用公共存储探测 |
| `VOXLINK_MODS_DIR` | 直接指定 mods 目录（跳过探测） | 按启动器惯例目录依次探测 |

## 三、权限与路径注意

- **`/proc/net` 按 UID 隔离**：`net ports`（自动探测 MC 端口）在安卓上返回
  `DETECT_FAILED`，这是设计行为。启动器应当自己知道本地端口（FCL"对局域网开放"会给端口），
  `--port` 直接传。
- 自更新在安卓上不生效（`CheckUpdate` 只返回提示文字），升级由启动器/应用商店负责。
- 若游戏目录在 `Android/data` 下且**不是**启动器自己的 UID（例如用户用别的文件管理器），
  引擎读不到——此时 UI 会提示把游戏目录改到公共存储，或改用 `VOXLINK_MODS_DIR` 显式指定。
- 二进制必须是 **PIE**（本产物已是 `ELF ... pie executable, interpreter /system/bin/linker64`），
  `chmod +x` 后可直接执行；不要在外部存储目录里执行（Android 10+ 禁止）。

## 四、APK 与 CLI 的关系

APK 是本仓库官方壳（WebView + 前台服务），它自己也 exec 同一个 `libvoxlink.so`。
启动器**不需要**依赖 APK 安装：把二进制内置进自己的包里即可，两者互不冲突
（同一台设备可同时装，各自独立的 UID 与房间）。

## 五、自检清单

```bash
# 二进制架构与可执行性
file VoxLink-CLI-android-arm64-v1.0.3       # → ELF 64-bit LSB pie executable, ARM aarch64

# 与本机 APK 内的引擎是否同一份
sha256sum VoxLink-CLI-android-arm64-v1.0.3
unzip -p VoxLink-App-android-v1.0.3.apk lib/arm64-v8a/libvoxlink.so | sha256sum
```

## 六、游戏内悬浮窗（APK 独有）

玩家在 MC（FCL / Pojav 等全屏界面）里时，**不需要切出游戏**就能操作房间：

| 形态 | 行为 |
|---|---|
| 应用在前台 | 悬浮窗**不显示**（避免盖住自己的界面） |
| 切出应用（进 MC） | 浮出贴边小球（官方 logo，右上角状态点：灰=未连接/绿=已连通/黄=连接中/红=失败） |
| 点小球 | 展开面板：**建房** / **加房** 直接就地发起；已在房里则显示房号 + `127.0.0.1:端口`（点按复制）+ 离开房间 |
| 拖动小球 | 可拖到任意位置，松手自动吸附最近边缘 |
| 收起 | 面板右上角「收起」或再点面板外区域 |

权限与行为：

- 需要 **`SYSTEM_ALERT_WINDOW`（显示在其他应用上层）**，在应用内「设置 → 游戏内悬浮窗 → 去授权」跳系统设置授予。
- 悬浮窗是独立的前台服务（`specialUse` 类型），与引擎服务分开；关掉悬浮窗不影响房间连接。
- 面板输入时会让窗口临时可聚焦以弹出输入法，收表单后立即交还焦点——**不会抢 MC 的按键**。
- 空白区域一律不消费触摸（面板外的 MC 操作照常可用）。

启动器若想自己做类似 UI，可以直接复用 `/api/GetSessionState`、`/api/GetConnState`、
`/api/CreateRoom`、`/api/JoinRoom`、`/api/LeaveRoom` 这几条（信封与桌面绑定面一致）。
`conn:state` 是推送事件，需要快照时用 `GetConnState`（返回最近一次的 phase/status/address）。
