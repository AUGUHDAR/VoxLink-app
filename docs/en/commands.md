# Commands

All commands print one JSON envelope unless `--events ndjson` adds event lines around it. Parameters are flags unless marked "via `--json`". Exact metadata is always available from `describe --json`.

## Common parameter shapes

**Room object** (returned inside `room create` events, `room join`, `room info`, `lobby list`, reused by `session:state`):

| Field | Type | Meaning |
|---|---|---|
| `code` | string | 6-character room code (`A-Z` without `I/O`, `2-9` without `0/1`), or `HL` + 5 alnum for Happy Link rooms |
| `name` | string | Room name |
| `hostIp` / `hostIpv6` | string | Host public IPv4 / IPv6 (IPv6 may be empty) |
| `hostPort` | int | Host game port (effective external port after UPnP when known) |
| `maxPlayers` | int | Max players (default 20) |
| `currentPlayers` | int | Current players |
| `hasPassword` | bool | Whether the room has a password |
| `category` | string | Category id |
| `gameVersion` | string | Game version (`unknown` if not supplied) |
| `loader` | string | Mod loader (`unknown` if not supplied) |
| `clientType` | string | `"app"` |
| `visible` | bool | Listed in lobby |
| `expiresIn` | int | Seconds until room expiry |
| `isHost` | bool | Added by the CLI in session objects |
| extra fields | | Server-provided extras (e.g. `natType`, `nameApproved`, Happy Link fields like `fedSource`, `fedAddress`) — keep unknown fields |

**Envelope**: `{"ok":true,"data":...}` or `{"ok":false,"error":"CODE","code":"CODE","message":"..."}`. Use `code` in logic, `message` in UI.

## room create

Starts hosting a room in this process and returns immediately; the process must stay alive (`--events ndjson --timeout 0`).

| Flag | Type | Default | Payload field | Notes |
|---|---|---|---|---|
| `--name` | string | — (required) | `name` | Non-empty |
| `--port` | int | `25565` | `hostPort` | Local game TCP port; must be listening on `127.0.0.1`; `1024`–`65535` |
| `--password` | string | empty | `password` | Optional |
| `--category` | string | `other` | `category` | Category id |
| `--loader` | string | `unknown` | `loader` | e.g. `fabric`, `forge`, `neoforge`, `quilt` |
| `--game-version` | string | `unknown` | `gameVersion` | e.g. `1.20.1` |
| `--public` | bool | `true` | `visible` | List in lobby |
| `--client-tag` | string | settings default | `clientTag` | ≤10 chars; see client tag rules in [CLI basics](cli.md) |

Extra fields available only via `--json`:

| Field | Type | Default | Meaning |
|---|---|---|---|
| `maxPlayers` | int | `20` | Clamped to `2`–`100` |
| `authType` | string | `"OFFLINE"` | Sent to server |
| `protocolVersion` | int | omitted if ≤0 | MC protocol version |
| `peerPort` | int | omitted if ≤0 | Peer server port override |

Behavior: validates name and port, probes `127.0.0.1:<port>` (`PORT_NOT_LISTENING` if nothing listens), sanitizes client tag (`INVALID_PARAMS`), fetches `/stun` for IPv6 (failure ignored), calls the server. Returns:

```json
{"ok":true,"data":{"code":"ABC234","hostToken":"...","name":"My Server","hostIp":"203.0.113.5","hostPort":25565,"expiresIn":300}}
```

Then emits `session:state` `{state:"hosting", room:<Room object>}` and later `conn:state` events as the tunnel comes up. `hostToken` is the host's secret; don't display it.

Errors: `INVALID_PARAMS`, `PORT_NOT_LISTENING`, `SESSION_ACTIVE`, `NETWORK`/`NETWORK_ERROR`, server pass-through codes.

## room join

| Flag | Type | Default | Payload field | Notes |
|---|---|---|---|---|
| `--code` | string | — (required) | `code` | Case-insensitive; 6-char VoxLink code or `HL` + 5 alnum |
| `--password` | string | empty | `password` | Optional |
| `--modsync` | string | `gate` | `modsync` | `gate`, `apply`, `skip` or `off`; anything else → `INVALID_PARAMS` |
| `--downloadTimeoutSec` | int | `900` | `downloadTimeoutSec` | Wait limit for `apply` |
| `--json` | object | — | | May include `gameVersion` (string) |

