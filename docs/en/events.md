# Events

With `--events ndjson`, the CLI keeps running and prints events on stdout, one JSON object per line. Each event has `event`, `ts` (Unix milliseconds), and its payload fields flattened at the top level. Event lines and the command result envelope can interleave; branch on whether the line has `ok` or `event`.

```json
{"event":"conn:state","address":"127.0.0.1:51234","detail":"","phase":"direct","status":"success","ts":1730000000000}
```

Event delivery is a live broadcast: buffer 1024, no replay, no sequence numbers. If you start reading late, you miss earlier events. Start reading stdout as soon as the child starts. If your UI loses the stream, stop the child and start the room again. Ignore unknown event names and unknown fields.

## Event list

| Event | Payload fields | When / meaning |
|---|---|---|
| `session:state` | `state`: `"idle"` \| `"hosting"` \| `"in_room"`; `room`: Room object (absent on `idle`) | Emitted when a room is created, joined, or left, and when name moderation updates the room. On `hosting`/`in_room` the full Room object is included |
| `conn:state` | `phase`: `"p2p"` \| `"direct"` \| `"prelay"` \| `"turn"` \| `"fed"` \| `""`; `status`: `"trying"` \| `"success"` \| `"failed"` \| `"idle"`; `address`: string; `detail`: string; `nat`?: object; `progress`?: object | Connection progress. When `status` is `"success"`, `address` is the local address to give the game (e.g. `127.0.0.1:51234`). `nat` is optional display metadata (localized label keys); `progress` is optional attempt metadata (`stage`, `round`, `tried`, ...) for showing "still trying" |
| `net:log` | `level`: `"info"` \| `"warn"` \| `"error"` (treat as open string); `msg`: string | Human diagnostics: STUN/NAT results, join retries and rate limits, transport events, name-moderation notices. Useful for logs and user-facing status hints; do not use it as a state machine |
| `signal` | `type`: string; `from`: string; `data`: any; `timestamp`: number | Raw signaling message. Informational; drive UI from `session:state`/`conn:state` |
| `room:notice` | `key`: string; `status`?: string; `args`?: string[] | Room name moderation notice (one per notice). Display key/args as a localized notification |
| `modsync:progress` | `overallPct`, `done`, `total`, `current`, `remaining`, `etaSec`, `bytesDone`, `bytesTotal`, `index` | ModSync download progress. `overallPct` 0–100; `done`/`total` completed/total files; `current` current file title; `etaSec` −1 when unknown |
| `modsync:download` | `outcome`: `"done"` \| `"failed"` \| `"cancelled"`; `downloaded`: int; `restart`?: bool; `restartKeys`?: object[]; `note`?: `{key,args?}`; `hint`?: `{key}` | ModSync download final result; also returned inside command results |
| `modsync:resolve` | `resolving`: bool; `resolved`?: int | Background ModSync resolution (resolving missing/incompatible mods) started or finished |
| `modsync:resolved` | `bucket`: string (`"downloadable"`, `"incompatible"`, ...); `original`: ModSyncEntry; `resolved`: ModSyncEntry | One mod was re-resolved in the background; update that entry's partition in your UI |
| `log:uploaded` | `role`: `"host"` \| `"joiner"` | Connection log upload finished for this session |
| `update:ready` | `version`: string | Update downloaded and ready to install (not produced by normal CLI session flows) |
| `update:failed` | `error`: string | Update download failed (not produced by normal CLI session flows) |

`describe --json`'s `events` array only lists four legacy events (`session:state`, `conn:state`, `signal`, `net:log`) with older field hints; the CLI forwards every event above. The `modsync:*` and `room:notice` events are the authoritative shapes listed here.

## Connection flow and ordering

### Hosting

1. `room create` result envelope: `{"ok":true,"data":{"code":"ABC234",...}}`
2. `session:state` with `state:"hosting"` and the full Room object.
3. `conn:state` events as the tunnel starts and when peers connect. Host tunnel readiness is `status:"success"`.

### Joining

A guest with `--events ndjson` typically sees:

```json
{"event":"session:state","room":{"code":"ABC234","isHost":false,...},"state":"in_room","ts":1730000000000}
{"event":"conn:state","address":"","detail":"","phase":"p2p","status":"trying","ts":1730000000100}
{"event":"net:log","level":"info","msg":"stun_probe_done nat=symmetric","ts":1730000000200}
{"event":"conn:state","address":"127.0.0.1:51234","detail":"","phase":"direct","status":"success","ts":1730000001200}
```

- If direct punching fails, `phase` moves to `prelay` or `turn` and then `status:"success"` with an `address`.
- While a fallback is active, background punching may succeed and emit another `conn:state` with `phase:"direct"`, `status:"success"` and a new `address`. Always replace the displayed address with the newest `success` address.
- `status:"failed"` with a `detail` means the current attempt failed; more attempts may follow. Show `detail` as a status hint and keep reading.
- Happy Link rooms use `phase:"fed"`. Same rule: wait for `status:"success"` and use `address`.

### Leaving

- Stop the session child with SIGINT/Ctrl+C. Before exiting it sends `/room/leave` and emits `session:state` `{"state":"idle"}` (no `room`).
- A hard-killed process emits nothing; the room remains on the server until the heartbeat TTL (~5 minutes).

### ModSync during join/download

- `room join --modsync apply` or `modsync download --events ndjson` can emit `modsync:progress` repeatedly, then `modsync:download` with the final outcome, before the command result envelope.
- `modsync:resolve` / `modsync:resolved` may arrive asynchronously after a `gate` response that has `incompatible`/`notfound` entries, even after the command result line. Update the affected rows by matching `original` to the entry you showed (`projectId`, or `fileName` when `projectId` is empty).
- A `done` download usually has `restart:true`: tell the user to restart the game before joining or before the mods take effect.

## Rules for consuming events

- Parse every stdout line as JSON and dispatch on `ok` vs `event`. Ignore lines you do not understand.
- Events are not replayed and there is no cross-process snapshot command. A new CLI process starts `idle` and knows nothing about the running session. Keep one reader attached to the session child for its whole lifetime.
- There are no event sequence numbers. `ts` is wall-clock milliseconds and only an ordering hint; when a final state matters, trust the latest `session:state`/`conn:state` you received.
- If two events arrive with the same or out-of-order `ts`, apply them in arrival order.
- `--events ndjson` also keeps one-shot commands alive after their result. For those, stop the child once you have handled the result envelope.