# CLI 参考

发布资产命名是 `VoxLink-CLI-<os>-<arch>`（Windows 带 `.exe`，旁边还有对应的 zip）。本地 `cargo build -p voxlink-cli` 产物叫 `voxlink`（Windows 是 `voxlink.exe`）。各平台用法一致。

## 全局参数

| 参数 | 取值 | 说明 |
|---|---|---|
| `--events` | `none` \| `ndjson` | `ndjson` 会让进程驻留，并在 stdout 持续推事件 |
| `--timeout` | 时长 | 支持 `90s`、`5m`、`500ms`、`1h`；`0` 表示不限（默认） |
| `--json` | JSON 对象 | 用 `describe --json` 里的字段名直接给基础参数，显式参数会覆盖同名字段 |

参数支持 `--name value`、`--name=value`、`-name value`。布尔参数推荐 `--flag=true` 或 `--flag=false`；裸写布尔参数视为 true，后面紧跟的词会被当成位置参数。

`--version` / `version` 返回信封，data 含 `version`、`protocolVersion`、`capabilities`、`build`（`cli`）、`os`、`arch`（沿用 Go 命名，如 `windows`、`linux`、`darwin`、`amd64`、`arm64`）。`--help` 是给人看的文本，不要解析它。

`describe --json` 返回机器可读的完整约定：

```json
{
  "ok": true,
  "data": {
    "version": "1.0.3",
    "protocolVersion": 7,
    "capabilities": ["relay", "ice_restart", "..."],
    "envelope": "{ok,data} / {ok:false,error,code,message}",
    "exitCodes": {"0": "ok", "1": "business failure", "2": "usage error"},
    "globalFlags": [...],
    "events": [...],
    "knownDefects": [...],
    "commands": [
      {"command": "room create", "summary": "...", "params": [
        {"name": "--port", "field": "hostPort", "kind": "int", "default": 25565, "help": "..."}
      ]}
    ]
  }
}
```

## 输出和退出码

每次调用输出一个结果信封；开了 `--events ndjson` 后还会混着事件行。JSON 键会按字典序排列，并做 Go 风格的 HTML 转义，但仍是普通 JSON。

```json
{"ok":true,"data":{...}}
{"ok":false,"code":"ROOM_NOT_FOUND","error":"ROOM_NOT_FOUND","message":"..."}
```

逐行解析 stdout。结果信封看 `ok`，事件看 `event`。不要假设结果信封一定在第一行，也不要往 stdout 写额外内容。

| 退出码 | 含义 |
|---|---|
| `0` | 结果信封 `ok:true` |
| `1` | 命令执行了但失败：信封 `ok:false`（业务或服务端错误） |
| `2` | 用法/参数错误：命令不存在、参数不合法、`--json` 不是对象、超时格式错、参数类型错 |

参数解析阶段失败也会输出一行 JSON 信封，`code` 是 `USAGE` 或 `INVALID_PARAMS`。

## 会话生命周期

会话只存在当前 CLI 进程的内存里。一次性命令打印一行就退出，不能靠它把房间挂着。启动器要持续联机，必须保留一个带 `--events ndjson --timeout 0` 的长驻子进程，用户离开时再停掉它。

收到 Ctrl+C/SIGINT（或 `--timeout` 到点）时，进程会关闭会话并请求 `/room/leave`。被其他方式强杀的话，房间会等心跳 TTL（约 5 分钟）过期。`room leave` 只对同一进程里的会话有效，另起一个进程没法让长驻子进程退房。

## 命令表

精确参数看 `describe --json`。下面是命令和关键参数：

### room

| 命令 | 参数 / 行为 |
|---|---|
| `room create` | `--name`（必填），`--port`（默认 `25565`，必须在 `127.0.0.1` 上监听，1024–65535），`--password`，`--category`（`other`），`--loader`（`unknown`），`--game-version`（`unknown`），`--public`（`true`），`--client-tag`（≤10 字）。返回 `code`、`hostToken`、`name`、`hostIp`、`hostPort`、`expiresIn`，并发 `session:state` `hosting`。 |
| `room join` | `--code`（6 位；Happy Link 房是 `HL` + 5 位字母数字），`--password`，`--modsync`（`gate`\|`apply`\|`skip`\|`off`，默认 `gate`），`--downloadTimeoutSec`（默认 `900`）。原始加入结果含 `clientToken`、`clientId`、`room`。门控未通过时返回 `joined:false` 和 `reason`。 |
| `room leave` | 返回 `{left:true}`；当前进程没有会话时返回 `{left:false}`。 |
| `room status` | 返回 `{state,room}`，`state` 为 `idle` / `hosting` / `in_room`。 |
| `room info` | `--code`，查询房间公开信息。 |
| `room update` | `--name`、`--category`、`--public`、`--password`（空串清除密码）。 |
| `room mods` | `--code`，查询房间模组清单。 |

`room join --modsync gate` 需要处理模组时返回 `reason:"MODSYNC_CHOOSE"`，`gate` 里有 `allowed`、`action`、`outcome`、`code`、`scope`、`loader`、`mcVersion`、`downloadable`、`incompatible`、`notfound`、`unresolvable`、`versionDiff`、`skipKeys`、`totalBytes`、`pendingNote`、`noteLevel`（空分区省略）。`--modsync apply` 只下载 `downloadable`，等 `download.outcome == "done"` 后再加入；否则返回 `MODSYNC_DOWNLOAD_NOT_DONE` 或 `DOWNLOAD_TIMEOUT`。

