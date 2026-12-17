# CLI reference

Release assets are named `VoxLink-CLI-<os>-<arch>` (`.exe` on Windows, zipped copy alongside). Local `cargo build -p voxlink-cli` produces `voxlink` (`.exe` on Windows). The layout is the same on every platform.

## Global flags

| Flag | Value | Notes |
|---|---|---|
| `--events` | `none` \| `ndjson` | `ndjson` keeps the process alive and streams events on stdout |
| `--timeout` | duration | `90s`, `5m`, `500ms`, `1h`; `0` means no limit (default) |
| `--json` | JSON object | Base command payload using the field names from `describe --json`; explicit flags override matching fields |

Flags accept `--name value`, `--name=value` and `-name value`. For boolean flags use `--flag=true` or `--flag=false`; a bare boolean flag sets true and the following token is treated as positional.

`--version` / `version` returns an envelope with `version`, `protocolVersion`, `capabilities`, `build` (`cli`), `os`, `arch` (Go names such as `windows`, `linux`, `darwin`, `amd64`, `arm64`). `--help` prints human text; do not parse it.

`describe --json` returns the machine-readable contract:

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

## Output and exit codes

One result envelope per invocation, plus event lines when `--events ndjson` is set. Keys are sorted and Go-style HTML escaped, but it is ordinary JSON.

```json
{"ok":true,"data":{...}}
{"ok":false,"code":"ROOM_NOT_FOUND","error":"ROOM_NOT_FOUND","message":"..."}
```

Parse each stdout line as JSON. The result envelope has `ok`; events have `event`. Do not assume the envelope is always the first line, and do not write anything else to stdout yourself.

| Exit code | Meaning |
|---|---|
| `0` | Result envelope has `ok:true` |
| `1` | Command ran but failed: envelope `ok:false` (business or server error) |
| `2` | Usage/argument error: unknown command, bad flag, bad `--json`, invalid timeout or parameter types |

Error envelopes from `--help`-level parsing still print one JSON line with `code` `USAGE` or `INVALID_PARAMS`.

## Session lifetime

The CLI process owns its session in memory. A one-shot command prints one line and exits immediately, so it cannot hold a room open. To host or join from a launcher, keep a long-running child with `--events ndjson --timeout 0` and stop it when the user leaves.

On Ctrl+C/SIGINT (or timeout), the process shuts down the session and sends `/room/leave`. If it is killed otherwise, the server removes the room after the heartbeat TTL (about five minutes). `room leave` only affects a session in that same process; another process cannot leave the long-running child's session.

## Commands

Use `describe --json` for exact parameter metadata. Flag names and flow field names are:

### Room

| Command | Parameters / behavior |
|---|---|
| `room create` | `--name` (required), `--port` (default `25565`, must be listening on `127.0.0.1`, 1024–65535), `--password`, `--category` (`other`), `--loader` (`unknown`), `--game-version` (`unknown`), `--public` (`true`), `--client-tag` (≤10 chars). Data: `code`, `hostToken`, `name`, `hostIp`, `hostPort`, `expiresIn`. Emits `session:state` `hosting`. |
| `room join` | `--code` (6 chars, or `HL` + 5 alnum for Happy Link rooms), `--password`, `--modsync` (`gate`\|`apply`\|`skip`\|`off`, default `gate`), `--downloadTimeoutSec` (default `900`). Raw join data: `clientToken`, `clientId`, `room`. Gate failures return `joined:false` with `reason`. |
| `room leave` | Returns `{left: true}` or `{left: false}` if this process has no session. |
| `room status` | Returns `{state, room}` where `state` is `idle` / `hosting` / `in_room`. |
| `room info` | `--code`; public room info. |
| `room update` | `--name`, `--category`, `--public`, `--password` (empty string clears password). |
| `room mods` | `--code`; fetch a room's mod manifest. |

`room join --modsync gate` returns `reason:"MODSYNC_CHOOSE"` with `gate` containing `allowed`, `action`, `outcome`, `code`, `scope`, `loader`, `mcVersion`, `downloadable`, `incompatible`, `notfound`, `unresolvable`, `versionDiff`, `skipKeys`, `totalBytes`, `pendingNote`, `noteLevel` (empty partitions are omitted). `--modsync apply` downloads `downloadable`, waits for the final `download.outcome == "done"`, then joins; otherwise returns `MODSYNC_DOWNLOAD_NOT_DONE` or `DOWNLOAD_TIMEOUT`.

### Lobby, settings, relay, network

