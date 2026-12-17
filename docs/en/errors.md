# Errors and troubleshooting

## Where errors appear

A failed command prints one result envelope on stdout and exits with code `1` or `2`. Logs are appended under `<VOXLINK_HOME>/logs/`.

```json
{"ok":false,"error":"ROOM_NOT_FOUND","code":"ROOM_NOT_FOUND","message":"找不到房间"}
```

Branch on `code`, show `message` to the user. Server error codes pass through as-is, so treat `code` as an open string set.

## Core error codes

| Code | Meaning / typical cause |
|---|---|
| `INVALID_PARAMS` | Missing or wrong parameter; JSON parse error; bad client tag; bad room code; create port outside 1024–65535 |
| `USAGE` | Unknown command or CLI flag syntax error (exit 2) |
| `PORT_NOT_LISTENING` | `room create` port is not accepting connections on `127.0.0.1`; open the world to LAN or start the server first |
| `SESSION_ACTIVE` | Already hosting or in a room; leave or stop the current session first |
| `ROOM_NOT_FOUND` | Room code does not exist or expired |
| `NO_SESSION` | The operation needs an active room in this process |
| `NETWORK` / `NETWORK_ERROR` | Request or signaling failed; retry or check the network |
| `BIND_FAILED` | Local port could not be bound |
| `BRIDGE_ERROR` | Local tunnel bridge failed |
| `IO` | File operation failed (permissions, disk) |
| `NO_BACKEND` / `NOT_IMPLEMENTED` | Feature is not available on this platform |
| `INTERNAL` | Unexpected local error |

Frequently seen pass-through codes: `BUSY`, `QUEUED`, `SERVER_BUSY`, `RATE_LIMITED`, `CANCELLED`, `MODSYNC_CHOOSE`, `MODSYNC_DOWNLOAD_NOT_DONE`, `NOTHING_DOWNLOADABLE`, `DOWNLOAD_TIMEOUT`, `DETECT_FAILED`. Handle unknown codes as a generic failure and keep the raw envelope in your logs.

## Exit codes

| Exit | Meaning |
|---|---|
| `0` | Envelope has `ok:true` |
| `1` | Envelope has `ok:false` from command execution or server |
| `2` | Usage error: unknown command, bad flag, bad `--json`, bad integer/duration |

## Common problems

**Lobby or room commands fail with `INVALID_PARAMS`**
Check the flag names against `describe --json`. CLI flags map to camelCase flow fields (`--port` → `hostPort`, `--game-version` → `gameVersion`). If you pass a raw JSON payload with `--json`, it must be a JSON object, not a string.

**Room disappears, or the joiner disconnects immediately**
You used a one-shot command without `--events ndjson`. The session lives only as long as that process; keep `--events ndjson --timeout 0` running and stop it with Ctrl+C/SIGINT when the user leaves. A killed process leaves the room until the heartbeat TTL expires (~5 minutes). `room leave` in a separate process cannot close the long-running session.

**Stuck at `p2p`, or no events arrive**
Make sure `--events ndjson` is on and read stdout continuously, and drain stderr as well. If the parent stops reading, the pipe fills and the child blocks. If `conn:state` reaches `failed`, wait for the automatic relay attempt (`prelay`/`turn`); check `net:log` for NAT details. If it still fails, collect logs from both host and joiner.

**`PORT_NOT_LISTENING` on `room create`**
The game is not listening on `127.0.0.1:<port>` yet, or the port is wrong. Ports below 1024 are rejected.

**ModSync blocks joining (`joined:false`, `reason:MODSYNC_CHOOSE`)**
Expected when required mods differ. Show the `gate` partitions and pick `apply` / `skip` / `off`. `NOTHING_DOWNLOADABLE` means the missing mods cannot be installed automatically; `DOWNLOAD_TIMEOUT` means the wait limit was reached and the download was cancelled.

**`modsync settings save` exits with code 2**
It is unreachable by design; use `modsync settings` to read settings. `modsync settings save` is listed in `knownDefects` and only kept for old command tables.

**Reporting a problem**
Include the exact command, network type on both sides, and logs from both host and joiner (`<VOXLINK_HOME>/logs/` plus CLI stdout/stderr). Setting `VOXLINK_CLIENT_TYPE` when embedding the CLI helps identify your launcher in the logs.