### lobby、settings、relay、net

- `lobby list`：`--page`（1）、`--size`（20）、`--category`、`--loader`、`--search`。返回 `{rooms,total}`。`search` 只对已拉回来的这一页按房间名做本地过滤。
- `lobby categories`：可用分类。
- `settings get`：返回 `serverUrl`、`theme`、`language`、`languages`、`version`、`clientTag`、`relayEnabled`、`autoUPnP`、`autoUpdate`、`logUploadEnabled`。
- `settings save`：支持 `--theme`（`light`\|`dark`）、`--client-tag`、`--relay-enabled`（`true`\|`false`），其他补丁字段用 `--json`。`serverUrl` 不可改；`language` 接受 `auto` 或 `settings get` 里的语言代码。返回保存后的视图。
- `relay status`、`relay list`：中继可用性和节点列表。
- `net stun`：服务端看到的公网地址/NAT 信息。
- `net ports`：本机监听中的游戏端口（系统限制端口探测时可能返回 `DETECT_FAILED`，这时让用户手填）。

### ticket

`ticket list`、`ticket poll`、`ticket submit`（`--text`，`--files` 逗号分隔）、`ticket detail --id`、`ticket reply`（`--id`、`--text`、`--files`）、`ticket retract`（`--id`、`--msg`）、`ticket viewed --id`、`ticket delete --id`。

### modsync

`modsync gate`（`--code`、`--scope` `required|all`）、`modsync download`（`--code`、`--scope`、`--downloadTimeoutSec`）、`modsync state`、`modsync wait --timeout-sec`、`modsync cancel`、`modsync bypass --code`、`modsync clear --code`、`modsync skipped --keys k1,k2`、`modsync note`、`modsync host-status`、`modsync rebuild`、`modsync settings`。

`modsync settings save` 是为了兼容旧命令表保留的，实际上不可达：两词命令匹配会先命中 `modsync settings`，然后 `save` 被当作多余位置参数返回退出码 2。`describe --json` 的 `knownDefects` 里有标注，不要接它。

## 事件（`--events ndjson`）

每个事件是 stdout 的一行 JSON：带 `event`、`ts`（Unix 毫秒），字段直接摊在顶层。事件行和结果信封会交错出现，按行里有 `ok` 还是 `event` 判断。

```json
{"event":"conn:state","address":"127.0.0.1:51234","detail":"","phase":"direct","status":"success","ts":1730000000000}
```

| 事件 | 字段 | 含义 |
|---|---|---|
| `session:state` | `state`, `room` | `state` 为 `idle`、`hosting` 或 `in_room`；`idle` 没有 `room`。建房/加房/退房时发出。 |
| `conn:state` | `phase`, `status`, `address`, `detail`, `nat`?, `progress`? | 连接进度。`phase`：`p2p`、`direct`、`prelay`、`turn`、`fed`；`status`：`trying`、`success`、`failed`、`idle`。`status` 为 `success` 时，把 `address` 作为游戏服务器地址给用户。 |
| `net:log` | `level`, `msg` | 诊断日志（STUN/NAT、重试、断线）。不要拿它当状态机。 |
| `signal` | `type`, `from`, `data`, `timestamp` | 原始信令，界面状态不用管它。 |
| `modsync:progress` | `overallPct`, `done`, `total`, `current` | ModSync 下载进度。 |
| `modsync:download` | `outcome`, `downloaded` | 下载结束，成功为 `outcome == "done"`。 |
| `modsync:resolve` | `resolving` | 解析开始/结束。 |
| `modsync:resolved` | `key`, `title`, `bucket` | 某个模组被归入某个分区。 |
| `log:uploaded` | `scope`, `ok`, `size` | 日志上传结束。 |
| `update:progress` | `progress` | 更新下载进度。 |
| `update:failed` | `error` | 更新下载失败。 |
| `update:ready` | `version` | 更新已下好，可以安装。 |

事件是实时广播（容量 1024，不能回放，也没有序号）。新起进程或重连后先用 `room status` 和第一条 `conn:state` 拿当前状态，不要指望补发历史事件。`describe --json` 的 `events` 数组只列了 4 个旧事件，CLI 实际会转发上面全部事件。不认识的事件名和字段直接忽略。

## 常见错误码

`ok:false` 信封带 `code`（给程序判断）和 `message`（给用户看）。常见 `code`：`INVALID_PARAMS`、`USAGE`、`PORT_NOT_LISTENING`、`SESSION_ACTIVE`、`ROOM_NOT_FOUND`、`NO_SESSION`、`NETWORK`、`BIND_FAILED`、`MODSYNC_DOWNLOAD_NOT_DONE`、`DOWNLOAD_TIMEOUT`。服务端错误码会原样透传。日志在 `<VOXLINK_HOME>/logs/`。

## clientTag 规则

`room create --client-tag` 只影响当前房间；`settings save --client-tag` 写入持久默认值。最长 10 个字（中文一个字算一个）。允许 ASCII 字母、数字、`_`、`-`、中文字符和单个空格；会去掉首尾空白、合并连续空格，ASCII 字母转小写。不合法返回 `INVALID_PARAMS`。

## 兼容性备注

`describe --json` 里有 `knownDefects` 数组。目前包括：`modsync settings save` 不可达且和全局 `--json` 重名；`describe`/`--version` 忽略多余参数。做自动命令表 UI 时按它过滤。