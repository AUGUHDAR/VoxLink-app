# Quick start

## Check the binary

Release files are named `VoxLink-CLI-<os>-<arch>` (`.exe` on Windows, with a zipped copy alongside).

Before first use, run `--version` or `describe --json` and confirm that `protocolVersion` (currently `7`) is present and supported. `describe --json` is the source of truth for available commands and parameters.

```
VoxLink-CLI-windows-amd64-v1.0.3.exe --version
```

## Host a room

Start the Minecraft server or open the world to LAN and note the listening TCP port. Pass that port to `--port`. It must accept connections on `127.0.0.1` and be between `1024` and `65535`.

```
VoxLink-CLI-windows-amd64-v1.0.3.exe room create ^
  --name "My Server" --port 25565 ^
  --client-tag MyClient ^
  --events ndjson --timeout 0
```

stdout contains one JSON object per line. Result envelopes contain `ok`; events contain `event`. Both types interleave and are distinguished by their fields.

Result envelope:

```json
{"data":{"code":"ABC234","expiresIn":300,"hostPort":25565,"hostIp":"203.0.113.5","hostToken":"...","name":"My Server"},"ok":true}
```

Room event:

```json
{"event":"session:state","room":{"code":"ABC234","isHost":true,"name":"My Server","hostPort":25565},"state":"hosting","ts":1730000000000}
```

`data.code` is the 6-character room code. The room stays active while the process runs. SIGINT/Ctrl+C makes the process call `/room/leave` and exit.

Connection progress is reported through `conn:state` events:

```json
{"event":"conn:state","address":"127.0.0.1:51234","detail":"","phase":"direct","status":"success","ts":1730000001200}
```

`phase` is `p2p`, `direct`, `prelay`, `turn` or `fed`. `status` is `trying`, `success`, `failed` or `idle`. When `status` is `success`, `address` is the local tunnel address.

## Join a room

```
VoxLink-CLI-windows-amd64-v1.0.3.exe room join --code ABC234 --events ndjson --timeout 0
```

`--modsync` defaults to `gate`. When required mods are missing or incompatible, the command returns `ok:true` with `joined:false`:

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
      "downloadable": [{"projectId":"...","title":"...","fileName":"...","versionNumber":"...","size":1024}],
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

The `--modsync` value selects what happens next:

- `apply`: downloads the `downloadable` entries and joins once the outcome is `done`. Returns `NOTHING_DOWNLOADABLE` when there is nothing to download, and `DOWNLOAD_TIMEOUT` (cancelling the download) after `--downloadTimeoutSec`, default 900 seconds.
- `skip`: records a skip for this room code and joins immediately.
- `off`: joins without running the ModSync gate.

Successful join result:

```json
{"data":{"clientId":"...","clientToken":"...","room":{"code":"ABC234","isHost":false,"name":"My Server","hostIp":"...","hostPort":25565}},"ok":true}
```

The process then emits `session:state` (`state:"in_room"`) followed by `conn:state` events. When `conn:state.status` is `success`, `address` is the local tunnel address. If direct punching fails, `phase` changes to `prelay` or `turn`; if direct punching succeeds later, another `phase:"direct"`, `status:"success"` event is emitted. The newest `success` event carries the current address.

## Other commands

These commands can run in separate processes while a session process is active:

```
VoxLink-CLI-windows-amd64-v1.0.3.exe lobby list --page 1 --size 20 --json '{"source":"voxlink"}'
VoxLink-CLI-windows-amd64-v1.0.3.exe settings get
VoxLink-CLI-windows-amd64-v1.0.3.exe ticket list
```

`--events ndjson` applies to every command: with it, the process stays alive after printing the result envelope until SIGINT or `--timeout`.

## Data directory and environment

| Item | Description |
|---|---|
| `VOXLINK_HOME` | Data directory. Defaults: `%APPDATA%\VoxLinkApp` on Windows, `~/Library/Application Support/VoxLinkApp` on macOS, `~/.config/VoxLinkApp` on Linux; falls back to `~/VoxLinkApp`, then `.` |
| `<VOXLINK_HOME>/settings.json` | Settings read and written by `settings get` / `settings save` |
| `<VOXLINK_HOME>/tickets.json` | Local ticket records and access secrets used by `ticket *` |
| `<VOXLINK_HOME>/logs/` | Appended connection logs |
| `VOXLINK_CLIENT_TYPE` | Client type included in log uploads; defaults to `cli` |

See [CLI basics](cli.md) for flags and output rules, and [Commands](commands.md) for the complete command list.