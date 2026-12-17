# CLI 用法

## 进程模型

每次调用 CLI 只跑一条命令、输出一个结果信封，进程启动时内存里是空的。会话和进行中的下载只属于启动它的那个进程。

设计启动器时必须记住：

- `room create` / `room join` 必须带 `--events ndjson --timeout 0` 并保持运行。这个进程退出，房间和隧道就没了。
- `room status`、`room leave`、`modsync state`、`modsync wait`、`modsync cancel`、`modsync note` 都只作用于当前进程。在另一个进程里调用看到的是空会话：`room status` 返回 `{"state":"idle","room":null}`，`room leave` 返回 `{"left":false}`，管不到长驻会话进程。
- 退房要给会话子进程发 SIGINT/Ctrl+C，它会请求 `/room/leave`、发一条 `session:state` `idle` 再退出。`taskkill`/SIGKILL 不会走清理，房间要等心跳 TTL（约 5 分钟）才消失。
- 长驻子进程的 stdout 是会话事件的唯一通道。事件不回放，进程一启动就要开始读 stdout；流断了只能停掉子进程重新建房/加房。
- 持久状态通过文件共享：设置（`settings.json`）、本地工单（`tickets.json`）、日志（`logs/`）、ModSync 设置。这些用一次性命令没问题。
- 任何命令加了 `--events ndjson`，输出结果后都会继续驻留，等 SIGINT 或 `--timeout`。只给 `room create`、`room join` 或者需要看进度的 `modsync download` 加（处理完结果自己停掉进程）。

## 全局参数

| 参数 | 取值 | 说明 |
|---|---|---|
| `--events` | `none` \| `ndjson` | `ndjson` 推事件并让进程驻留到信号或超时 |
| `--timeout` | 时长 | 支持 `90s`、`5m`、`500ms`、`1h`；`0` 或不写表示不限。纯数字按秒算，可以有小数 |
| `--json` | JSON 对象字符串 | 基础参数载荷，显式参数会覆盖同名字段。必须是 JSON 对象 |

参数写法：`--name value`、`--name=value`、`-name value`。未知参数和多余的位置参数都是用法错误（退出码 2）。布尔参数用 `--flag=true` / `--flag=false`（也接受 `1/0/t/f/TRUE/FALSE/True/False`）；裸写 `--flag` 等于 true，而且**不会**吞掉下一个词，所以 `--relay-enabled false` 会被当成多余位置参数报错，要写 `--relay-enabled=false`。

全局参数可以放在命令词之后的任意位置。前两个词决定命令（`room create`、`lobby list` 等）。只收单个字符串的命令也能通过 `--json` 或对应参数传。

## 版本和接口约定

`--version` / `version` 输出信封，`data` 正好六个字段：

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

`os` 和 `arch` 用 Go 命名（`windows`、`linux`、`darwin`；`amd64`、`arm64`、`386`、`arm`）。`capabilities` 是基础能力表，跑 ModSync 时可能追加 `modSyncV1`。

`describe --json` 输出完整的机器可读约定：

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

`params[].kind` 是 `string`、`int`、`bool`、`strings`（CLI 用逗号分隔，线上是 JSON 数组）。`field` 是 `--json` 里对应的字段名。`default` 为 `null` 表示没有默认值。

`describe --json` 的 `events` 数组只列了 4 个旧事件（`session:state`、`conn:state`、`signal`、`net:log`），完整事件看 [事件](事件.md)。

`--help`、`-h`、`help` 和不带参数运行输出的是给人看的纯文本，不是 JSON，不要解析。

## 输出格式

stdout 里只有 JSON 行。每条命令输出一个结果信封：

```json
{"ok":true,"data":{...}}
{"ok":false,"code":"ROOM_NOT_FOUND","error":"ROOM_NOT_FOUND","message":"找不到房间"}
```

规则：

- 键按字典序排列，字符串做了 Go 风格的 HTML 转义（`<`、`>`、`&` 变成 `\u003c`、`\u003e`、`\u0026`），但仍是标准 JSON，普通解析器正常解。
- 开了 `--events ndjson` 时事件行和结果行会交错。按有没有 `ok`（结果）或 `event`（事件）区分。
- 不要假设结果在第一行或最后一行。
- stderr 可能有诊断输出；要持续读并消费（或者合并到 stdout 一起读），避免管道堵住，但不要解析它。
- 一直读到 EOF。父进程不读 stdout 会把管道写满，引擎就卡住了。

## 退出码

| 退出码 | 含义 |
|---|---|
| `0` | 结果信封 `ok:true` |
| `1` | 命令执行了但返回 `ok:false`（本地业务错误或服务端错误） |
| `2` | 用法错误：命令不存在、参数不存在、缺值或非法、`--json` 非法、`--timeout` 非法、整数/布尔格式错 |

参数解析失败也会输出 JSON 信封：`code` 为 `USAGE`（参数/命令/超时错误）或 `INVALID_PARAMS`（`--json` 非法）。退出码和信封两个都要看。

## 超时和退出

- 不带 `--events ndjson` 时，命令执行完自己退出（受内部网络超时约束）。
- 带 `--events ndjson` 时，结果信封输出后进程继续运行，直到 SIGINT/SIGTERM 或 `--timeout` 到点。收到信号或超时后会关闭会话（在房里就请求 `/room/leave`）、补发退出日志样本，然后用结果信封对应的退出码退出。
- `room create`、`room join` 一般很快返回，然后持续推事件。`modsync download` 和 `room join --modsync apply` 会阻塞到下载结束或超时；带 `--events ndjson` 时运行期间会输出进度事件。

## 环境变量

| 变量 | 用途 |
|---|---|
| `VOXLINK_HOME` | 覆盖数据目录（默认见下）。设置、工单、日志、ModSync 文件都在这里 |
| `VOXLINK_CLIENT_TYPE` | 日志上报里的客户端类型。CLI 没设就填 `cli`；启动器在拉起 CLI 前设成自己的名字 |
| `VOXLINK_MODS_DIR` | 没有配置实例时，ModSync 使用的 mods 目录 |
| `VOXLINK_EXT_ROOT` | ModSync 扫描/发现实例用的外部存储根目录 |

`VOXLINK_HOME` 默认值：Windows 是 `%APPDATA%\VoxLinkApp`，macOS 是 `~/Library/Application Support/VoxLinkApp`，Linux 是 `~/.config/VoxLinkApp`；取不到配置目录时退到 `~/VoxLinkApp`，再退到 `.`。

## 已知缺陷和兼容备注

`describe --json` 里有 `knownDefects` 数组，目前包括：

- `modsync settings save` 不可达：命令匹配只比较前两个词，`modsync settings` 先命中，`save` 被当成多余位置参数（退出码 2）。读设置请用 `modsync settings`。
- `modsync settings save` 的 `--json` 和全局 `--json` 重名。
- `describe` 和 `--version` 忽略后面的多余参数。

不要依赖没在文档里的命令（`ui serve` 会出现在 `describe` 里，但它是移动壳内部用的本地服务，不属于启动器接入面）。忽略不认识的 JSON 字段和事件名；新增字段/事件不一定提升协议号，现有行为被破坏时才提升 `protocolVersion`。