`room join` retries transient failures internally (`NETWORK`, `NETWORK_ERROR`, `CDN_ERROR`, `RATE_LIMITED`, `QUEUED`, `SERVER_BUSY`), honoring server `Retry-After` and emitting `net:log` lines while waiting. It only returns an error envelope when retries exhaust or the error is not retryable (`INVALID_PARAMS`, `ROOM_NOT_FOUND`, etc.).

### ModSync modes

- `gate` (default): runs the ModSync gate first. If allowed → joins. If not allowed → returns `ok:true` with `joined:false`:
  ```json
  {"ok":true,"data":{"joined":false,"reason":"MODSYNC_CHOOSE","gate":{...},"next":["room join --code=ABC234 --modsync=apply","room join --code=ABC234 --modsync=skip","modsync download --code=ABC234"]}}
  ```
- `skip`: records a bypass for this room code and joins without checking.
- `off`: joins directly without any gate call.
- `apply`: runs the gate; if allowed → joins. Otherwise downloads the `downloadable` entries:
  - nothing downloadable → error `NOTHING_DOWNLOADABLE`
  - timeout → error `DOWNLOAD_TIMEOUT` (download cancelled)
  - download outcome not `done` → `ok:true` with `{joined:false, reason:"MODSYNC_DOWNLOAD_NOT_DONE", download:{...}, gate:{...}}`
  - outcome `done` → joins and adds `modSyncDownload` to the join result.
  
On any successful join (including plain gate/off), the result is:

```json
{"ok":true,"data":{"clientToken":"...","clientId":"...","room":{"code":"ABC234","isHost":false,"name":"My Server","hostIp":"...","hostPort":25565,...}}}
```

If the gate produced a `pendingNote`, successful join adds `pendingNote` and `noteLevel`. After joining, the process emits `session:state` `{state:"in_room", room}` and then `conn:state` events until `status:"success"`.

### ModSync gate object

Returned as `data.gate`, `modsync gate` data, or inside modsync download results.

| Field | Type | Meaning |
|---|---|---|
| `allowed` | bool | True when `action` is not `"choose"` |
| `action` | string | `"proceed"` (join allowed) or `"choose"` (user decision needed) |
| `outcome` | string | `"MANIFEST"`, `"EMPTY"`, `"BYPASSED"`, `"DISABLED"`, `"UNSUPPORTED"`, `"NOT_READY"`, `"NOT_CONFIGURED"` or another status string |
| `code` | string | Room code |
| `scope` | string | `"required"` or `"all"` (empty when gate disabled) |
| `loader` | string | Host loader |
| `mcVersion` | string | Host game version |
| `downloadable` | ModSyncEntry[] | Omitted if empty; mods that can be auto-installed |
| `incompatible` | ModSyncEntry[] | Omitted if empty; incompatible mods |
| `notfound` | ModSyncEntry[] | Omitted if empty; mods not found by resolver |
| `unresolvable` | line[] | Omitted if empty; `{key, args?}` display lines |
| `versionDiff` | line[] | Omitted if empty; `{key, args?}` display lines for skipped version conflicts |
| `skipKeys` | string[] | Omitted if empty; version-conflict keys |
| `pendingNote` | object | Optional `{key, args?}` notice |
| `noteLevel` | int | 0 normal, higher = more severe |
| `totalBytes` | int | Sum of sizes in `downloadable` |

**ModSyncEntry** fields (all strings except `size`; empty strings / arrays may appear):

`projectId`, `slug`, `title`, `versionNumber`, `fileName`, `url` (download URL), `sha1`, `sha512`, `iconUrl`, `size` (bytes), `loaders` (string[]), `gameVersions` (string[]), `sourceKind` (`mr`, `cf`, `host`, omitted when empty).

`{key, args?}` line objects are localization keys; you can display `key` or map common keys yourself. The CLI's UI text keys are not required to drive logic.

## room leave

No parameters. In a process that owns a session: closes the tunnel, sends `/room/leave`, emits `session:state` `{state:"idle"}`, returns:

```json
{"ok":true,"data":{"left":true}}
```

In a process with no session: `{"ok":true,"data":{"left":false}}`. Remember: a separate one-shot process has no session; stop the session child with SIGINT instead.

## room status

No parameters. Returns the current process's snapshot: `{"state":"idle"|"hosting"|"in_room","room":<Room object or null>}`. Only meaningful inside the process that created/joined the room; a new process always reports `idle`.

## room info

`--code <code>` (or a single positional string / `--json {"code":"..."}`). Fetches public room info. Returns a Room object.

