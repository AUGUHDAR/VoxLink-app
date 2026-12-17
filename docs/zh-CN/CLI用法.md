# CLI 用法

## 命令格式

```
VoxLink-CLI-<os>-<arch> <命令> [选项]
```

前两个词决定命令（如 `room create`、`lobby list`）。参数支持 `--name value`、`--name=value`、`-name value` 三种写法。未知参数和多余的位置参数返回用法错误（退出码 2）。

布尔参数使用 `--flag=true` 或 `--flag=false`，也接受 `1/0/t/f/TRUE/FALSE/True/False`。单独写 `--flag` 等价于 `true`，且不会读取下一个词；`--relay-enabled false` 会把 `false` 当作多余位置参数，应写作 `--relay-enabled=false`。

全局参数可以出现在命令词之后的任意位置。

## 全局参数

| 参数 | 取值 | 说明 |
|---|---|---|
| `--events` | `none` \| `ndjson` | `ndjson` 在 stdout 输出事件，并使进程驻留 |
| `--timeout` | 时长 | 支持 `90s`、`5m`、`500ms`、`1h`；`0` 或不写表示不限。纯数字按秒计算，允许小数 |
| `--json` | JSON 对象 | 基础参数载荷；显式参数覆盖同名字段。必须是 JSON 对象 |

## 版本与命令描述

`--version` / `version` 输出结果信封，`data` 包含以下字段：

```json
{
  "version": "1.0.3",
  "protocolVersion": 7,
  "capabilities": ["relay","ice_restart","continuous_retry","punchAuthV1","overlayAuthV1","stdTurnV1","relayMuxV1"],
  "build": "cli",
  "os": "windows",
  "arch": "amd64"
}
```

`os` 和 `arch` 使用平台通用名称（`windows`、`linux`、`darwin`；`amd64`、`arm64`、`386`、`arm`）。`capabilities` 是基础能力表；启用 ModSync 时会追加 `modSyncV1`。

`describe --json` 输出完整的机器可读描述：

```json
{
  "ok": true,
  "data": {
    "version": "1.0.3",
    "protocolVersion": 7,
    "capabilities": ["..."],
    "build": "cli",
    "os": "windows",
    "arch": "amd64",
    "envelope": "{ok,data} / {ok:false,error,code,message}",
    "exitCodes": {"0": "ok", "1": "business failure", "2": "usage error"},
    "globalFlags": [
      {"name": "--events", "kind": "string", "help": "none|ndjson，长任务事件流"},
      {"name": "--timeout", "kind": "duration", "help": "驻留上限，如 90s；0=不限"},
      {"name": "--json", "kind": "string", "help": "直接给参数 JSON 对象"}
    ],
    "events": [{"event": "session:state", "fields": ["state", "room"]}],
    "knownDefects": [{"command": "modsync settings save", "kind": "unreachable", "detail": "..."}],
    "commands": [
      {
        "command": "room create",
        "summary": "创建房间并开启会话",
        "params": [
          {"name": "--port", "field": "hostPort", "kind": "int", "default": 25565, "help": "本地游戏端口"}
        ]
      }
    ]
  }
}
```

`params[].kind` 为 `string`、`int`、`bool` 或 `strings`（命令行用逗号分隔，JSON 中为字符串数组）。`field` 是对应的 `--json` 字段名。`default` 为 `null` 表示没有默认值。

`describe --json` 的 `events` 数组只包含 `session:state`、`conn:state`、`signal`、`net:log` 四项；CLI 还会输出其他事件，见 [事件](事件.md)。

`--help`、`-h`、`help` 以及不带参数运行输出纯文本帮助信息，不是 JSON。

## 输出格式

stdout 只包含 JSON 行。结果信封格式：

```json
{"ok":true,"data":{...}}
{"ok":false,"code":"ROOM_NOT_FOUND","error":"ROOM_NOT_FOUND","message":"找不到房间"}
```

- JSON 对象的键按字典序输出；字符串中的 `<`、`>`、`&` 会转义为 `\u003c`、`\u003e`、`\u0026`。输出为标准 JSON。
- 带 `--events ndjson` 时，事件行与结果信封交错输出。结果信封含 `ok`，事件行含 `event`。
- 结果信封不一定出现在第一行或最后一行。
- stderr 可能包含诊断文本，不是 JSON。需要持续读取 stdout 和 stderr，避免管道写满导致进程阻塞。

## 退出码

| 退出码 | 含义 |
|---|---|
| `0` | 结果信封 `ok:true` |
| `1` | 命令返回 `ok:false`（本地业务错误或服务端错误） |
| `2` | 用法错误：命令不存在、参数不存在、参数缺失或非法、`--json` 非法、`--timeout` 非法、整数/布尔格式错误 |

参数解析失败同样输出 JSON 信封：`code` 为 `USAGE`（参数、命令、超时错误）或 `INVALID_PARAMS`（`--json` 内容非法）。

## 超时与信号

- 不带 `--events ndjson`：命令执行完毕后进程退出。
- 带 `--events ndjson`：结果信封输出后进程继续运行，直到收到 SIGINT/SIGTERM 或 `--timeout` 到期。此时如果存在房间会话，进程请求 `/room/leave`，写入退出日志，然后以结果信封对应的退出码退出。
- `room create` 和 `room join` 返回结果后继续输出事件。`modsync download` 和 `room join --modsync apply` 在下载完成或超时前阻塞；带 `--events ndjson` 时运行期间输出进度事件。

## 进程内状态

以下状态仅存在于当前进程内存，其他进程中的同名命令看到的是空状态：

| 命令 | 在其他进程中的结果 |
|---|---|
| `room status` | `{"state":"idle","room":null}` |
| `room leave` | `{"left":false}` |
| `room update` | `NO_SESSION` |
| `modsync state` | `{"running":false,"abort":false}`（无 `last`） |
| `modsync wait` | 立即返回 `{"download":null}` |
| `modsync cancel` | 返回 `{"cancelling":true}`，不影响其他进程的下载 |
| `modsync note` | `{"note":null}` |

`room create`、`room join` 建立的会话同样只属于当前进程。进程退出后，该会话不可被其他进程查询或控制；结束会话的方式是向该进程发送 SIGINT/Ctrl+C。

## 环境变量

| 变量 | 作用 |
|---|---|
| `VOXLINK_HOME` | 覆盖数据目录。设置、工单、日志、ModSync 文件保存在此目录 |
| `VOXLINK_CLIENT_TYPE` | 日志上报中的客户端类型，未设置时 CLI 设为 `cli` |
| `VOXLINK_MODS_DIR` | 未配置实例时 ModSync 使用的 mods 目录 |
| `VOXLINK_EXT_ROOT` | ModSync 发现实例时使用的外部存储根目录 |

`VOXLINK_HOME` 默认值：`%APPDATA%\VoxLinkApp`（Windows）、`~/Library/Application Support/VoxLinkApp`（macOS）、`~/.config/VoxLinkApp`（Linux）；无配置目录时使用 `~/VoxLinkApp`，再退到 `.`。

## 兼容性说明

`describe --json` 的 `knownDefects` 列出以下已知行为：

- `modsync settings save` 无法调用：命令匹配到 `modsync settings` 后，`save` 被视为多余位置参数（退出码 2）。读取设置使用 `modsync settings`。
- `describe` 和 `--version` 忽略其后的多余参数。

未知的 JSON 字段和事件名会被忽略。新增字段或事件不改变 `protocolVersion`；现有行为发生不兼容变化时才会提升。