# CLI basics

## Process model

Each CLI invocation runs exactly one command and prints one result envelope. The process starts with a fresh, empty in-memory state. Anything that belongs to a session or an in-flight download lives only in the process that started it.

Consequences you must design around:

- `room create` / `room join` must run with `--events ndjson --timeout 0` and stay alive. When that process exits, the room and tunnel are gone.
- `room status`, `room leave`, `modsync state`, `modsync wait`, `modsync cancel` and `modsync note` only operate on the current process. In a separate process they see an empty session: `room status` returns `{"state":"idle","room":null}` and `room leave` returns `{"left":false}`. They cannot query or stop the long-running session child.
- To leave, stop the session child gracefully with SIGINT/Ctrl+C. It calls `/room/leave` and emits `session:state` `idle` before exiting. `taskkill`/SIGKILL does not allow cleanup; the server removes the room after the heartbeat TTL (~5 minutes).
- The long-running child's stdout is the only stream of session events. Nothing replays events. Start reading stdout immediately when the process starts; if the stream is lost, stop the child and start a new room join/create.
- Persistent state is shared through files: settings (`settings.json`), local ticket list (`tickets.json`), logs (`logs/`), ModSync settings. One-shot commands are fine for these.
- `--events ndjson` makes **any** command stay alive after printing its result, waiting for SIGINT or `--timeout`. Only use it for `room create`, `room join`, or `modsync download` when you want progress events (then stop the process after you handled the result).

## Global flags

| Flag | Value | Notes |
|---|---|---|
| `--events` | `none` \| `ndjson` | `ndjson` streams events and keeps the process alive until signal/timeout |
| `--timeout` | duration | `90s`, `5m`, `500ms`, `1h`; `0` or missing means no limit. Plain numbers are seconds. Fractional values are allowed. |
| `--json` | JSON object string | Base command payload. Explicit flags override fields with the same name. Must be a JSON object. |

Flag syntax: `--name value`, `--name=value`, `-name value`. Unknown flags and extra positional arguments are usage errors (exit 2). Booleans: `--flag=true` / `--flag=false` (also accepts `1/0/t/f/TRUE/FALSE/True/False`); a bare `--flag` means true and does **not** consume the next token, so `--relay-enabled false` is rejected as a stray positional argument — write `--relay-enabled=false`.

Global flags may appear anywhere after the command words. The first two tokens select the command (`room create`, `lobby list`, ...). Commands that take a single string can also receive it via `--json` or the matching flag.

## Version and contract

`--version` / `version` prints an envelope whose `data` has exactly:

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

`os` and `arch` use Go names (`windows`, `linux`, `darwin`; `amd64`, `arm64`, `386`, `arm`). `capabilities` is the base list; ModSync runs may append `modSyncV1`.

`describe --json` prints the full machine-readable contract:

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

`params[].kind` is `string`, `int`, `bool` or `strings` (comma-separated CLI value, JSON array on the wire). `field` is the JSON key used in `--json` payloads. `default` is `null` when omitted.

`describe --json`'s `events` array lists only four legacy events (`session:state`, `conn:state`, `signal`, `net:log`). The full event set is in [Events](events.md).

`--help`, `-h`, `help` and running with no arguments print human-readable usage text (plain text, not JSON). Do not parse it.

## Output format

stdout contains JSON lines only. A successful or failed command prints one envelope:

```json
{"ok":true,"data":{...}}
{"ok":false,"code":"ROOM_NOT_FOUND","error":"ROOM_NOT_FOUND","message":"找不到房间"}
```

Rules:

- Keys are sorted alphabetically and strings use Go-style HTML escaping (`<`, `>`, `&` become `\u003c`, `\u003e`, `\u0026`), but it is standard JSON; any JSON parser decodes it normally.
- Events and the result envelope can interleave when `--events ndjson` is on. Branch on `ok` (result) vs `event` (event).
- Never assume the result is the first or last line.
- stderr may carry diagnostics; read and drain it (or merge it) so the pipe never blocks, but do not parse it.
- Keep reading stdout until EOF. If the parent stops reading, the pipe fills and the engine blocks.

## Exit codes

| Exit code | Meaning |
|---|---|
| `0` | Result envelope has `ok:true` |
| `1` | Command ran and returned `ok:false` (local business error or server error) |
| `2` | Usage error: unknown command, unknown flag, missing/invalid value, bad `--json`, invalid timeout, bad int/bool |

Argument parsing failures also print a JSON envelope: `code` is `USAGE` (flag/command/timeout errors) or `INVALID_PARAMS` (bad `--json` payload). Always read the envelope as well as the exit code.

## Timeouts and shutdown

- Without `--events ndjson`, the command runs and exits on its own (subject to its own internal network timeouts).
- With `--events ndjson`, after the result envelope is printed the process stays alive until SIGINT/SIGTERM or `--timeout` expires. On signal or timeout it closes the session (`/room/leave` for an active room), flushes the exit log sample, and exits with the result envelope's exit code.
- `room create` and `room join` typically return quickly and then stream events. `modsync download` and `room join --modsync apply` may block until the download finishes or times out; progress events are printed while they run if `--events ndjson` is set.

## Environment variables

| Variable | Used for |
|---|---|
| `VOXLINK_HOME` | Overrides the data directory (defaults below). Settings, tickets, logs, ModSync files live here. |
| `VOXLINK_CLIENT_TYPE` | Client type sent with log uploads. The CLI sets it to `cli` if unset. Set it to your launcher name before spawning the CLI. |
| `VOXLINK_MODS_DIR` | Overrides the Mods directory used by ModSync when no configured instance exists. |
| `VOXLINK_EXT_ROOT` | External-storage root used by ModSync instance discovery/scanning. |

Default `VOXLINK_HOME`: `%APPDATA%\VoxLinkApp` on Windows, `~/Library/Application Support/VoxLinkApp` on macOS, `~/.config/VoxLinkApp` on Linux; falls back to `~/VoxLinkApp`, then `.`.

## Known defects and compatibility notes

`describe --json` has a `knownDefects` array. Currently:

- `modsync settings save` is unreachable: the two-word command lookup matches `modsync settings` first and rejects `save` as an extra positional argument (exit 2). Use `modsync settings` to read settings.
- `modsync settings save` also has a `--json` flag collision with the global `--json`.
- `describe` and `--version` ignore any extra arguments.

Do not rely on undocumented commands (`ui serve` appears in `describe` but is an internal mobile-shell server, not part of launcher integration). Ignore unknown JSON fields and unknown event names; new ones may be added without a protocol bump, while `protocolVersion` changes when existing behaviour breaks.