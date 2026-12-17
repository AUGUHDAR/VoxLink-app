# 安卓接入

## sidecar 二进制

发布资产 `VoxLink-CLI-android-arm64` 和 `VoxLink-CLI-android-armv7a` 是同一个 Rust CLI 交叉编译出的安卓 PIE 可执行文件，不是 JNI 库，不能 `System.loadLibrary`。官方 APK 里用的是 arm64 那份，路径为 `lib/arm64-v8a/libvoxlink.so`。

在自己的启动器里打包：

1. 把文件放到 `app/src/main/jniLibs/<abi>/libvoxlink.so`（文件名必须符合 `lib*.so`）。
2. Gradle 保留 `packaging { jniLibs { useLegacyPackaging = true } }`，Manifest 保留 `android:extractNativeLibs="true"`。少了这两项，系统不会把文件解压到 `nativeLibraryDir` 并给执行权限。
3. 从 `applicationInfo.nativeLibraryDir` 启动：

```java
ProcessBuilder pb = new ProcessBuilder(
    new File(getApplicationInfo().nativeLibraryDir, "libvoxlink.so").getAbsolutePath(),
    "room", "join", "--code", "ABC234", "--events", "ndjson", "--timeout", "0");
pb.environment().put("VOXLINK_HOME", getFilesDir().getAbsolutePath());
pb.environment().put("VOXLINK_EXT_ROOT", Environment.getExternalStorageDirectory().getAbsolutePath());
pb.environment().put("VOXLINK_MODS_DIR", myMinecraftDir + "/mods"); // 可选
pb.redirectErrorStream(true);
Process process = pb.start();
```

要持续读取进程 stdout（stderr 合并或在另一个线程里消费）；管道写满会把引擎阻塞。输出格式、命令、信封、事件和桌面 CLI 完全一样，见 [CLI 参考](cli.md) 和 [事件参考](events.md)。建房用 `room create --name ... --port <游戏端口> ... --events ndjson --timeout 0`，把 `data.code` 显示给用户；加房用 `room join --code ...`。

### 环境变量

| 变量 | 用途 |
|---|---|
| `VOXLINK_HOME` | 数据目录：`settings.json`、工单、日志、ModSync 缓存。设成你应用的 `filesDir`；不设会用共享的默认位置。 |
| `VOXLINK_EXT_ROOT` | 允许目录浏览和实例探测的根目录，通常是 `Environment.getExternalStorageDirectory()`；留空则不探测外部存储。 |
| `VOXLINK_MODS_DIR` | 直接指定 mods 目录。 |
| `VOXLINK_CLIENT_TYPE` | 日志上报里带的客户端类型；CLI 默认是 `cli`，可以改成你自己的启动器名。 |

引擎是启动器的子进程，以启动器的 UID 运行，所以读自己的 `Android/data/<包名>` 不需要存储权限，但读不到别的应用包名下的 `Android/data`。公共存储通过 `VOXLINK_EXT_ROOT` 访问。

### 安卓限制

- `/proc/net` 按 UID 隔离，`net ports` 会返回 `DETECT_FAILED`；手机上建房需要让用户手填游戏端口（FCL 开世界局域网时会显示）。
- 官方 APK 要求 Android 8.0+，目前只有 `arm64-v8a`；32 位启动器可以用 armv7a 的 CLI 文件。
- 安卓上不支持应用内自更新（`ApplyUpdate` / `StartUpdateDownload`），`CheckUpdate` 只返回提示文案。
- 引擎进程如果不是收到 SIGINT 正常退出，而是被直接杀掉，房间会等服务端心跳 TTL（约 5 分钟）过期。在房间里时保持子进程存活。

## 本地 HTTP 与 WebSocket API（`ui serve`）

启动方式：

```
libvoxlink.so ui serve --portfile /path/to/voxlink.port
```

参数：`--port`（默认 `0`，随机回环端口）、`--token`（默认随机 32 位十六进制）、`--portfile`（绑定成功后原子写入 `{"port":12345,"token":"..."}`）。只监听 `127.0.0.1`。就绪地址打到 stderr：

```
VoxLink UI 已就绪: http://127.0.0.1:12345/?token=<token>
```

stdout 仍然是命令信封/事件。用 Ctrl+C/SIGINT 停止，退出前返回 `{"ok":true,"data":{"stopped":true}}`。

### 鉴权

所有 `/api/*` 和 `/ws` 请求都要带令牌：查询参数 `?token=...` 或请求头 `X-VoxLink-Token: <token>`。缺失或错误返回 HTTP 401：

```json
{"ok":false,"error":"UNAUTHORIZED","code":"UNAUTHORIZED","message":"缺少或错误的访问令牌"}
```

`/` 和静态文件本身不需要令牌（内嵌移动端页面会从 `?token=` 读取并保存）。不要把服务暴露到回环之外。

### 接口

- `POST /api/{method}`：body 是该方法参数。大多数方法收 JSON 对象；字符串/数组方法的规则见下。响应始终是 JSON 信封（除非传输/鉴权错误，一般 HTTP 200）。未知方法返回 `NO_SUCH_METHOD`。
- `GET /api/lang?token=...&code=<代码>`：返回解析后的语言包 `{ok:true,data:{code,strings}}`。
- `POST /api/upload?token=...`：multipart，字段名 `file`，最大 200 MB。保存到 `<VOXLINK_HOME>/attachments`，返回 `{ok:true,data:{path,name}}`，用于工单附件。
- `GET /ws?token=...`：WebSocket，服务端推 `{event,data,ts}` 文本帧，忽略客户端发来的内容（关闭帧断开）。
- `GET /`：内嵌的 `frontend-mobile/dist` 静态文件。

