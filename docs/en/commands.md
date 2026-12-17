# Commands

Each command prints one JSON envelope; with `--events ndjson`, event lines interleave with the envelope. Exact parameter metadata is available from `describe --json`.

## Common structures

### Room object

Returned in `room create` events, `room join`, `room info`, `lobby list` and `session:state`.

| Field | Type | Meaning |
|---|---|---|
| `code` | string | Room code. 6 characters (`A-Z` without `I/O`, `2-9` without `0/1`), or `HL` plus 5 alphanumerics for Happy Link rooms |
| `name` | string | Room name |
| `hostIp` / `hostIpv6` | string | Host public IPv4 / IPv6 (IPv6 may be empty) |
| `hostPort` | int | Host game port (external port after UPnP mapping when available) |
| `maxPlayers` | int | Player limit, default 20 |
| `currentPlayers` | int | Current player count |
| `hasPassword` | bool | Whether a password is set |
| `category` | string | Category id |
| `gameVersion` | string | Game version, `unknown` when not provided |
| `loader` | string | Mod loader, `unknown` when not provided |
| `clientType` | string | `"app"` |
| `visible` | bool | Listed in the lobby |
| `expiresIn` | int | Seconds until expiry |
| `isHost` | bool | Added by the CLI in session objects |
| other fields | | Server fields such as `natType`, `nameApproved`, `fedSource`, `fedAddress` |

### Result envelope

Success: `{"ok":true,"data":...}`

Failure: `{"ok":false,"error":"CODE","code":"CODE","message":"..."}`. `code` is for program logic; `message` is display text.

## room create

Creates a room in the current process, returns immediately, and reports state through events. Used with `--events ndjson --timeout 0`.

| Flag | Type | Default | Payload field | Notes |
|---|---|---|---|---|
| `--name` | string | required | `name` | Non-empty room name |
| `--port` | int | `25565` | `hostPort` | Local game TCP port, must be listening on `127.0.0.1`, range `1024`–`65535` |
| `--password` | string | empty | `password` | Optional |
| `--category` | string | `other` | `category` | Category id |
| `--loader` | string | `unknown` | `loader` | e.g. `fabric`, `forge`, `neoforge`, `quilt` |
| `--game-version` | string | `unknown` | `gameVersion` | e.g. `1.20.1` |
| `--public` | bool | `true` | `visible` | List in lobby |
| `--client-tag` | string | settings default | `clientTag` | Up to 10 characters; rules in [CLI basics](cli.md) |

Fields available only through `--json`:

| Field | Type | Default | Meaning |
|---|---|---|---|
| `maxPlayers` | int | `20` | Clamped to `2`–`100` |
| `authType` | string | `"OFFLINE"` | Authentication type sent to the server |
| `protocolVersion` | int | omitted when ≤0 | MC protocol version |
| `peerPort` | int | omitted when ≤0 | Overrides the peer server port |

Processing: validates name and port; probes `127.0.0.1:<port>` (returns `PORT_NOT_LISTENING` if nothing listens); validates clientTag (returns `INVALID_PARAMS` when invalid); requests `/stun` for IPv6 (errors ignored); creates the room on the server.

Returns:

```json
{"ok":true,"data":{"code":"ABC234","hostToken":"...","name":"My Server","hostIp":"203.0.113.5","hostPort":25565,"expiresIn":300}}
```

Then emits `session:state` (`state:"hosting"`, with the full Room object) and `conn:state` events as the tunnel starts. `hostToken` is the host secret.

Errors: `INVALID_PARAMS`, `PORT_NOT_LISTENING`, `SESSION_ACTIVE`, `NETWORK`, `NETWORK_ERROR`, and server error codes passed through.

## room join

| Flag | Type | Default | Payload field | Notes |
|---|---|---|---|---|
| `--code` | string | required | `code` | Case-insensitive; 6-character room code or `HL` plus 5 alphanumerics |
| `--password` | string | empty | `password` | Optional |
| `--modsync` | string | `gate` | `modsync` | `gate`, `apply`, `skip`, `off`; other values return `INVALID_PARAMS` |
| `--downloadTimeoutSec` | int | `900` | `downloadTimeoutSec` | Wait limit for `apply` |
| `--json` | object | — | | May contain `gameVersion` (string) |

