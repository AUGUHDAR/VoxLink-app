# Errors and troubleshooting

## Where errors appear

- **CLI**: one result envelope on stdout (`ok:false` with `error`, `code`, `message`); process exit code `0` / `1` / `2`. Logs are appended under `<VOXLINK_HOME>/logs/`.
- **HTTP API**: envelope JSON in the response body. Auth failures use HTTP 401; `/api/upload` bad input uses HTTP 400 with an envelope.
- **Runtime diagnostics**: `net:log` events (`level`, `msg`). Android engine stdout also goes to logcat under tag `VoxLink`.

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
| `SESSION_ACTIVE` | Already hosting or in a room; leave/stop the current session first |
| `ROOM_NOT_FOUND` | Room code does not exist or expired |
| `UNAUTHORIZED` | Wrong/missing token on local HTTP/WS, or server auth rejected |
| `NO_SESSION` | Operation requires an active room in this process |
| `NETWORK` / `NETWORK_ERROR` | Request or signaling failed; retry or check network |
| `BIND_FAILED` | Local port could not be bound |
| `BRIDGE_ERROR` | Local tunnel bridge failed |
| `IO` | File operation failed (permissions, path not allowed, disk) |
| `NO_BACKEND` / `NOT_IMPLEMENTED` | Feature not available on this platform |
| `INTERNAL` | Unexpected local error |

Frequently seen pass-through codes: `BUSY`, `QUEUED`, `SERVER_BUSY`, `RATE_LIMITED`, `CANCELLED`, `NO_SUCH_METHOD` (HTTP API unknown method), `MODSYNC_CHOOSE`, `MODSYNC_DOWNLOAD_NOT_DONE`, `NOTHING_DOWNLOADABLE`, `DOWNLOAD_TIMEOUT`. Handle unknown codes as a generic failure and log the raw envelope.

## CLI exit codes

| Exit | Meaning |
|---|---|
| `0` | Envelope has `ok:true` |
| `1` | Envelope has `ok:false` from command execution or server |
| `2` | Usage error: unknown command, bad flag, bad `--json`, bad integer/duration |

## Common integration problems

**Lobby or method calls fail with `INVALID_PARAMS`**
Check which surface you are on. CLI flags map to camelCase flow fields listed in `describe --json` (`--port` → `hostPort`, `--game-version` → `gameVersion`). In HTTP/WS, send JSON objects with camelCase names (`hostPort`, not `port`). Wrapping a parameter object as a JSON string is only accepted where the method explicitly unwraps strings.

**Room disappears or joiner hangs up immediately**
You used a one-shot command without `--events ndjson`. The session lives only as long as that process; keep `--events ndjson --timeout 0` running and stop it with Ctrl+C/SIGINT when the user leaves. A killed process leaves the room until the heartbeat TTL expires (~5 minutes). `room leave` in a separate process cannot close the long-running session.

**Stuck at `p2p` or no events arrive**
Make sure `--events ndjson` is on and read stdout continuously, plus drain stderr. If the parent stops reading, the pipe fills and the child blocks. If `conn:state` reaches `failed`, wait for automatic relay attempt (`prelay`/`turn`); inspect `net:log` for NAT details. If it still fails, report both host and joiner logs.

**`PORT_NOT_LISTENING` on `room create`**
The game is not listening on `127.0.0.1:<port>` yet, or the port is wrong. On Android, `/proc/net` is restricted so the port cannot be auto-detected; ask the user (FCL shows the LAN port). Ports below 1024 are rejected.

**HTTP 401 `UNAUTHORIZED`**
Use `?token=` or `X-VoxLink-Token` on every `/api/*` and `/ws` request. Tokens change whenever `ui serve` restarts; re-read the portfile (`{"port","token"}`) or the stderr ready line instead of caching the old token.

**Android engine won't start**
Check `adb logcat -s VoxLink`. `libvoxlink.so` must be in `jniLibs/<abi>/` (or another executable location), named `lib*.so`, and extracted: keep `useLegacyPackaging = true` and `extractNativeLibs="true"`. Check that `VOXLINK_HOME` is writable and `voxlink.port` appears. Do not try `System.loadLibrary`.

**Android launcher can't read game files**
An app can only read its own `Android/data/<package>` unless the launcher itself starts the engine under its own UID. Another package's `Android/data` is off-limits. Use public storage (`VOXLINK_EXT_ROOT`) or set `VOXLINK_MODS_DIR` to a readable path.

**ModSync blocked join (`joined:false`, `reason:MODSYNC_CHOOSE`)**
This is expected when required mods differ. Show the `gate` partitions and choose `apply` / `skip` / `off`. `NOTHING_DOWNLOADABLE` means the missing mods cannot be installed automatically; `DOWNLOAD_TIMEOUT` means the wait limit was reached and the download was cancelled.

**`FsList` returns `IO` "目录不存在或不在允许访问的范围内"**
The path must be under `VOXLINK_EXT_ROOT`, `VOXLINK_HOME` or the user home directory. Start with an empty path to get `roots`.

**Crash reports**
Include the surface (CLI/Android/HTTP), exact command or method, network type on both sides, and logs from host and joiner: `<VOXLINK_HOME>/logs/` on desktop/CLI, `adb logcat -s VoxLink` plus CLI output on Android. Note `VOXLINK_CLIENT_TYPE` when embedding the CLI so diagnostics identify your launcher.