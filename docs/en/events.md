# Events reference

Events come from the same `EventBus` on every surface, but the wire shape differs:

- **CLI NDJSON** (`--events ndjson`): each event is one stdout line with `event` and `ts`, and object fields flattened into the top level:

  ```json
  {"event":"conn:state","address":"","detail":"","phase":"p2p","status":"trying","ts":1730000000000}
  ```

- **Local WebSocket** (`/ws?token=...` on `ui serve`): each text frame is `{event, data, ts}` with fields kept inside `data`:

  ```json
  {"event":"conn:state","data":{"phase":"p2p","status":"trying","address":"","detail":""},"ts":1730000000000}
  ```

`ts` is Unix milliseconds. Ignore unknown `event` names and unknown fields; new events may be added.

## Event list

| Event | Fields | When / meaning |
|---|---|---|
| `session:state` | `state`, `room` | `state` is `idle`, `hosting` or `in_room`. `room` is the room object while hosting/in room; the `idle` event has no `room`. Emitted on create/join/leave. |
| `conn:state` | `phase`, `status`, `address`, `detail`, `nat`?, `progress`? | Connection progress. `phase`: `p2p`, `direct`, `prelay`, `turn`, `fed` (Happy Link). `status`: `trying`, `success`, `failed`, `idle`. `address` is the local address to give the game when `status` is `success`. |
| `net:log` | `level`, `msg` | Human-readable diagnostics: STUN/NAT results (`stun_probe_done nat=...`), join retries/rate limits, transport connect/disconnect. Useful for bug reports, not for state machines. |
| `signal` | `type`, `from`, `data`, `timestamp` | Raw signaling message. Informational; drive UI from `session:state`/`conn:state` instead. |
| `modsync:progress` | `overallPct`, `done`, `total`, `current` | ModSync download progress. |
| `modsync:download` | `outcome`, `downloaded` | ModSync download finished (check `outcome == "done"`). |
| `modsync:resolve` | `resolving` | ModSync resolution started/stopped. |
| `modsync:resolved` | `key`, `title`, `bucket` | One mod resolved into a partition. |
| `log:uploaded` | `scope`, `ok`, `size` | Log upload finished. |
| `update:progress` | `progress` | Update download progress. |
| `update:failed` | `error` | Update download failed. |
| `update:ready` | `version` | Update downloaded and ready to install. |

`describe --json`'s `events` array lists only the four CLI compatibility events (`session:state`, `conn:state`, `signal`, `net:log`). The CLI and `/ws` also forward the ModSync, log upload and update events above.

## Typical connection sequence

A guest joining with `--events ndjson` can see lines like:

```json
{"event":"session:state","room":{"code":"ABC234","isHost":false},"state":"in_room","ts":1730000000000}
{"event":"conn:state","address":"","detail":"","phase":"p2p","status":"trying","ts":1730000000100}
{"event":"net:log","level":"info","msg":"stun_probe_done nat=symmetric","ts":1730000000200}
{"event":"conn:state","address":"127.0.0.1:51234","detail":"","phase":"direct","status":"success","ts":1730000001200}
```

If direct fails, `phase` moves to `prelay` or `turn` and then to `status:"success"` with an `address`. Later, background punching may emit another `conn:state` with `phase:"direct"` and `status:"success"`. Always use the newest `address`; keep the tunnel process running.

## Consuming events reliably

- Events are live broadcast messages (capacity 1024), not a replayable log. A slow consumer or reconnect can miss events.
- After starting a new process or reconnecting `/ws`, get the current state with `room status` / `GetSessionState` and `GetConnState`, then follow events.
- On Android, `conn:state` is the source for the in-game address; `session:state` `idle` means the room was left or the session ended.
- The CLI and `/ws` do not add event sequence numbers. Use `ts` for ordering hints only and reconcile with snapshot calls when it matters.