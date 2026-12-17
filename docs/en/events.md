# Events

With `--events ndjson`, the CLI keeps running and prints events on stdout, one JSON object per line. Each event has `event`, `ts` (Unix milliseconds), and its fields flattened at the top level. Events and the command result envelope can interleave; branch on whether the line has `ok` or `event`.

```json
{"event":"conn:state","address":"127.0.0.1:51234","detail":"","phase":"direct","status":"success","ts":1730000000000}
```

Ignore unknown event names and fields; new ones may be added.

## Event list

| Event | Fields | Meaning |
|---|---|---|
| `session:state` | `state`, `room` | `state` is `idle`, `hosting` or `in_room`. `room` is present while hosting or in a room; `idle` has no `room`. Emitted on create/join/leave. |
| `conn:state` | `phase`, `status`, `address`, `detail`, `nat`?, `progress`? | Connection progress. `phase`: `p2p`, `direct`, `prelay`, `turn`, `fed` (Happy Link). `status`: `trying`, `success`, `failed`, `idle`. When `status` is `success`, `address` is the local address to give the game. |
| `net:log` | `level`, `msg` | Diagnostics: STUN/NAT results (`stun_probe_done nat=...`), join retries/rate limits, transport disconnects. Useful for bug reports, not for state machines. |
| `signal` | `type`, `from`, `data`, `timestamp` | Raw signaling. Informational; drive UI from `session:state` and `conn:state`. |
| `modsync:progress` | `overallPct`, `done`, `total`, `current` | ModSync download progress. |
| `modsync:download` | `outcome`, `downloaded` | ModSync download finished (`outcome == "done"` means success). |
| `modsync:resolve` | `resolving` | ModSync resolution started/stopped. |
| `modsync:resolved` | `key`, `title`, `bucket` | A mod was classified into a partition. |
| `log:uploaded` | `scope`, `ok`, `size` | Log upload finished. |
| `update:progress` | `progress` | Update download progress. |
| `update:failed` | `error` | Update download failed. |
| `update:ready` | `version` | Update downloaded and ready to install. |

`describe --json`'s `events` array lists only the four legacy events (`session:state`, `conn:state`, `signal`, `net:log`). The CLI also forwards the ModSync, log upload and update events above.

## Typical connection sequence

A guest joining with `--events ndjson` may see:

```json
{"event":"session:state","room":{"code":"ABC234","isHost":false},"state":"in_room","ts":1730000000000}
{"event":"conn:state","address":"","detail":"","phase":"p2p","status":"trying","ts":1730000000100}
{"event":"net:log","level":"info","msg":"stun_probe_done nat=symmetric","ts":1730000000200}
{"event":"conn:state","address":"127.0.0.1:51234","detail":"","phase":"direct","status":"success","ts":1730000001200}
```

If direct fails, `phase` moves to `prelay` or `turn` and then to `status:"success"` with an `address`. Later, background punching may emit another `conn:state` with `phase:"direct"` and `status:"success"`. Always use the newest `address`, and keep the process running.

## Consuming events reliably

- Events are live broadcasts (buffer 1024), not a replayable log. A slow consumer can miss events.
- After starting a new process, get the current state with `room status` and the latest `conn:state`, then follow events.
- `session:state` with `idle` means the room was left or the session ended.
- There are no event sequence numbers. Treat `ts` as an ordering hint and reconcile with `room status` when it matters.