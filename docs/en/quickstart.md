# Quick start

## Check the binary

Release files are named `VoxLink-CLI-<os>-<arch>` (`.exe` on Windows, with a zipped copy alongside). A local `cargo build -p voxlink-cli --release` produces `voxlink`.

Run it once with `--version` or `describe --json` and check `protocolVersion` (currently `7`). If it is missing or higher than your launcher supports, refuse to continue and tell the user to update. Do not hardcode the command table; `describe --json` lists every command, flag, field name, type and default.

## Host a room

`--port` is the TCP port the game is already listening on. Open the world to LAN or start the server first. The port must accept connections on `127.0.0.1` and be in `1024`–`65535`.

```
VoxLink-CLI-windows-amd64-v1.0.3.exe room create ^
  --name "My Server" --port 25565 ^
  --client-tag MyLauncher ^
  --events ndjson --timeout 0
```

stdout is one JSON object per line. Command results have `ok`; events have `event`. The two can interleave, so decide by each line's fields, not by line number.

```json
{"data":{"code":"ABC234","expiresIn":300,"hostPort":25565,"hostIp":"203.0.113.5","hostToken":"...","name":"My Server"},"ok":true}
{"event":"session:state","room":{"code":"ABC234","isHost":true,"name":"My Server","hostPort":25565,...},"state":"hosting","ts":1730000000000}
```

Show `data.code` to the user. Keep the process alive as long as the room should stay open. To close it, send SIGINT/Ctrl+C; the CLI calls `/room/leave` and exits. If it is killed, the room stays on the server until the heartbeat TTL expires (about 5 minutes).

The connection status arrives as `conn:state` events. `phase` is `p2p`, `direct`, `prelay`, `turn` or `fed`; `status` is `trying`, `success`, `failed` or `idle`. For a host the tunnel is normally ready when `status` is `success`. For a guest, show the user the `address` from the newest `success` event (see below).

## Join a room

```
VoxLink-CLI-windows-amd64-v1.0.3.exe room join --code ABC234 --events ndjson --timeout 0
```

`--modsync` defaults to `gate`. When required mods are missing or incompatible, the command returns `ok:true` with `joined:false` instead of joining:

```json
{
  "data": {
    "joined": false,
    "reason": "MODSYNC_CHOOSE",
    "gate": {
      "allowed": false,
      "action": "choose",
      "outcome": "MANIFEST",
      "code": "ABC234",
      "scope": "required",
      "loader": "fabric",
      "mcVersion": "1.20.1",
      "downloadable": [{"projectId":"...","title":"...","fileName":"...","versionNumber":"...","size":1024,...}],
      "incompatible": [],
      "notfound": [],
      "totalBytes": 1024,
      "noteLevel": 0
    },
    "next": [
      "room join --code=ABC234 --modsync=apply",
      "room join --code=ABC234 --modsync=skip",
      "modsync download --code=ABC234"
    ]
  },
  "ok": true
}
```

Show the non-empty partitions to the user and act on their choice:

- `--modsync apply`: download the `downloadable` entries (with progress events), then join if the download finishes with `outcome:"done"`. If there is nothing downloadable it returns `NOTHING_DOWNLOADABLE`; if the wait limit (`--downloadTimeoutSec`, default 900) expires it returns `DOWNLOAD_TIMEOUT` and cancels the download.
- `--modsync skip`: mark this room as bypassed and join without installing anything.
- `--modsync off`: skip the check entirely and join.

On a successful join the result contains `clientToken`, `clientId` and `room`:

```json
{"data":{"clientId":"...","clientToken":"...","room":{"code":"ABC234","isHost":false,"name":"My Server",...}},"ok":true}
```

Then read `conn:state`. When `status` is `success`, `address` (for example `127.0.0.1:51234`) is what the user enters as the server address in the game. `phase` may start as `p2p`, fall back to `prelay`/`turn`, and later switch back to `direct` if direct punching succeeds; always use the `address` from the newest `success` event.

## One-shot commands

Commands other than a live session can be run as separate short-lived processes while the session child is running:

```
VoxLink-CLI-windows-amd64-v1.0.3.exe lobby list --page 1 --size 20 --json '{"source":"voxlink"}'
VoxLink-CLI-windows-amd64-v1.0.3.exe settings get
VoxLink-CLI-windows-amd64-v1.0.3.exe ticket list
```

Do **not** pass `--events ndjson` to these unless you want the process to stay alive: `--events ndjson` makes every command wait for SIGINT/timeout after printing its result.

## Environment and files

| Item | Default / meaning |
|---|---|
| `VOXLINK_HOME` | Data directory. Default: `%APPDATA%\VoxLinkApp` on Windows, `~/Library/Application Support/VoxLinkApp` on macOS, `~/.config/VoxLinkApp` on Linux, `~/VoxLinkApp` if no config dir, otherwise `.`. Set it to a launcher-owned directory to isolate settings. |
| `<VOXLINK_HOME>/settings.json` | App settings read/written by `settings get` / `settings save`. |
| `<VOXLINK_HOME>/tickets.json` | Local ticket list and access secrets used by `ticket *`. |
| `<VOXLINK_HOME>/logs/` | Appended connection logs (`net:log`). |
| `VOXLINK_CLIENT_TYPE` | Client type attached to log uploads. CLI defaults it to `cli`; set your launcher name before starting. |

Next: [CLI basics](cli.md) for exact flags and output rules, or [Commands](commands.md) for every command.