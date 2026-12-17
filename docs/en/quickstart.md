# Quick start

Published binaries are named `VoxLink-CLI-<os>-<arch>` (`.exe` on Windows, zipped copy alongside). A local `cargo build -p voxlink-cli --release` produces `voxlink`.

## Host a room

`--port` is the TCP port the game is already listening on. Open the world to LAN or start the server first. The port must accept connections on `127.0.0.1`, between 1024 and 65535.

```
VoxLink-CLI-windows-amd64-v1.0.3.exe room create ^
  --name "My Server" --port 25565 ^
  --client-tag MyLauncher ^
  --events ndjson --timeout 0
```

stdout is one JSON object per line. Command results have `ok`; events have `event`. The two can interleave, so check each line's fields instead of relying on line order.

```json
{"data":{"code":"ABC234","expiresIn":300,"hostIp":"...","hostPort":25565,"hostToken":"...","name":"My Server"},"ok":true}
{"event":"session:state","room":{"code":"ABC234","isHost":true},"state":"hosting","ts":1730000000000}
```

Show `data.code` to the user. Keep the process running as long as the room should exist. Stop it with Ctrl+C/SIGINT so it can send `/room/leave`; if it is killed, the room stays up until the server heartbeat expires (about five minutes).

## Join a room

```
VoxLink-CLI-windows-amd64-v1.0.3.exe room join --code ABC234 --events ndjson --timeout 0
```

`--modsync` defaults to `gate`. When required mods differ, the command still returns `ok:true`:

```json
{"data":{"gate":{...},"joined":false,"next":["apply","skip","off"],"reason":"MODSYNC_CHOOSE"},"ok":true}
```

Show the `gate` partitions to the user and rerun with `--modsync apply` (download what can be auto-installed, then join), `--modsync skip` (skip ModSync for this room and join), or `--modsync off` (no check at all).

Once the tunnel is up you get a `conn:state` event with `status:"success"`. Its `address` (for example `127.0.0.1:51234`) is what the user puts into the game's server address field. `phase` may start as `p2p`, fall back to `prelay`/`turn`, and later switch back to `direct` if direct punching succeeds. Always use the newest `address`.

## Check the version

Read `--version` or `describe --json` at runtime instead of hardcoding the command table. `describe --json` returns `protocolVersion` (currently `7`), `capabilities`, `commands` with parameter metadata, and `knownDefects`. If the value is missing or higher than you support, treat it as incompatible and tell the user to update.

More on flags and output: [CLI basics](cli.md). Full command list: [Commands](commands.md).