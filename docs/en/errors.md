# Errors and troubleshooting

## Error format

A failed command prints one envelope on stdout and exits with code `1` or `2`:

```json
{"ok":false,"error":"ROOM_NOT_FOUND","code":"ROOM_NOT_FOUND","message":"找不到房间"}
```

`error` and `code` are the same string; branch on `code` and show `message` to the user. Server error codes pass through unchanged, so treat `code` as an open set and fall back to a generic error for unknown values.

Runtime diagnostics are `net:log` events (`level`, `msg`) and the log file under `<VOXLINK_HOME>/logs/`. The CLI appends to logs, it never truncates them.

## Exit codes

| Exit | Meaning |
|---|---|
| `0` | Result envelope has `ok:true` |
| `1` | Command returned `ok:false` (business failure or server error) |
| `2` | Usage error: unknown command, bad flag, missing value, bad `--json`, bad int/bool, invalid `--timeout` |

Usage errors still print an envelope. Bad `--json` content produces `code:"INVALID_PARAMS"` with exit 2; bad flags/commands/timeouts produce `code:"USAGE"` with exit 2.

## Local error codes

| Code | Meaning / typical cause |
|---|---|
| `INVALID_PARAMS` | Missing/wrong parameter; `--json` not a JSON object; bad client tag (>10 chars); empty room name; bad room code; create port outside 1024–65535; bad `modsync` mode |
| `USAGE` | Unknown command or CLI argument syntax error |
| `PORT_NOT_LISTENING` | `room create` port has no TCP listener on `127.0.0.1`; open the world to LAN or start the server first |
| `SESSION_ACTIVE` | This process already hosts or is in a room |
| `ROOM_NOT_FOUND` | Room code does not exist or expired |
| `NO_SESSION` | Operation needs a room in this process (e.g. `room update` while not hosting, or called from a separate process) |
| `NETWORK` / `NETWORK_ERROR` | Request or signaling failed. `room join` retries these automatically; other commands fail |
| `BIND_FAILED` | Local port for the tunnel could not be bound |
| `BRIDGE_ERROR` | Local tunnel bridge failed |
| `IO` | File read/write failed (permissions, disk, settings path) |
| `NO_BACKEND` / `NOT_IMPLEMENTED` | Feature not available on this platform |
| `DETECT_FAILED` | `net ports` could not inspect local listeners; ask the user for the port |
| `INTERNAL` | Unexpected local error; report with logs |

## ModSync error codes

| Code | Meaning |
|---|---|
| `MODSYNC_CHOOSE` | Not an error envelope: appears as `reason` with `joined:false` when gate needs a user decision |
| `NOTHING_DOWNLOADABLE` | `room join --modsync apply` found nothing auto-installable |
| `MODSYNC_DOWNLOAD_NOT_DONE` | `joined:false` reason when apply finished with a non-`done` download outcome |
| `DOWNLOAD_TIMEOUT` | Wait limit reached; download was cancelled |
| `BUSY` | A ModSync download is already running |
| `NOT_CONFIGURED` | Mods directory not configured (`modsync rebuild`, downloads) |
| `CANCELLED` | Operation superseded/cancelled |

## Server pass-through codes

Common ones seen from lobby/room/ticket endpoints: `ROOM_NOT_FOUND`, `ROOM_EXPIRED`, `ROOM_CLOSED`, `ROOM_EVICTED`, `INVALID_TOKEN`, `BUSY`, `QUEUED`, `SERVER_BUSY`, `RATE_LIMITED`, `CANCELLED`, `TICKET_FORBIDDEN`, `TICKET_NOT_FOUND`, `BAD_RESPONSE`. Display `message`; for `QUEUED`/`SERVER_BUSY`/`RATE_LIMITED` on room join, the CLI already retries and reports progress via `net:log`.

## Common problems

**Lobby or command calls return `INVALID_PARAMS`**
Check flags against `describe --json`. `--json` must be a JSON object string (`'{"source":"voxlink"}'`), not an array or escaped JSON string. Boolean flags need `--flag=false` form. The `--port` flag maps to payload field `hostPort`; `--game-version` maps to `gameVersion`; `--public` maps to `visible`; `ticket submit --text` maps to `description`.

**Room disappears or a joiner disconnects immediately**
You ran `room create`/`room join` without `--events ndjson`, or closed its stdin/stdout. The process owns the session: keep it running with `--events ndjson --timeout 0`, read stdout continuously, and drain stderr. Stop it with SIGINT/Ctrl+C when the user leaves. A killed process leaves the room until the server heartbeat TTL (~5 minutes). Do not try to leave/query via a second process: `room leave` there returns `left:false`, `room status` returns `idle`.

**Stuck at `p2p` or no events arrive**
Make sure stdout is read continuously (if the parent stops reading, the pipe fills and the child blocks) and stderr is drained. If `conn:state` reaches `failed`, wait for automatic relay (`prelay`/`turn`); watch `net:log` for `stun_probe_done nat=...` and retry messages. If it keeps failing, collect both host and joiner logs.

**`room join --modsync apply` fails with `NOTHING_DOWNLOADABLE`**
The gate found issues but none are auto-installable (incompatible/notfound only). Show the partition lists and let the user choose `--modsync skip` or fix the mods manually.

**`modsync download` / `modsync wait` returns `DOWNLOAD_TIMEOUT`**
The configured wait (`--downloadTimeoutSec` or `--timeout-sec`, default 900s) expired and the download was cancelled. Increase the limit or retry on a better network.

**`modsync settings save` exits with code 2**
It is unreachable by design (`modsync settings` matches first and `save` becomes an extra positional argument). Read values with `modsync settings`; the setting-changing path is not part of this CLI surface.

**`PORT_NOT_LISTENING` on `room create`**
Start the world/server or open to LAN first, and pass the actual listening port. Ports below 1024 are rejected. On systems where port detection is blocked, `net ports` returns `DETECT_FAILED`; let the user type the port.

**One-shot command hangs after printing its result**
You passed `--events ndjson`. It makes every command stay alive until SIGINT or `--timeout`. Omit it for lobby/settings/tickets/other one-shot calls.

**Reporting a problem**
Include the exact command, both sides' network types (home broadband, campus network, phone hotspot, ...), CLI stdout/stderr, `<VOXLINK_HOME>/logs/`, and the `net:log` lines around the failure. Set `VOXLINK_CLIENT_TYPE` so logs identify your launcher.