## room update

Host only, inside the owning session process. Allowed fields (`--json` or flags): `name`, `category`, `visible`/`--public`, `password` (empty string clears the password). Only fields you send are forwarded. Returns `{"ok":true,"data":{}}`. Errors: `NO_SESSION` when not hosting, server errors pass through.

## room mods

`--code <code>`. Fetches the room's mod manifest from the server. Returns the server manifest object, typically:

```json
{"supported":true,"ready":true,"loader":"fabric","mcVersion":"1.20.1","protocolVersion":"modSync.v1","mods":[{"projectId":"...","title":"...","versionNumber":"...","fileName":"...","url":"...","sha1":"...","size":123,...}],"unknownMods":[{"fileName":"...","sha1":"...","size":123,"title":"..."}]}
```

`supported:false` means the host does not publish a manifest; `ready:false` means the host is still building it.

## lobby list

| Flag | Type | Default | Payload field | Notes |
|---|---|---|---|---|
| `--page` | int | `1` | `page` | Values ≤0 become 1 |
| `--size` | int | `20` | `size` | Values ≤0 become 20 |
| `--category` | string | empty | `category` | Filter |
| `--loader` | string | empty | `loader` | Filter |
| `--search` | string | empty | `search` | Local, case-insensitive room-name contains filter applied to the fetched page |
| `--json` | object | — | `source` optional | `source` may be `"voxlink"` or `"happylink"` (other values are not sent) |

Response:

```json
{"ok":true,"data":{"rooms":[{<Room summary>}],"total":12,"page":1,"size":20}}
```

When `--search` is non-empty, `total` is replaced with the filtered room count. Room summary objects contain the public Room fields (`code`, `name`, `hostIp`, `hostPort`, `maxPlayers`, `currentPlayers`, `hasPassword`, `category`, `gameVersion`, `loader`, `clientType`, `visible`, `expiresIn`, ...).

## lobby categories

No parameters. Returns a JSON object mapping category id to its metadata as provided by the server.

## settings get

No parameters. Returns the persistent settings view:

```json
{"ok":true,"data":{
  "serverUrl":"https://link.voxdev.top",
  "theme":"light",
  "language":"auto",
  "languages":["zh_cn","en_us","..."],
  "version":"1.0.3",
  "clientTag":"",
  "relayEnabled":true,
  "autoUPnP":true,
  "autoUpdate":true,
  "logUploadEnabled":true
}}
```

`languages` lists available language codes (13 entries). `serverUrl` is fixed.

## settings save

Patches and persists `settings.json`, returns the same view as `settings get`.

| Flag | Type | Payload field | Notes |
|---|---|---|---|
| `--theme` | string | `theme` | `light` or `dark`; anything else → `INVALID_PARAMS` |
| `--client-tag` | string | `clientTag` | Sanitized; >10 chars → `INVALID_PARAMS` |
| `--relay-enabled` | bool | `relayEnabled` | Use `--relay-enabled=false` form |

Additional fields passed via `--json`: `language` (must be `auto` or one of `languages`; invalid values are ignored), `autoUPnP` (bool), `autoUpdate` (bool), `logUploadEnabled` (bool), `updatePromptAt` (string). Unknown fields are ignored; `serverUrl` cannot be changed. Write failures return `IO`.

## relay status / relay list

No parameters. Return the server's relay availability / node list JSON object as-is.

## net stun

No parameters. Returns the server's view of the public address/NAT object as-is (contains at least `ip`/`ipv6` style fields when available).

## net ports

No parameters. Detects local listening Minecraft ports. Response:

```json
{"ok":true,"data":{"ports":[{"port":25565,"pid":1234}]}}
```

On platforms where port discovery is restricted this can fail with code `DETECT_FAILED`; let the user enter the port manually.

## ticket commands

Tickets are stored locally in `tickets.json` (max 50 entries) with a per-ticket secret; the secret never appears in CLI output.

