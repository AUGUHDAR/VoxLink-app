# Android integration

## Sidecar binary

Release assets `VoxLink-CLI-android-arm64` and `VoxLink-CLI-android-armv7a` are the same Rust CLI, built for Android as PIE executables. They are not JNI libraries: do not call `System.loadLibrary`. The official APK ships the arm64 file as `lib/arm64-v8a/libvoxlink.so`.

To bundle it in your own launcher:

1. Put the binary at `app/src/main/jniLibs/<abi>/libvoxlink.so` (file name must match `lib*.so`).
2. Keep `packaging { jniLibs { useLegacyPackaging = true } }` in Gradle and `android:extractNativeLibs="true"` in the manifest. Without them Android does not extract the file into `nativeLibraryDir` as an executable.
3. Run it from `applicationInfo.nativeLibraryDir`:

```java
ProcessBuilder pb = new ProcessBuilder(
    new File(getApplicationInfo().nativeLibraryDir, "libvoxlink.so").getAbsolutePath(),
    "room", "join", "--code", "ABC234", "--events", "ndjson", "--timeout", "0");
pb.environment().put("VOXLINK_HOME", getFilesDir().getAbsolutePath());
pb.environment().put("VOXLINK_EXT_ROOT", Environment.getExternalStorageDirectory().getAbsolutePath());
pb.environment().put("VOXLINK_MODS_DIR", myMinecraftDir + "/mods"); // optional
pb.redirectErrorStream(true);
Process process = pb.start();
```

Read the process stdout continuously (merge stderr or drain it in another thread); a full pipe blocks the engine. The output format, commands, envelopes and events are identical to desktop CLI; see [CLI reference](cli.md) and [Events reference](events.md). For hosting, use `room create --name ... --port <game port> ... --events ndjson --timeout 0` and display `data.code`; for joining, use `room join --code ...`.

### Environment variables

| Variable | Purpose |
|---|---|
| `VOXLINK_HOME` | Data directory: `settings.json`, tickets, logs, ModSync cache. Set it to your app's `filesDir`; otherwise it uses a shared default location. |
| `VOXLINK_EXT_ROOT` | Root allowed for directory browsing and instance detection; usually `Environment.getExternalStorageDirectory()`. Empty disables external browsing. |
| `VOXLINK_MODS_DIR` | Direct mods directory override. |
| `VOXLINK_CLIENT_TYPE` | Value attached to uploaded logs; CLI defaults to `cli`. Useful for telling your launcher apart in server diagnostics. |

Because the engine is a child of your app it runs under your UID, so it can read your own `Android/data/<package>` without storage permissions. It cannot read another app's `Android/data/<package>`. Public storage works through `VOXLINK_EXT_ROOT`.

### Android limits

- `/proc/net` is restricted by UID. `net ports` returns `DETECT_FAILED`; when hosting from a phone, require the user to type the game port (FCL shows it when opening a world to LAN).
- The official APK is Android 8.0+ and `arm64-v8a` only; the armv7a CLI asset is available for 32-bit launchers.
- In-app self-update (`ApplyUpdate` / `StartUpdateDownload`) is not supported on Android; `CheckUpdate` returns text.
- If the engine process is killed without SIGINT, the room closes after the server heartbeat TTL (about five minutes). Keep the child alive while in a room.

## Local HTTP and WebSocket API (`ui serve`)

Run the CLI as:

```
libvoxlink.so ui serve --portfile /path/to/voxlink.port
```

Options: `--port` (default `0`, random loopback port), `--token` (default random 32 hex chars), `--portfile` (writes `{"port":12345,"token":"..."}` atomically after binding). It binds `127.0.0.1` only. Ready line goes to stderr:

```
VoxLink UI 已就绪: http://127.0.0.1:12345/?token=<token>
```

stdout still carries the command envelope/events. Stop with Ctrl+C/SIGINT; the final envelope is `{"ok":true,"data":{"stopped":true}}`.

### Auth

All `/api/*` and `/ws` requests require the token, either as `?token=...` or header `X-VoxLink-Token: <token>`. Missing or wrong token returns HTTP 401 with:

```json
{"ok":false,"error":"UNAUTHORIZED","code":"UNAUTHORIZED","message":"缺少或错误的访问令牌"}
```

`/` and static files are served without a token (the embedded mobile UI reads `?token=` and stores it). Never expose the server beyond loopback.

### Endpoints

- `POST /api/{method}`: body is the method parameter. Most methods take a JSON object; string/array methods follow the rule below. Response is always an envelope JSON object (`200` unless transport/auth error). Unknown method returns `NO_SUCH_METHOD`.
- `GET /api/lang?token=...&code=<code>`: returns `{ok:true,data:{code,strings}}` for the resolved language pack.
- `POST /api/upload?token=...`: multipart with field `file` (max 200 MB). Saves into `<VOXLINK_HOME>/attachments` and returns `{ok:true,data:{path,name}}`. Used for ticket attachments.
- `GET /ws?token=...`: WebSocket, server pushes `{event,data,ts}` text frames; incoming messages are ignored (close ends it).
- `GET /`: embedded `frontend-mobile/dist` static files.