- `lobby list`: `--page` (1), `--size` (20), `--category`, `--loader`, `--search`. Returns `{rooms, total}`. `search` filters the fetched page locally by room name.
- `lobby categories`: returns available categories.
- `settings get`: returns `serverUrl`, `theme`, `language`, `languages`, `version`, `clientTag`, `relayEnabled`, `autoUPnP`, `autoUpdate`, `logUploadEnabled`.
- `settings save`: flags `--theme` (`light`\|`dark`), `--client-tag`, `--relay-enabled` (`true`\|`false`), plus `--json` for other patch fields. `serverUrl` cannot be changed; `language` accepts `auto` or a code from `settings get`'s `languages`. Returns the saved view.
- `relay status`, `relay list`: relay availability and node list.
- `net stun`: public IP/NAT view from the server.
- `net ports`: local listening game ports (may return `DETECT_FAILED` when the OS restricts port discovery; let the user enter the port).

### Tickets

`ticket list`, `ticket poll`, `ticket submit` (`--text`, `--files` comma separated), `ticket detail --id`, `ticket reply` (`--id`, `--text`, `--files`), `ticket retract` (`--id`, `--msg`), `ticket viewed --id`, `ticket delete --id`.

### ModSync

`modsync gate` (`--code`, `--scope` `required|all`), `modsync download` (`--code`, `--scope`, `--downloadTimeoutSec`), `modsync state`, `modsync wait --timeout-sec`, `modsync cancel`, `modsync bypass --code`, `modsync clear --code`, `modsync skipped --keys k1,k2`, `modsync note`, `modsync host-status`, `modsync rebuild`, `modsync settings`.

`modsync settings save` is listed for compatibility but unreachable by design: two-word lookup matches `modsync settings` and rejects `save` as an extra positional argument (exit 2). It is marked in `describe --json` under `knownDefects`; do not integrate against it.

## Events (`--events ndjson`)

Each event is one JSON line on stdout: `event`, `ts` (Unix ms), and the payload fields at top level. Event lines and the result envelope can interleave; branch on whether the line has `ok` or `event`.

```json
{"event":"conn:state","address":"127.0.0.1:51234","detail":"","phase":"direct","status":"success","ts":1730000000000}
```

| Event | Fields | Meaning |
|---|---|---|
| `session:state` | `state`, `room` | `state` is `idle`, `hosting` or `in_room`; `idle` has no `room`. Sent on create/join/leave. |
| `conn:state` | `phase`, `status`, `address`, `detail`, `nat`?, `progress`? | Connection progress. `phase`: `p2p`, `direct`, `prelay`, `turn`, `fed`. `status`: `trying`, `success`, `failed`, `idle`. When `status` is `success`, show `address` to the user as the in-game server address. |
| `net:log` | `level`, `msg` | Diagnostics (STUN/NAT, retries, disconnects). Do not use it as state. |
| `signal` | `type`, `from`, `data`, `timestamp` | Raw signaling. Ignore for UI state. |
| `modsync:progress` | `overallPct`, `done`, `total`, `current` | ModSync download progress. |
| `modsync:download` | `outcome`, `downloaded` | Download finished; success is `outcome == "done"`. |
| `modsync:resolve` | `resolving` | Resolution started/finished. |
| `modsync:resolved` | `key`, `title`, `bucket` | A mod was classified into a bucket. |
| `log:uploaded` | `scope`, `ok`, `size` | Log upload finished. |
| `update:progress` | `progress` | Update download progress. |
| `update:failed` | `error` | Update download failed. |
| `update:ready` | `version` | Update downloaded and ready to install. |

Events are live broadcasts (buffer 1024, no replay or sequence numbers). On startup or reconnect, get the current state first with `room status` and the first `conn:state`, rather than assuming events from the past will arrive. `describe --json`'s `events` array lists only four legacy events; the CLI still forwards all events above. Ignore unknown event names and fields.

## Common error codes

`ok:false` envelopes carry `code` (for logic) and `message` (for users). Common `code`s: `INVALID_PARAMS`, `USAGE`, `PORT_NOT_LISTENING`, `SESSION_ACTIVE`, `ROOM_NOT_FOUND`, `NO_SESSION`, `NETWORK`, `BIND_FAILED`, `MODSYNC_DOWNLOAD_NOT_DONE`, `DOWNLOAD_TIMEOUT`. Server codes pass through verbatim. Logs are in `<VOXLINK_HOME>/logs/`.

## Client tag

`--client-tag` on `room create` applies to that room only; `settings save --client-tag` stores a persistent default. Max 10 characters (a CJK character counts as one). Allowed characters are ASCII letters/digits, `_`, `-`, CJK characters and single spaces; the tag is trimmed, spaces collapsed and lowercased for ASCII letters. Invalid input returns `INVALID_PARAMS`.

## Known compatibility notes

`describe --json` exposes a `knownDefects` array. Current entries: `modsync settings save` is unreachable and has a `--json` flag collision, and `describe`/`--version` ignore extra arguments. Read these if you auto-generate UI from `describe`.