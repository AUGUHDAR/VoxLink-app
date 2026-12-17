# Quick start

## Choose a surface

- Desktop launcher or script: use the CLI binary (`VoxLink-CLI-<os>-<arch>` in releases; `voxlink` when built locally).
- Android launcher: package `VoxLink-CLI-android-arm64` as `jniLibs/arm64-v8a/libvoxlink.so` and start it with `ProcessBuilder`. See [Android integration](android.md).
- Own UI in the same process/app: run `ui serve` and use the loopback HTTP/WS API described in [Android integration](android.md).

## Host a room

`--port` is the local TCP port your game is listening on. Open the world to LAN or start the server first. The port must be listening on `127.0.0.1` and between 1024 and 65535.

```
VoxLink-CLI-windows-amd64-v1.0.3.exe room create ^
  --name "My Server" --port 25565 ^
  --client-tag MyLauncher ^
  --events ndjson --timeout 0
```

Stdout is line-oriented JSON. The command result carries `ok`; events carry `event`. They can interleave, so parse each line and branch on which key is present instead of relying on line order:

```json
{"data":{"code":"ABC234","expiresIn":300,"hostIp":"...","hostPort":25565,"hostToken":"...","name":"My Server"},"ok":true}
{"event":"session:state","room":{"code":"ABC234","isHost":true},"state":"hosting","ts":1730000000000}
```

Show `data.code` to the user. Keep this process alive for the whole session. To leave, send Ctrl+C/SIGINT so the process can send `/room/leave`; if it is killed hard, the room stays until its heartbeat expires (about five minutes).

## Join a room

```
VoxLink-CLI-windows-amd64-v1.0.3.exe room join --code ABC234 --events ndjson --timeout 0
```

`--modsync` defaults to `gate`. If required mods are missing, the command still returns `ok:true` with:

```json
{"data":{"gate":{...},"joined":false,"next":[...],"reason":"MODSYNC_CHOOSE"},"ok":true}
```

Show the gate partitions, then rerun with `--modsync apply` (download what can be installed and join when it finishes), `--modsync skip` (mark this room as skipped and join), or `--modsync off` (skip the check completely).

When the tunnel is up you get a `conn:state` event with `"status":"success"` and an `address` such as `127.0.0.1:51234`. Put that into the game's server list. `phase` may start as `p2p`, fall back to `prelay`/`turn`, and later switch back to `direct`; keep using the latest `address` from `conn:state`.

## Android launcher minimum

```java
ProcessBuilder pb = new ProcessBuilder(
    new File(getApplicationInfo().nativeLibraryDir, "libvoxlink.so").getAbsolutePath(),
    "room", "join", "--code", "ABC234", "--events", "ndjson", "--timeout", "0");
pb.environment().put("VOXLINK_HOME", getFilesDir().getAbsolutePath());
pb.environment().put("VOXLINK_EXT_ROOT", Environment.getExternalStorageDirectory().getAbsolutePath());
pb.redirectErrorStream(true);
Process process = pb.start();
```

Read stdout continuously; also consume stderr or merge it, otherwise a full pipe can block the engine. See [Android integration](android.md) for packaging and environment details.

## Version checks

Use `--version` or `describe --json` at runtime instead of hardcoding command lists. `describe --json` returns `protocolVersion` (currently `7`), `capabilities`, `commands` with parameter metadata, and `knownDefects`. Treat an unknown or larger `protocolVersion` as incompatible and prompt the user to update the CLI binary.

Need to build the binary yourself? See the end of [Engineering conventions](engineering.md).