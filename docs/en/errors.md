# Errors and troubleshooting

## Error format

A failed command prints one envelope on stdout and exits with code `1` or `2`:

```json
{"ok":false,"error":"ROOM_NOT_FOUND","code":"ROOM_NOT_FOUND","message":"找不到房间"}
```

`error` and `code` are the same string. `code` is a stable identifier; `message` is display text. Server error codes are passed through unchanged; unknown codes are handled as a generic failure.

Runtime diagnostics are emitted as `net:log` events and appended to `<VOXLINK_HOME>/logs/`.

## Exit codes

| Exit code | Meaning |
|---|---|
| `0` | Result envelope has `ok:true` |
| `1` | Command returned `ok:false` (business failure or server error) |
| `2` | Usage error: unknown command or flag, missing value, invalid `--json`, invalid integer/boolean/`--timeout` |

Usage errors also print an envelope: an invalid `--json` payload gives `code:"INVALID_PARAMS"`; command, flag or timeout errors give `code:"USAGE"`.

## Local error codes

| Code | Meaning / cause |
|---|---|
| `INVALID_PARAMS` | Missing or wrong parameter; `--json` not a JSON object; clientTag over 10 characters; empty room name; invalid room code; create port outside 1024–65535; invalid `modsync` mode |
| `USAGE` | Unknown command or CLI argument syntax error |
| `PORT_NOT_LISTENING` | The `room create` port has no TCP listener on `127.0.0.1` |
| `SESSION_ACTIVE` | This process already has a room session |
| `ROOM_NOT_FOUND` | Room code does not exist or has expired |
| `NO_SESSION` | The command needs a session in this process, e.g. `room update` outside a host session |
| `NETWORK` / `NETWORK_ERROR` | Request or signaling failed. `room join` retries automatically; other commands return immediately |
| `BIND_FAILED` | Local tunnel port could not be bound |
| `BRIDGE_ERROR` | Local tunnel bridge failed |
| `IO` | File read or write failed (permissions, disk, path) |
| `NO_BACKEND` / `NOT_IMPLEMENTED` | Feature not available on this platform |
| `DETECT_FAILED` | `net ports` could not inspect local listening ports |
| `INTERNAL` | Unexpected internal error |

## ModSync error codes

| Code | Meaning |
|---|---|
| `MODSYNC_CHOOSE` | Appears as the `reason` with `joined:false` when the gate needs a decision; not an error envelope |
| `NOTHING_DOWNLOADABLE` | `room join --modsync apply` found no auto-installable entries |
| `MODSYNC_DOWNLOAD_NOT_DONE` | Appears as the `reason` with `joined:false` when the download outcome is not `done` |
| `DOWNLOAD_TIMEOUT` | Wait limit exceeded; download cancelled |
| `BUSY` | A ModSync download is already running |
| `NOT_CONFIGURED` | No Mods directory configured (`modsync rebuild`, downloads) |
| `CANCELLED` | Operation superseded or cancelled |

## Server pass-through codes

Common codes from lobby, room and ticket endpoints: `ROOM_NOT_FOUND`, `ROOM_EXPIRED`, `ROOM_CLOSED`, `ROOM_EVICTED`, `INVALID_TOKEN`, `BUSY`, `QUEUED`, `SERVER_BUSY`, `RATE_LIMITED`, `CANCELLED`, `TICKET_FORBIDDEN`, `TICKET_NOT_FOUND`, `BAD_RESPONSE`. On room join, `QUEUED`, `SERVER_BUSY` and `RATE_LIMITED` are retried automatically and progress is reported via `net:log`.

## Common problems

### `INVALID_PARAMS`

Check parameter names against `describe --json`. Frequent causes:

- `--json` is not a JSON object string. Required form: `'{"source":"voxlink"}'`; arrays and double-encoded strings are rejected.
- A boolean is written as `--relay-enabled false`. The accepted form is `--relay-enabled=false`.
- Field names differ: `--port` maps to `hostPort`, `--game-version` to `gameVersion`, `--public` to `visible`, `ticket submit --text` to `description`.

### Room disappears or the joiner disconnects immediately

`room create` / `room join` was run without `--events ndjson`, or its stdout/stderr was closed. The session lives in that process's memory and ends when the process exits. Run with `--events ndjson --timeout 0`, read stdout continuously, and drain stderr. A process killed by `taskkill`/SIGKILL leaves the room on the server until the heartbeat TTL expires (about 5 minutes).

Another CLI process cannot operate that session: `room leave` returns `left:false`, `room status` returns `idle`. Ending the session requires SIGINT/Ctrl+C to the original process.

### Stuck at `p2p`, or no events arrive

- If stdout is not read, the pipe fills and the child blocks; stderr must also be drained.
- `conn:state` with `failed` means the current attempt failed; `prelay`/`turn` relay attempts may follow. `net:log` lines such as `stun_probe_done nat=...` and retry messages show NAT type and retry activity.
- Collect logs from both host and joiner sides for further diagnosis.

### `room create` returns `PORT_NOT_LISTENING`

The Minecraft server is not running or LAN is not open, or the port is wrong. Ports below 1024 return `INVALID_PARAMS`. When port discovery is blocked, `net ports` returns `DETECT_FAILED`; the port must be provided manually.

### `room join --modsync apply` returns `NOTHING_DOWNLOADABLE`

The gate found issues, but all entries are incompatible or not found, so none can be installed automatically. Use `--modsync skip` or resolve the mods manually.

### `modsync download` / `modsync wait` returns `DOWNLOAD_TIMEOUT`

The wait exceeded `--downloadTimeoutSec` or `--timeout-sec` (default 900 seconds) and the download was cancelled. Retry with a larger limit.

### `modsync settings save` exits with code 2

Command lookup matches `modsync settings` and treats `save` as an extra positional argument. Read settings with `modsync settings`.

### A one-shot command does not exit after printing its result

The command included `--events ndjson`. That flag keeps every command alive after its result until SIGINT or `--timeout`.

### Information for problem reports

The exact command, network type on both sides (home broadband, campus network, phone hotspot, etc.), CLI stdout/stderr, `<VOXLINK_HOME>/logs/`, and `net:log` lines before and after the failure. Setting `VOXLINK_CLIENT_TYPE` records the client type in logs.