Transient errors (`NETWORK`, `NETWORK_ERROR`, `CDN_ERROR`, `RATE_LIMITED`, `QUEUED`, `SERVER_BUSY`) are retried automatically, respecting the server's `Retry-After`; `net:log` lines are emitted while waiting. An error envelope is returned when retries are exhausted or the error is not retryable (`INVALID_PARAMS`, `ROOM_NOT_FOUND`, etc.).

### ModSync modes

- `gate` (default): runs the gate first. If allowed, joins. Otherwise returns `ok:true` with `joined:false`:

  ```json
  {"ok":true,"data":{"joined":false,"reason":"MODSYNC_CHOOSE","gate":{...},"next":["room join --code=ABC234 --modsync=apply","room join --code=ABC234 --modsync=skip","modsync download --code=ABC234"]}}
  ```

- `skip`: records a bypass for this room code and joins directly.
- `off`: joins directly without a gate call.
- `apply`: runs the gate; if allowed, joins. Otherwise downloads the `downloadable` entries:
  - nothing downloadable: error `NOTHING_DOWNLOADABLE`
  - wait limit reached: error `DOWNLOAD_TIMEOUT`, download cancelled
  - download outcome not `done`: returns `ok:true` with `{joined:false, reason:"MODSYNC_DOWNLOAD_NOT_DONE", download:{...}, gate:{...}}`
  - outcome `done`: joins and adds `modSyncDownload` to the result

Successful join result:

```json
{"ok":true,"data":{"clientToken":"...","clientId":"...","room":{"code":"ABC234","isHost":false,"name":"My Server","hostIp":"...","hostPort":25565}}}
```

When the gate produced a `pendingNote`, the successful result also contains `pendingNote` and `noteLevel`.

After joining, the process emits `session:state` (`state:"in_room"`, with the Room object) and then `conn:state` events.

### ModSync gate object

Returned as `room join`'s `data.gate`, as `modsync gate` data, and inside ModSync download results.

| Field | Type | Meaning |
|---|---|---|
| `allowed` | bool | True when `action` is not `"choose"` |
| `action` | string | `"proceed"` (join allowed) or `"choose"` (selection needed) |
| `outcome` | string | `"MANIFEST"`, `"EMPTY"`, `"BYPASSED"`, `"DISABLED"`, `"UNSUPPORTED"`, `"NOT_READY"`, `"NOT_CONFIGURED"` or another status string |
| `code` | string | Room code |
| `scope` | string | `"required"` or `"all"`; empty when the gate is disabled |
| `loader` | string | Host loader |
| `mcVersion` | string | Host game version |
| `downloadable` | ModSyncEntry[] | Mods that can be auto-installed; omitted when empty |
| `incompatible` | ModSyncEntry[] | Incompatible mods; omitted when empty |
| `notfound` | ModSyncEntry[] | Mods not found; omitted when empty |
| `unresolvable` | line[] | `{key, args?}` display lines; omitted when empty |
| `versionDiff` | line[] | Display lines for skipped version conflicts, same shape; omitted when empty |
| `skipKeys` | string[] | Version-conflict keys; omitted when empty |
| `pendingNote` | object | Optional `{key, args?}` notice |
| `noteLevel` | int | Notice level, 0 normal, higher is more severe |
| `totalBytes` | int | Total bytes of `downloadable` |

### ModSyncEntry

| Field | Type | Meaning |
|---|---|---|
| `projectId` | string | Project id |
| `slug` | string | Project slug |
| `title` | string | Display title |
| `versionNumber` | string | Version number |
| `fileName` | string | File name |
| `url` | string | Download URL |
| `sha1` / `sha512` | string | Checksums |
| `iconUrl` | string | Icon URL |
| `size` | int | Size in bytes |
| `loaders` | string[] | Supported loaders |
| `gameVersions` | string[] | Supported game versions |
| `sourceKind` | string | `mr`, `cf` or `host`; omitted when empty |

A `line` object is `{key, args?}`. `key` is a localization key and can be displayed directly or mapped to text.

## room leave

No parameters. In a process with a session: closes the tunnel, calls `/room/leave`, emits `session:state` `{"state":"idle"}`, and returns:

```json
{"ok":true,"data":{"left":true}}
```

In a process without a session: `{"ok":true,"data":{"left":false}}`.