### 方法列表

| 分组 | 方法 |
|---|---|
| 设置 / 语言 | `GetSettings`、`SaveSettings`、`GetLangPack` |
| 大厅 / 房间信息 | `GetCategories`、`ListRooms`、`RoomInfo`、`RelayStatus`、`RelayList`、`GetStun`、`DetectMcPorts`、`GetRoomMods` |
| 会话 | `GetSessionState`、`GetConnState`、`CreateRoom`、`JoinRoom`、`LeaveRoom`、`SendRoomUpdate` |
| 工单 / 反馈 / 日志 | `TicketList`、`TicketPoll`、`TicketSubmit`、`TicketDetail`、`TicketReply`、`TicketRetract`、`TicketViewed`、`TicketDelete`、`FeedbackSubmit`、`LogUploadStatus`、`LogUploadSetEnabled` |
| ModSync | `GetModSyncSettings`、`SaveModSyncSettings`、`InferInstanceFromDir`、`ModSyncGate`、`ModSyncBypass`、`ModSyncClearGate`、`ModSyncMarkSkipped`、`ModSyncTakePendingNote`、`ModSyncDownload`、`ModSyncCancelDownload`、`ModSyncDownloadState`、`ModSyncHostStatus`、`ModSyncRebuild` |
| 更新 | `CheckUpdate`、`GetUpdateState`、`StartUpdateDownload`、`ApplyUpdate`、`AutoUpdateOnBoot`、`RememberUpdateChoice` |
| 文件 | `FsList` |

几个重点方法：

- **body 形式**：对象方法发 JSON 对象。单字符串方法（`RoomInfo`、`ModSyncBypass`、`ModSyncClearGate`、`FsList` 的 path、`RememberUpdateChoice`）在支持的地方可以发 JSON 字符串、原始文本或 `{"code":"..."}` / `{"path":"..."}`。多参数方法如 `RememberUpdateChoice` 接受 `["later","1.0.4"]`、`{"choice":"later","version":"1.0.4"}` 或 `"later"`。
- `GetSessionState` 返回 `{state, room}`；`GetConnState` 返回当前的 `conn:state` 对象。
- `CreateRoom`：JSON 用 camelCase 请求字段：`name`（必填）、`hostPort`（必填，本地正在监听的 TCP 端口），可选 `password`、`category`、`visible`、`loader`、`gameVersion`、`clientTag`、`maxPlayers`、`authType`、`protocolVersion`、`peerPort`。返回 `{code, hostToken, name, hostIp, hostPort, expiresIn}`。
- `JoinRoom`：JSON `{code, password?, gameVersion?}`。和 CLI 的 `room join --modsync` 不同，HTTP 的 `JoinRoom` 不会跑 ModSync 门控；需要门控先调 `ModSyncGate`，或者直接用 CLI。返回 `{clientToken, clientId, room}`。
- `LeaveRoom`：不用 body，返回 `{left: bool}`。
- `SendRoomUpdate`：body `{name?, category?, visible?, password?}`（空密码表示清除）。
- `ListRooms`：`{page, size, category, loader, source?, search}`；`source` 只接受 `voxlink` 或 `happylink`。返回 `{rooms,total}`。
- `GetSettings` / `SaveSettings`：字段与 CLI `settings get/save` 相同；`SaveSettings` 收对象补丁，返回保存后的视图。
- `FsList`：body `{"path":"..."}` 或纯路径。允许的根目录是 `VOXLINK_EXT_ROOT`、`VOXLINK_HOME` 和用户主目录。空路径返回 `{path:"", parent:"", roots, entries:[]}`；目录项为 `{name,path,isDir,size?}`，目录排前面。
- ModSync：`ModSyncGate` 收 `{code, scope?}`；`ModSyncBypass` / `ModSyncClearGate` 收 `{code}` 或字符串；`ModSyncMarkSkipped` 收 key 的 JSON 数组；`ModSyncDownload` 收 `{entries:[...]}`；其余语义对应 CLI 的 `modsync` 结果。
- `AutoUpdateOnBoot` / `RememberUpdateChoice`：开机检查返回 `{prompt, version, info}`；`RememberUpdateChoice` 把 `updatePromptAt` 存成 `later` 或 `skip:<版本>`。
- 网页前端还会用 `SelectDirectory`、`SelectModsDir`、`TicketPickFiles` 和 `OpenInBrowser`，这些是前端自己的 shim（文件选择器 / `window.open`），不是本地服务的方法。

### 做自己的安卓界面 / 悬浮窗

自己的界面同样用子进程跑 `ui serve`（同一个 UID），从 portfile 或 stderr 的就绪行拿端口和 token，然后调回环 API。要做游戏内悬浮窗，需要你自己的前台服务和 `SYSTEM_ALERT_WINDOW` 权限；官方悬浮窗只是调 `GetSessionState`、`CreateRoom`、`JoinRoom`、`LeaveRoom` 并监听 `/ws`。本地 API 只存在于你应用进程所在命名空间的 `127.0.0.1` 上。