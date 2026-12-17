# 报错与排查

## 错误出现在哪

- **CLI**：stdout 一行结果信封（`ok:false`，带 `error`、`code`、`message`）；进程退出码 `0` / `1` / `2`。日志追加写在 `<VOXLINK_HOME>/logs/`。
- **HTTP API**：响应体是信封 JSON。鉴权失败是 HTTP 401；`/api/upload` 参数错误是 HTTP 400 + 信封。
- **运行诊断**：`net:log` 事件（`level`、`msg`）。安卓引擎的输出同时写到 logcat，tag 为 `VoxLink`。

```json
{"ok":false,"error":"ROOM_NOT_FOUND","code":"ROOM_NOT_FOUND","message":"找不到房间"}
```

逻辑判断看 `code`，`message` 给用户看。服务端错误码会原样透传，所以把 `code` 当开放字符串集合处理。

## 核心错误码

| 错误码 | 含义 / 常见原因 |
|---|---|
| `INVALID_PARAMS` | 参数缺失/类型不对、JSON 解析失败、clientTag 不合法、房号不合法、建房端口不在 1024–65535 |
| `USAGE` | 命令不存在或 CLI 参数语法错误（退出码 2） |
| `PORT_NOT_LISTENING` | `room create` 的端口在 `127.0.0.1` 上没有服务监听；先开局域网或启动服务端 |
| `SESSION_ACTIVE` | 已经在房里；先退房或停掉当前会话进程 |
| `ROOM_NOT_FOUND` | 房号不存在或已过期 |
| `UNAUTHORIZED` | 本地 HTTP/WS 令牌缺失或错误，或服务端鉴权拒绝 |
| `NO_SESSION` | 当前进程没有房间会话，不能执行该操作 |
| `NETWORK` / `NETWORK_ERROR` | 请求或信令失败，重试或检查网络 |
| `BIND_FAILED` | 本地端口绑定失败 |
| `BRIDGE_ERROR` | 本地端口桥接失败 |
| `IO` | 文件操作失败（权限、路径不在允许范围、磁盘） |
| `NO_BACKEND` / `NOT_IMPLEMENTED` | 当前平台不支持该功能 |
| `INTERNAL` | 本地未预期错误 |

常见透传错误码：`BUSY`、`QUEUED`、`SERVER_BUSY`、`RATE_LIMITED`、`CANCELLED`、`NO_SUCH_METHOD`（HTTP 未知方法）、`MODSYNC_CHOOSE`、`MODSYNC_DOWNLOAD_NOT_DONE`、`NOTHING_DOWNLOADABLE`、`DOWNLOAD_TIMEOUT`。不认识的 code 按通用失败处理并记下原始信封。

## CLI 退出码

| 退出码 | 含义 |
|---|---|
| `0` | 信封 `ok:true` |
| `1` | 命令执行或服务端返回 `ok:false` |
| `2` | 用法错误：命令不存在、参数非法、`--json` 非法、整数/时长格式错 |

## 常见接入问题

**大厅或方法调用报 `INVALID_PARAMS`**
先确认用的是哪个入口。CLI 参数名映射到 `describe --json` 里的 camelCase 字段（`--port` → `hostPort`，`--game-version` → `gameVersion`）；HTTP/WS 要发 camelCase JSON 对象（是 `hostPort`，不是 `port`）。把参数对象再包成 JSON 字符串只有明确支持字符串解包的方法才行。

**房间没了，或者加进去马上就断**
用了不带 `--events ndjson` 的一次性命令。会话只活在当前进程里，保持 `--events ndjson --timeout 0` 运行，用户离开时用 Ctrl+C/SIGINT 停止。被直接杀掉的进程要等心跳 TTL（约 5 分钟）才清房。另开进程执行 `room leave` 关不掉那个长驻会话。

**一直停在 `p2p`，或者收不到事件**
确认加了 `--events ndjson` 且持续读取 stdout，同时消费 stderr；父进程不读会把管道写满，子进程卡住。如果 `conn:state` 到了 `failed`，等自动中继尝试（`prelay`/`turn`）；看 `net:log` 里的 NAT 信息。仍然失败就把房主和房客两边日志都收上来。

**`room create` 报 `PORT_NOT_LISTENING`**
游戏还没监听 `127.0.0.1:<port>`，或者端口填错。安卓上 `/proc/net` 受限，不能自动探测端口，直接让用户填（FCL 会显示局域网端口）。小于 1024 的端口会被直接拒绝。

**HTTP 401 `UNAUTHORIZED`**
每个 `/api/*` 和 `/ws` 请求都要带 `?token=` 或 `X-VoxLink-Token`。`ui serve` 每次重启 token 都会变，重新读 portfile（`{"port","token"}`）或 stderr 就绪行，不要缓存旧 token。

**安卓引擎起不来**
看 `adb logcat -s VoxLink`。`libvoxlink.so` 必须在 `jniLibs/<abi>/`（或其他可执行位置），命名为 `lib*.so` 且确实被解压：保留 `useLegacyPackaging = true` 和 `extractNativeLibs="true"`。确认 `VOXLINK_HOME` 可写、`voxlink.port` 有生成。不要尝试 `System.loadLibrary`。

**安卓启动器读不到游戏文件**
应用只能读自己包名的 `Android/data/<package>`，除非启动器自己用同 UID 起引擎。别的包名的 `Android/data` 读不到。改用公共存储（`VOXLINK_EXT_ROOT`）或把 `VOXLINK_MODS_DIR` 指向可读路径。

**ModSync 挡住加房（`joined:false`，`reason:MODSYNC_CHOOSE`）**
说明必装模组有差异，是正常结果。把 `gate` 各分区显示出来，让用户选 `apply` / `skip` / `off`。`NOTHING_DOWNLOADABLE` 表示缺的模组没法自动安装；`DOWNLOAD_TIMEOUT` 表示等待超时并已取消下载。

**`FsList` 返回 `IO` "目录不存在或不在允许访问的范围内"**
路径必须在 `VOXLINK_EXT_ROOT`、`VOXLINK_HOME` 或用户主目录下。先传空路径拿 `roots`。

**反馈问题时要带什么**
说明接入入口（CLI/安卓/HTTP）、完整命令或方法名、双方网络环境，以及房主和房客两边的日志：桌面/CLI 在 `<VOXLINK_HOME>/logs/`，安卓加 `adb logcat -s VoxLink` 和 CLI 输出。嵌入 CLI 时设置 `VOXLINK_CLIENT_TYPE`，方便从日志里认出你的启动器。