## room status

No parameters. Returns the current process's session snapshot:

```json
{"ok":true,"data":{"state":"idle","room":null}}
```

`state` is `idle`, `hosting` or `in_room`; `room` is a Room object when not `idle`. Other processes always return `idle`.

## room info

`--code <code>` (also accepts a single positional string or `--json {"code":"..."}`). Returns the public Room object.

## room update

Host session process only. Accepted fields (flags or `--json`): `name`, `category`, `visible` / `--public`, `password` (empty string clears the password). Only fields present in the request are forwarded.

Returns `{"ok":true,"data":{}}`. Returns `NO_SESSION` outside a host session; server errors pass through.

## room mods

`--code <code>`. Fetches the room's mod manifest. Example response:

```json
{"supported":true,"ready":true,"loader":"fabric","mcVersion":"1.20.1","protocolVersion":"modSync.v1","mods":[{"projectId":"...","title":"...","versionNumber":"...","fileName":"...","url":"...","sha1":"...","size":123}],"unknownMods":[{"fileName":"...","sha1":"...","size":123,"title":"..."}]}
```

`supported:false` means the host does not publish a manifest; `ready:false` means the manifest is not ready yet.

## lobby list

| Flag | Type | Default | Payload field | Notes |
|---|---|---|---|---|
| `--page` | int | `1` | `page` | Values ≤0 are treated as 1 |
| `--size` | int | `20` | `size` | Values ≤0 are treated as 20 |
| `--category` | string | empty | `category` | Category filter |
| `--loader` | string | empty | `loader` | Loader filter |
| `--search` | string | empty | `search` | Case-insensitive substring filter on room names for the fetched page |
| `--json` | object | — | optional `source` | `source` accepts `"voxlink"` or `"happylink"`; other values are not sent |

Returns:

```json
{"ok":true,"data":{"rooms":[{...}],"total":12,"page":1,"size":20}}
```

When `--search` is non-empty, `total` is the filtered count. Items in `rooms` contain the public Room fields.

## lobby categories

No parameters. Returns the server's category object mapping category ids to category data.

## settings get

No parameters. Returns the settings view:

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

Patches and saves `settings.json`, returning the same view as `settings get`.

| Flag | Type | Payload field | Notes |
|---|---|---|---|
| `--theme` | string | `theme` | `light` or `dark`; other values return `INVALID_PARAMS` |
| `--client-tag` | string | `clientTag` | Sanitized; more than 10 characters returns `INVALID_PARAMS` |
| `--relay-enabled` | bool | `relayEnabled` | Use `--relay-enabled=false` form |

Additional fields via `--json`:

| Field | Type | Notes |
|---|---|---|
| `language` | string | `auto` or a code from `languages`; invalid values are ignored |
| `autoUPnP` | bool | Automatic UPnP |
| `autoUpdate` | bool | Automatic update |
| `logUploadEnabled` | bool | Log upload toggle |
| `updatePromptAt` | string | Update prompt timestamp marker |

Unknown fields are ignored; `serverUrl` cannot be changed. Write failures return `IO`.

## relay status / relay list

No parameters. Return the server's relay status / relay node list JSON object.

## net stun

No parameters. Returns the server's public address object, including `ip` and `ipv6` when available.

## net ports

No parameters. Detects local listening Minecraft ports:

```json
{"ok":true,"data":{"ports":[{"port":25565,"pid":1234}]}}
```

Returns `DETECT_FAILED` when the platform restricts port discovery.

## ticket commands

Tickets are stored in local `tickets.json` (maximum 50 entries). Each record carries an access secret that never appears in CLI output.

| Command | Parameters | Returns |
|---|---|---|
| `ticket list` | none | `{tickets:[TicketSummary], unread:<int>}`, excluding deleted records |
| `ticket poll` | none | Polls the server for reply state of local tickets, updates the local store, returns the same shape as `ticket list` |
| `ticket submit` | `--text <description>` (payload field `description`), `--files <path,path>` | `{id}`. Empty text and files: `TICKET_EMPTY`; unreadable file: `INVALID_FILE`; attachments over 500 MB total: `TICKET_TOO_LARGE` |
| `ticket detail` | `--id <id>` (or a single positional string) | Server ticket detail object with `id` added; marks the ticket as viewed |
| `ticket reply` | `--id`, `--text`, `--files` | `{id}`; same error codes |
| `ticket retract` | `--id`, `--msg <message-id>` | `{id, msg}`; retracts the latest follow-up message sent from this device |
| `ticket viewed` | `--id` | `{ok:true}`; marks read locally and on the server |
| `ticket delete` | `--id` | `{id}`; deletes on the server and locally |

