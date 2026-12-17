# Commands

Use `describe --json` for exact parameter metadata. Flag names and result fields below.

## Room

| Command | Parameters / behaviour |
|---|---|
| `room create` | `--name` (required), `--port` (default `25565`, must be listening on `127.0.0.1`, 1024–65535), `--password`, `--category` (`other`), `--loader` (`unknown`), `--game-version` (`unknown`), `--public` (`true`), `--client-tag` (≤10 chars). Data: `code`, `hostToken`, `name`, `hostIp`, `hostPort`, `expiresIn`. Emits `session:state` `hosting`. |
| `room join` | `--code` (6 chars, or `HL` + 5 alnum for Happy Link rooms), `--password`, `--modsync` (`gate`\|`apply`\|`skip`\|`off`, default `gate`), `--downloadTimeoutSec` (default `900`). Raw join data: `clientToken`, `clientId`, `room`. Gate failures return `joined:false` with `reason`. |
| `room leave` | Returns `{left:true}`, or `{left:false}` if this process has no session. |
| `room status` | Returns `{state, room}` where `state` is `idle` / `hosting` / `in_room`. |
| `room info` | `--code`; public room info. |
| `room update` | `--name`, `--category`, `--public`, `--password` (empty string clears the password). |
| `room mods` | `--code`; fetch a room's mod manifest. |

`room join --modsync gate` returns `reason:"MODSYNC_CHOOSE"` with `gate` containing `allowed`, `action`, `outcome`, `code`, `scope`, `loader`, `mcVersion`, `downloadable`, `incompatible`, `notfound`, `unresolvable`, `versionDiff`, `skipKeys`, `totalBytes`, `pendingNote`, `noteLevel` (empty partitions omitted). `--modsync apply` downloads `downloadable`, waits for the final `download.outcome == "done"`, then joins; otherwise it returns `MODSYNC_DOWNLOAD_NOT_DONE` or `DOWNLOAD_TIMEOUT`.

## Lobby, settings, relay, network

- `lobby list`: `--page` (1), `--size` (20), `--category`, `--loader`, `--search`. Returns `{rooms,total}`. `search` filters the fetched page locally by room name.
- `lobby categories`: available categories.
- `settings get`: returns `serverUrl`, `theme`, `language`, `languages`, `version`, `clientTag`, `relayEnabled`, `autoUPnP`, `autoUpdate`, `logUploadEnabled`.
- `settings save`: `--theme` (`light`\|`dark`), `--client-tag`, `--relay-enabled` (`true`\|`false`), plus `--json` for other patch fields. `serverUrl` cannot be changed; `language` accepts `auto` or a code from `settings get`'s `languages`. Returns the saved view.
- `relay status`, `relay list`: relay availability and node list.
- `net stun`: public IP/NAT view from the server.
- `net ports`: local listening game ports (may return `DETECT_FAILED` when the OS restricts port discovery; let the user enter the port).

## Tickets

`ticket list`, `ticket poll`, `ticket submit` (`--text`, `--files` comma separated), `ticket detail --id`, `ticket reply` (`--id`, `--text`, `--files`), `ticket retract` (`--id`, `--msg`), `ticket viewed --id`, `ticket delete --id`.

## ModSync

`modsync gate` (`--code`, `--scope` `required|all`), `modsync download` (`--code`, `--scope`, `--downloadTimeoutSec`), `modsync state`, `modsync wait --timeout-sec`, `modsync cancel`, `modsync bypass --code`, `modsync clear --code`, `modsync skipped --keys k1,k2`, `modsync note`, `modsync host-status`, `modsync rebuild`, `modsync settings`.

`modsync settings save` is listed for compatibility but unreachable by design: two-word lookup matches `modsync settings` and rejects `save` as an extra positional argument (exit 2). It is marked in `describe --json` under `knownDefects`; do not integrate against it.