| Command | Parameters | Returns |
|---|---|---|
| `ticket list` | none | `{tickets:[TicketSummary], unread:<int>}` (deleted tickets omitted) |
| `ticket poll` | none | Polls server for reply state of stored tickets, updates local store, returns same shape as `ticket list` |
| `ticket submit` | `--text <description>` (payload `description`), `--files <path,path>` | `{id}`; returns `TICKET_EMPTY` if both empty, `INVALID_FILE` for unreadable file, `TICKET_TOO_LARGE` if total files >500 MB |
| `ticket detail` | `--id <id>` (or single positional) | Server ticket detail object plus `id`; also marks it viewed (clears unread) |
| `ticket reply` | `--id`, `--text`, `--files` | `{id}`; same file/empty errors |
| `ticket retract` | `--id`, `--msg <message-id>` | `{id, msg}`; retracts your last follow-up |
| `ticket viewed` | `--id` | `{ok:true}`; marks read locally and on server |
| `ticket delete` | `--id` | `{id}`; deletes on server and locally |

**TicketSummary**: `{id, timeMs, lastTimeMs, replyCount, hasUnread, deleted}` (times are Unix milliseconds).

**TicketDetail** fields to render:

- `description` (string), `time` (Unix seconds), `attachments` (`[{name,size}]`)
- `messages` (array): `{id, text, time (Unix seconds), from: "admin" | "me" | other, attachments: [{name,size}]}`
- `id` is added by the CLI.

Server ticket errors pass through: `TICKET_FORBIDDEN` (this device has no secret for the ticket), `TICKET_NOT_FOUND`, `BAD_RESPONSE`.

## modsync commands

All ModSync state (gate bypass set, skipped keys, pending note, in-flight download) is in-memory per process and uses the configured Mods directory from persisted ModSync settings.

| Command | Parameters | Returns / notes |
|---|---|---|
| `modsync gate` | `--code`, `--scope required\|all` | Gate object (see above). Read-only; does not join |
| `modsync download` | `--code`, `--scope`, `--downloadTimeoutSec` (default 900) | Runs gate, starts downloading `downloadable`, waits for final result. Returns `{gate, started:0}` if allowed or nothing downloadable; otherwise `{gate, started:N, download:<DownloadResult>}`. Timeout → `DOWNLOAD_TIMEOUT` (cancels). With `--events ndjson`, progress events stream while it waits, and the process stays alive after the result until stopped |
| `modsync state` | none | Current process only: `{running:bool, abort:bool, elapsedMs?, last?:<DownloadResult>}` |
| `modsync wait` | `--timeout-sec` (default 900) | Waits for the current process's download to finish: `{download:<DownloadResult>}` or `DOWNLOAD_TIMEOUT` |
| `modsync cancel` | none | `{cancelling:true}`; cancels a download in the current process |
| `modsync bypass` | `--code` (or positional) | `{bypassed:true}`; records a skip for that room code in this process |
| `modsync clear` | `--code` (or positional) | `{cleared:true}`; clears gate state for that room code |
| `modsync skipped` | `--keys k1,k2` | `{skipped:<count>}`; remembers version-conflict keys as allowed |
| `modsync note` | none | `{note:{"level":<int>,"key":"..."} | null}`; takes and clears the pending notice |
| `modsync host-status` | none | Host-side manifest status: `{configured, loader, mcVersion, modsDir?, cacheFile?, publishOn?, joinCheckOn?, required?<int>, all?<int>, jarCount?, error?}` (`required`/`all` are mod counts) |
| `modsync rebuild` | none | `{queued:true}`; rebuilds host manifest cache asynchronously. `NOT_CONFIGURED` if no mods dir |
| `modsync settings` | none | Settings view (below) |
| `modsync settings save` | — | Unreachable by design (see [CLI basics](cli.md)); do not use |

**ModSync settings view** (`modsync settings`):

```json
{
  "configured": true,
  "instances": [{"name":"main","loader":"fabric","gameVersion":"1.20.1","modsDir":"D:\\game\\mods"}],
  "activeInstance": "main",
  "joinRequiredModsCheck": true,
  "hostModSyncPublish": true,
  "modsDir": "D:\\game\\mods",
  "loader": "fabric",
  "mcVersion": "1.20.1",
  "cacheFile": "..."
}
```

**DownloadResult** (final `modsync:download` payload, also `data.download` / `data.last`):

- done: `{"outcome":"done","downloaded":<int>,"restart":true,"restartKeys":[{"key":"...","args":["<n>"]},{"key":"..."}]}`
- failed: `{"outcome":"failed","downloaded":<int>,"note":{"key":"...","args":[...]},"hint"?:{"key":"..."}}`
- cancelled: `{"outcome":"cancelled","note":{"key":"..."},"downloaded":<int>}`

`restart:true` means the user must restart Minecraft for downloaded mods to load. `restartKeys` and `note`/`hint` are localization keys for your UI.