**TicketSummary**: `{id, timeMs, lastTimeMs, replyCount, hasUnread, deleted}`; times are Unix milliseconds.

**TicketDetail**:

| Field | Type | Meaning |
|---|---|---|
| `id` | string | Ticket id (added by the CLI) |
| `description` | string | Problem description |
| `time` | int | Creation time, Unix seconds |
| `attachments` | array | `[{name, size}]` |
| `messages` | array | `[{id, text, time, from, attachments}]`; `time` is Unix seconds; `from` is `"admin"`, `"me"` or another value |

Server ticket errors pass through: `TICKET_FORBIDDEN` (no local secret for the ticket), `TICKET_NOT_FOUND`, `BAD_RESPONSE`.

## modsync commands

Gate bypasses, skipped keys, pending notes and in-flight downloads are held in current-process memory. The Mods directory comes from persisted ModSync settings.

| Command | Parameters | Returns / notes |
|---|---|---|
| `modsync gate` | `--code`, `--scope required\|all` | Returns the ModSync gate object without joining |
| `modsync download` | `--code`, `--scope`, `--downloadTimeoutSec` (default 900) | Runs the gate, downloads `downloadable`, waits for the outcome. Returns `{gate, started:0}` when allowed or nothing is downloadable; otherwise `{gate, started:N, download:<DownloadResult>}`. Timeout returns `DOWNLOAD_TIMEOUT` and cancels the download. With `--events ndjson`, progress events are emitted while waiting and the process stays alive after the result until signalled |
| `modsync state` | none | `{running:bool, abort:bool, elapsedMs?, last?:<DownloadResult>}` |
| `modsync wait` | `--timeout-sec` (default 900) | Waits for the current process's download: `{download:<DownloadResult>}`; timeout returns `DOWNLOAD_TIMEOUT` |
| `modsync cancel` | none | `{cancelling:true}`; cancels the current process's download |
| `modsync bypass` | `--code` (or positional) | `{bypassed:true}`; records a skip for this room code |
| `modsync clear` | `--code` (or positional) | `{cleared:true}`; clears gate state for this room code |
| `modsync skipped` | `--keys k1,k2` | `{skipped:<count>}`; records version-conflict keys as allowed |
| `modsync note` | none | `{note:{"level":<int>,"key":"..."} \| null}`; takes and clears the pending notice |
| `modsync host-status` | none | `{configured, loader, mcVersion, modsDir?, cacheFile?, publishOn?, joinCheckOn?, required?<int>, all?<int>, jarCount?, error?}`; `required`/`all` are mod counts |
| `modsync rebuild` | none | `{queued:true}`; rebuilds the host manifest cache asynchronously. Returns `NOT_CONFIGURED` without a Mods directory |
| `modsync settings` | none | Settings view with `configured`, `instances`, `activeInstance`, `joinRequiredModsCheck`, `hostModSyncPublish`, `modsDir`, `loader`, `mcVersion`, `cacheFile` |
| `modsync settings save` | — | Exits with code 2 (see [CLI basics](cli.md)) |
| `ui serve` | `--port`, `--portfile`, `--token` | Starts the built-in local web UI on `127.0.0.1` for mobile shells. `--port 0` picks a free port; `--portfile <path>` writes `{"port":<int>,"token":"<hex>"}` after binding |

**ModSync settings view example**:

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

| Case | Shape |
|---|---|
| Done | `{"outcome":"done","downloaded":<int>,"restart":true,"restartKeys":[{"key":"...","args":["<n>"]},{"key":"..."}]}` |
| Failed | `{"outcome":"failed","downloaded":<int>,"note":{"key":"...","args":[...]},"hint"?:{"key":"..."}}` |
| Cancelled | `{"outcome":"cancelled","note":{"key":"..."},"downloaded":<int>}` |

`restart:true` means Minecraft must be restarted for the downloaded mods to load. `restartKeys`, `note` and `hint` are localization keys.