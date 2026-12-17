# CLI 用法

发布包命名是 `VoxLink-CLI-<os>-<arch>`（Windows 带 `.exe`，旁边有对应的 zip）。本地构建产物叫 `voxlink`。各平台用法一致。

## 全局参数

| 参数 | 取值 | 说明 |
|---|---|---|
| `--events` | `none` \| `ndjson` | `ndjson` 会让进程驻留，并在 stdout 持续推事件 |
| `--timeout` | 时长 | 支持 `90s`、`5m`、`500ms`、`1h`；`0` 表示不限（默认） |
| `--json` | JSON 对象 | 用 `describe --json` 里的字段名直接给基础参数，显式参数会覆盖同名字段 |

参数支持 `--name value`、`--name=value`、`-name value`。布尔参数用 `--flag=true` 或 `--flag=false`；裸写布尔参数视为 true，后面紧跟的词会被当成位置参数。

## 版本和接口约定

`--version` / `version` 返回信封，`data` 含 `version`、`protocolVersion`、`capabilities`、`build`（`cli`）、`os`、`arch`（沿用 Go 命名，如 `windows`、`linux`、`darwin`、`amd64`、`arm64`）。`--help` 是给人看的文本，不要解析它。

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

每次调用输出一个结果信封；开了 `--events ndjson` 后还会混着事件行。JSON 键按字典序排列并做 Go 风格的 HTML 转义，但仍是普通 JSON。

```json
{"ok":true,"data":{...}}
{"ok":false,"code":"ROOM_NOT_FOUND","error":"ROOM_NOT_FOUND","message":"..."}
```

逐行解析 stdout。结果信封看 `ok`，事件看 `event`。不要假设信封一定在第一行，也不要往 stdout 写额外内容。

| 退出码 | 含义 |
|---|---|
| `0` | 结果信封 `ok:true` |
| `1` | 命令执行了但失败：信封 `ok:false`（业务或服务端错误） |
| `2` | 用法/参数错误：命令不存在、参数不合法、`--json` 不是对象、超时格式错、参数类型错 |

参数解析阶段失败也会输出一行 JSON 信封，`code` 是 `USAGE` 或 `INVALID_PARAMS`。

## 会话生命周期

会话只存在当前 CLI 进程的内存里。一次性命令打印一行就退出，不能靠它把房间挂着。启动器要持续联机，必须保留一个带 `--events ndjson --timeout 0` 的长驻子进程，用户离开时再停掉它。

收到 Ctrl+C/SIGINT（或 `--timeout` 到点）时，进程会关闭会话并请求 `/room/leave`。被其他方式强杀的话，房间会等心跳 TTL（约 5 分钟）过期。`room leave` 只对同一进程里的会话有效，另起一个进程没法让长驻子进程退房。

## clientTag 规则

`room create --client-tag` 只影响当前房间；`settings save --client-tag` 写入持久默认值。最长 10 个字（中文一个字算一个）。允许 ASCII 字母、数字、`_`、`-`、中文字符和单个空格；会去掉首尾空白、合并连续空格，ASCII 字母转小写。不合法返回 `INVALID_PARAMS`。

## 兼容性备注

`describe --json` 里有 `knownDefects` 数组。目前包括：`modsync settings save` 不可达；`describe`/`--version` 忽略多余参数。做自动命令表 UI 时按它过滤。