### Methods

| Group | Methods |
|---|---|
| Settings / language | `GetSettings`, `SaveSettings`, `GetLangPack` |
| Lobby / room info | `GetCategories`, `ListRooms`, `RoomInfo`, `RelayStatus`, `RelayList`, `GetStun`, `DetectMcPorts`, `GetRoomMods` |
| Session | `GetSessionState`, `GetConnState`, `CreateRoom`, `JoinRoom`, `LeaveRoom`, `SendRoomUpdate` |
| Tickets / feedback / logs | `TicketList`, `TicketPoll`, `TicketSubmit`, `TicketDetail`, `TicketReply`, `TicketRetract`, `TicketViewed`, `TicketDelete`, `FeedbackSubmit`, `LogUploadStatus`, `LogUploadSetEnabled` |
| ModSync | `GetModSyncSettings`, `SaveModSyncSettings`, `InferInstanceFromDir`, `ModSyncGate`, `ModSyncBypass`, `ModSyncClearGate`, `ModSyncMarkSkipped`, `ModSyncTakePendingNote`, `ModSyncDownload`, `ModSyncCancelDownload`, `ModSyncDownloadState`, `ModSyncHostStatus`, `ModSyncRebuild` |
| Updates | `CheckUpdate`, `GetUpdateState`, `StartUpdateDownload`, `ApplyUpdate`, `AutoUpdateOnBoot`, `RememberUpdateChoice` |
| Files | `FsList` |

Notes on the important ones:

- **Body shape**: send a JSON object for object methods. For single-string methods (`RoomInfo`, `ModSyncBypass`, `ModSyncClearGate`, `FsList` path, `RememberUpdateChoice`), either a JSON string, raw text, or `{"code":"..."}` / `{"path":"..."}` works where supported. Multi-argument methods such as `RememberUpdateChoice` accept `["later","1.0.4"]`, `{"choice":"later","version":"1.0.4"}`, or `"later"`.
- `GetSessionState` returns `{state, room}`; `GetConnState` returns the current `conn:state` object.
- `CreateRoom`: JSON body uses camelCase request fields: `name` (required), `hostPort` (required, listening local TCP port), and optional `password`, `category`, `visible`, `loader`, `gameVersion`, `clientTag`, `maxPlayers`, `authType`, `protocolVersion`, `peerPort`. Returns `{code, hostToken, name, hostIp, hostPort, expiresIn}`.
- `JoinRoom`: JSON body `{code, password?, gameVersion?}`. Unlike `room join --modsync`, HTTP `JoinRoom` does not run the ModSync gate. Call `ModSyncGate` first (or use the CLI) if you need the gate. Returns `{clientToken, clientId, room}`.
- `LeaveRoom`: no body needed; returns `{left: bool}`.
- `SendRoomUpdate`: body `{name?, category?, visible?, password?}` (empty password clears).
- `ListRooms`: `{page, size, category, loader, source?, search}`; `source` only accepts `voxlink` or `happylink`. Returns `{rooms,total}`.
- `GetSettings` / `SaveSettings`: same fields as CLI `settings get/save`; `SaveSettings` takes an object patch and returns the saved view.
- `FsList`: body `{"path":"..."}` or raw path. Allowed roots are `VOXLINK_EXT_ROOT`, `VOXLINK_HOME` and the user's home directory. Empty path returns `{path:"", parent:"", roots, entries:[]}`; directories list entries `{name,path,isDir,size?}` sorted directories first.
- ModSync: `ModSyncGate` takes `{code, scope?}`; `ModSyncBypass` / `ModSyncClearGate` take `{code}` or a string; `ModSyncMarkSkipped` takes a JSON array of keys; `ModSyncDownload` takes `{entries:[...]}`; the rest mirror CLI `modsync` results.
- `AutoUpdateOnBoot` / `RememberUpdateChoice`: boot check returns `{prompt, version, info}`; `RememberUpdateChoice` stores `updatePromptAt` as `later` or `skip:<version>`.
- The web frontend also uses `SelectDirectory`, `SelectModsDir`, `TicketPickFiles` and `OpenInBrowser`, but those are client-side shims (browser file input / `window.open`), not server methods.

### Building your own Android UI / overlay

Your own UI should run `ui serve` in a child process (same UID), read the portfile or ready URL, and call the loopback API. For an in-game overlay, your app needs its own foreground service and `SYSTEM_ALERT_WINDOW` permission; the official app's overlay simply calls `GetSessionState`, `CreateRoom`, `JoinRoom`, `LeaveRoom` and listens on `/ws`. The local API is only reachable inside your app's process namespace on `127.0.0.1`.