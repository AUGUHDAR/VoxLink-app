# CLI basics

## Command syntax

```
VoxLink-CLI-<os>-<arch> <command> [options]
```

The first two words select the command (`room create`, `lobby list`, ...). Flags accept `--name value`, `--name=value` and `-name value`. Unknown flags and extra positional arguments produce a usage error (exit 2).

Boolean flags use `--flag=true` or `--flag=false` (also `1/0/t/f/TRUE/FALSE/True/False`). A bare `--flag` means `true` and does not consume the next token; `--relay-enabled false` treats `false` as an extra positional argument, while `--relay-enabled=false` sets the value.

Global flags can appear anywhere after the command words.

## Global flags

| Flag | Value | Description |
|---|---|---|
| `--events` | `none` \| `ndjson` | `ndjson` writes events to stdout and keeps the process alive |
| `--timeout` | duration | `90s`, `5m`, `500ms`, `1h`; `0` or omitted means no limit. Plain numbers are seconds; fractions are allowed |
| `--json` | JSON object | Base parameter payload. Explicit flags override fields with the same name. Must be a JSON object |

## Version and command description

`--version` / `version` prints a result envelope whose `data` contains:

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

`os` and `arch` use conventional platform names (`windows`, `linux`, `darwin`; `amd64`, `arm64`, `386`, `arm`). `capabilities` is the base capability list; `modSyncV1` is appended when ModSync is active.

`describe --json` prints the complete machine-readable description:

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

`params[].kind` is `string`, `int`, `bool` or `strings` (comma-separated on the command line, JSON array on the wire). `field` is the matching `--json` field name. `default` is `null` when no default exists.

`describe --json`'s `events` array contains only `session:state`, `conn:state`, `signal` and `net:log`. The CLI emits additional events; see [Events](events.md).

`--help`, `-h`, `help` and running with no arguments print plain-text help, not JSON.

## Output format

stdout contains JSON lines only. Result envelopes:

```json
{"ok":true,"data":{...}}
{"ok":false,"code":"ROOM_NOT_FOUND","error":"ROOM_NOT_FOUND","message":"找不到房间"}
```

- Object keys are emitted in alphabetical order. In strings, `<`, `>`, `&` are escaped as `\u003c`, `\u003e`, `\u0026`. The output is standard JSON.
- With `--events ndjson`, event lines and result envelopes interleave. Result envelopes contain `ok`; event lines contain `event`.
- The result envelope is not necessarily the first or last line.
- stderr can contain diagnostic text that is not JSON. stdout and stderr both need to be read continuously so pipes do not fill and block the process.

## Exit codes

| Exit code | Meaning |
|---|---|
| `0` | Result envelope has `ok:true` |
| `1` | Command returned `ok:false` (local business error or server error) |
| `2` | Usage error: unknown command or flag, missing or invalid value, invalid `--json`, invalid `--timeout`, bad integer/boolean format |

Argument parsing failures also print a JSON envelope: `code` is `USAGE` for command, flag or timeout errors, and `INVALID_PARAMS` for an invalid `--json` payload.

## Timeouts and signals

- Without `--events ndjson`: the process exits when the command finishes.
- With `--events ndjson`: after the result envelope, the process keeps running until SIGINT/SIGTERM or `--timeout`. On exit, an active room session sends `/room/leave`, the exit log is written, and the process exits with the exit code of the result envelope.
- `room create` and `room join` return their result and then emit events. `modsync download` and `room join --modsync apply` block until the download finishes or times out; with `--events ndjson`, progress events are emitted while running.

## Process-local state

The following state exists only in the current process. The same commands in another process observe empty state:

| Command | Result in another process |
|---|---|
| `room status` | `{"state":"idle","room":null}` |
| `room leave` | `{"left":false}` |
| `room update` | `NO_SESSION` |
| `modsync state` | `{"running":false,"abort":false}` (no `last`) |
| `modsync wait` | returns `{"download":null}` immediately |
| `modsync cancel` | returns `{"cancelling":true}`; does not affect another process's download |
| `modsync note` | `{"note":null}` |

A session created by `room create` or `room join` also belongs only to that process. After the process exits, no other process can query or control the session. A session ends when its process receives SIGINT/Ctrl+C.

## Environment variables

| Variable | Purpose |
|---|---|
| `VOXLINK_HOME` | Overrides the data directory for settings, tickets, logs and ModSync files |
| `VOXLINK_CLIENT_TYPE` | Client type sent with log uploads; defaults to `cli` |
| `VOXLINK_MODS_DIR` | Mods directory used by ModSync when no instance is configured |
| `VOXLINK_EXT_ROOT` | External-storage root used by ModSync instance discovery |

`VOXLINK_HOME` defaults: `%APPDATA%\VoxLinkApp` (Windows), `~/Library/Application Support/VoxLinkApp` (macOS), `~/.config/VoxLinkApp` (Linux); falls back to `~/VoxLinkApp`, then `.`.

## Compatibility notes

`describe --json`'s `knownDefects` array lists these known behaviours:

- `modsync settings save` cannot be invoked: command lookup matches `modsync settings` and treats `save` as an extra positional argument (exit 2). Settings are read with `modsync settings`.
- `describe` and `--version` ignore extra arguments.

Unknown JSON fields and event names are ignored. New fields and events do not change `protocolVersion`; it is raised only for incompatible changes to existing behaviour.