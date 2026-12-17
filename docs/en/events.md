# Events

With `--events ndjson`, the CLI writes events to stdout continuously, one JSON object per line. Each event contains `event`, `ts` (Unix milliseconds), and its payload fields at the top level. Event lines interleave with the command result envelope.

```json
{"event":"conn:state","address":"127.0.0.1:51234","detail":"","phase":"direct","status":"success","ts":1730000000000}
```

Events are written once when they occur. There is no replay and no sequence number. The event stream starts when the child process starts and ends when it exits. Unknown event names and unknown fields can be ignored.

## Event list

| Event | Payload fields | Meaning |
|---|---|---|
| `session:state` | `state`: `"idle"` \| `"hosting"` \| `"in_room"`; `room`: Room object (absent for `idle`) | Emitted on room create, join, leave, and name moderation updates. `hosting`/`in_room` include the full Room object |
| `conn:state` | `phase`: `"p2p"` \| `"direct"` \| `"prelay"` \| `"turn"` \| `"fed"` \| `""`; `status`: `"trying"` \| `"success"` \| `"failed"` \| `"idle"`; `address`: string; `detail`: string; `nat`?: object; `progress`?: object | Connection progress. When `status` is `"success"`, `address` is the local tunnel address (e.g. `127.0.0.1:51234`). `nat` is optional display data with localization label keys; `progress` is optional attempt data with fields such as `stage`, `round`, `tried` |
| `net:log` | `level`: `"info"` \| `"warn"` \| `"error"` (treat as an open string); `msg`: string | Diagnostic log: STUN/NAT results, join retries and rate limits, transport events, name moderation notices |
| `signal` | `type`: string; `from`: string; `data`: any; `timestamp`: number | Raw signaling message |
| `room:notice` | `key`: string; `status`?: string; `args`?: string[] | Room name moderation notice; `key`/`args` are a localization key and arguments |
| `modsync:progress` | `overallPct`, `done`, `total`, `current`, `remaining`, `etaSec`, `bytesDone`, `bytesTotal`, `index` | ModSync download progress. `overallPct` is 0–100; `done`/`total` are completed/total files; `current` is the current file title; `etaSec` is −1 when unknown |
| `modsync:download` | `outcome`: `"done"` \| `"failed"` \| `"cancelled"`; `downloaded`: int; `restart`?: bool; `restartKeys`?: object[]; `note`?: `{key,args?}`; `hint`?: `{key}` | ModSync final download result; also present in command results |
| `modsync:resolve` | `resolving`: bool; `resolved`?: int | Background resolution of missing or incompatible mods started or finished |
| `modsync:resolved` | `bucket`: string (`"downloadable"`, `"incompatible"`, ...); `original`: ModSyncEntry; `resolved`: ModSyncEntry | One mod was re-classified; `original` is the original entry, `resolved` the new entry |
| `log:uploaded` | `role`: `"host"` \| `"joiner"` | Connection log upload finished for this session |

`describe --json`'s `events` array lists only `session:state`, `conn:state`, `signal` and `net:log`. The table above lists all events emitted by the CLI.

## Event order

### Hosting

1. `room create` result envelope: `{"ok":true,"data":{"code":"ABC234",...}}`
2. `session:state`: `state:"hosting"` with the Room object.
3. `conn:state` events during tunnel setup; host tunnel readiness is `status:"success"`.

### Joining

After joining, the process emits `session:state` and `conn:state`, for example:

```json
{"event":"session:state","room":{"code":"ABC234","isHost":false},"state":"in_room","ts":1730000000000}
{"event":"conn:state","address":"","detail":"","phase":"p2p","status":"trying","ts":1730000000100}
{"event":"net:log","level":"info","msg":"stun_probe_done nat=symmetric","ts":1730000000200}
{"event":"conn:state","address":"127.0.0.1:51234","detail":"","phase":"direct","status":"success","ts":1730000001200}
```

- If direct punching fails, `phase` changes to `prelay` or `turn` and a later event reports `status:"success"` with an `address`.
- If background direct punching succeeds while a relay is active, another event reports `phase:"direct"`, `status:"success"` with a new `address`. The `address` in the latest `success` event is the current address.
- `status:"failed"` includes a `detail` reason; further retry events may follow.
- Happy Link rooms use `phase:"fed"`; readiness is still `status:"success"`.

### Leaving

- On SIGINT/Ctrl+C, the process calls `/room/leave` and emits `session:state` `{"state":"idle"}` (without `room`).
- A process that is killed does not emit this event; the room is removed after the server heartbeat TTL (about 5 minutes).

### ModSync

- During `room join --modsync apply` or `modsync download --events ndjson`, `modsync:progress` events are emitted, followed by `modsync:download` with the final outcome, then the command result envelope.
- When a `gate` result contains `incompatible` or `notfound`, `modsync:resolve` and `modsync:resolved` events may arrive after the result envelope. `modsync:resolved.original` matches the original entry in the `gate` result by `projectId` (or `fileName` when `projectId` is empty).
- A `done` outcome usually includes `restart:true`, meaning Minecraft must be restarted for the mods to take effect.

## Notes

- Parse stdout line by line: lines with `ok` are result envelopes, lines with `event` are events.
- Events are not replayed, and no CLI command can query another process's session state. A newly started CLI process is `idle` and has no knowledge of existing sessions; only the process that owns the session emits its events.
- Events have no sequence number. `ts` is wall-clock milliseconds; the latest received `session:state` / `conn:state` is the current state. If two events have the same or out-of-order `ts`, apply them in arrival order.
- `--events ndjson` also applies to one-shot commands: the process stays alive after the result envelope until SIGINT or `--timeout`.