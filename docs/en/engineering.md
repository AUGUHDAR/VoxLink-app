# Engineering conventions

For people changing VoxLink App itself. Integration documentation starts at [README](README.md).

## Repository layout

One Rust core (`voxlink-core`) with three shells:

- **Desktop**: Tauri 2 in `app/rust/desktop/src-tauri`; UI is hand-written HTML/CSS/JS in `app/rust/desktop/frontend/` (no npm build). `bridge_call` forwards calls to core; Tauri events forward `EventBus` events.
- **CLI**: `app/rust/desktop/crates/voxlink-cli`, binary `voxlink`, no GUI deps. Command table lives in `commands.rs`; `exec.rs` dispatches; `output.rs` formats envelopes/NDJSON and exit codes.
- **Android**: `app/rust/android/platforms` Kotlin project. The Rust CLI is cross-compiled and renamed `libvoxlink.so`, run as `ui serve`; WebView loads the embedded mobile frontend from `ui_server`; `OverlayService` calls the same loopback HTTP API.

Old Go/Wails code in `app/legacy-go/` is disabled, reference only.

```text
app/rust/desktop/
├── crates/voxlink-core/src/   # core + ui_server + events + protocol + session + modsync ...
├── crates/voxlink-cli/src/    # commands.rs, exec.rs, output.rs, modsync.rs, ui.rs, settings.rs
├── src-tauri/                 # commands.rs (dispatch), capabilities/default.json, tauri.conf.json
├── frontend/                  # desktop HTML/CSS/JS
├── frontend-mobile/dist/      # mobile HTML/CSS/JS embedded by ui_server (RustEmbed)
└── lang/                      # 13 language JSON files
```

Protocol constants live in `voxlink-core/src/lib.rs`: `APP_VERSION`, `CLIENT_PROTOCOL_VERSION = 7`, `DEFAULT_SERVER_URL`.

## Core map

`ServiceState` in `service.rs` wires `Lobby`, `ApiClient`, `LogUploadManager`, `UpdateManager`, `ModSyncService`, `EventBus`, `SessionCoordinator`, `ConnState` and the transport hooks.

- `session/` and `engine/`: create/join/leave, signaling (WS with HTTP polling fallback), heartbeat, connection engine, host responses, port bridging.
- `protocol/`, `transport/`, `punch*.rs`: STUN/NAT probe, punch auth, TURN client, RUDP messages, reliable UDP transport, punch strategies.
- `relay/`, `net/`, `fed/`: in-room and lobby relay candidates, auto relay scheduling, path upgrade, local port bridge, UPnP, Happy Link tunnels.
- `lobby.rs`, `api.rs`, `modsync/`, `overlay/`, `update.rs`, `ticket.rs`, `feedback.rs`, `logfile.rs`, `logupload.rs`, `settings.rs`, `language.rs`, `platform.rs`: server API and product features.
- `ui_server.rs`: axum server on `127.0.0.1`; embeds `frontend-mobile/dist`; routes `/api/{method}`, `/api/lang`, `/api/upload`, `/ws`; token auth; static fallback.

Connection flow: STUN probe/NAT classification → punch attempts (`p2p`) → direct bridge (`direct`) or fallback TURN/peer relay (`prelay`/`turn`) → background punching upgrades back to `direct`. Game traffic runs on the reliable UDP transport. Signaling only exchanges addresses.

## Contracts and conventions

**Envelope**: `{ok:true,data}` or `{ok:false,error,code,message}`; `code` is machine-readable, `message` human-readable. CLI normalizes keys to sorted order with Go-style HTML escaping to stay byte-compatible with old releases; preserve that when touching `output.rs`.

**Events**: `EventBus` is a 1024-capacity broadcast. Core publishes `session:state`, `conn:state`, `signal`, `net:log`, `modsync:*`, `log:uploaded`, `update:*`. CLI NDJSON flattens object `data`; `/ws` wraps `{event,data,ts}`; desktop emits Tauri events by name. `ui_server` token accepts query `?token=` or `X-VoxLink-Token`; `/api/{method}` returns `NO_SUCH_METHOD` for unknown names.

**CLI compatibility**: `commands.rs` closely mirrors the old Go CLI/launcher contract (flag parsing, two-word lookup, defaults, error codes, `describe --json` fields, `knownDefects`). Don't silently fix known quirks without updating `describe` and launcher expectations.

**Desktop pitfalls**:
- `event.listen` needs capability permission. Keep `"core:default"` for window `main` in `src-tauri/capabilities/default.json` and `"default"` in `tauri.conf.json` `capabilities`. Without it all backend events are rejected and the UI looks stuck.
- Frontend bridge often passes parameters as JSON strings; `dispatch` must unwrap with `parse_json_argument` (same as `ui_server`'s `serde_json::from_str(body)`), otherwise one side breaks with `INVALID_PARAMS`.
- Multi-argument methods arrive as arrays; `mobile-shim.js` serializes arrays when `args.length > 1`. `RememberUpdateChoice` accepts array/object/string and stores `updatePromptAt` as `later` or `skip:<version>`.
- `commands.rs::dispatch` and `ui_server.rs::api_output` must stay aligned for shared methods. Desktop-only: window control, native file/dir dialogs, drop parsing. Mobile replaces dialogs with `FsList` and file inputs.
- Closing the window runs `shutdown(&business)` before exit.

**Frontend copies**: `frontend/` and `frontend-mobile/dist/` are separate copies. Sync shared JS/CSS both ways; mobile-only files are `mobile-shim.js`, `mobile-layout.css`, `index.html`, `update.js`. New JS files must be added to both `index.html` files in order; shim scripts load before `core.js`. Language JSON lives in `app/rust/desktop/lang/` (13 packs), flattened with dot keys.

**Android pitfalls**:
- `VoxLinkService` starts `nativeLibraryDir/libvoxlink.so ui serve --portfile <filesDir>/voxlink.port`, sets `VOXLINK_HOME`, `VOXLINK_EXT_ROOT`, logs engine output to logcat tag `VoxLink`, waits up to 10 s for `voxlink.port`.
- Keep PIE, `lib*.so` naming, `jniLibs/`, `useLegacyPackaging = true` and `extractNativeLibs="true"`. NDK r26 output is 4 KB aligned; add `-Wl,-z,max-page-size=16384` or NDK r27+ for 16 KB page devices.
- `MainActivity` WebView loads `http://127.0.0.1:<port>/?token=...`, exposes `window.VoxLinkNative`; `mobile-shim.js` maps `window.go.main.App` to `POST /api/{method}` and `EventsOn` to `/ws?token=...`.
- `OverlayService` is a `specialUse` foreground service sharing `EngineHolder`; both services use `stopWithTask="false"`.
- `/proc/net` is UID-restricted (`DETECT_FAILED`); `Android/data/<other package>` is unreadable; in-app update is disabled.

## Change checklist

**Adding or changing a backend method**
1. Implement in `voxlink-core` returning `Envelope`; add errors via `ErrorCode`/`APIError`.
2. Wire desktop `src-tauri/src/commands.rs::dispatch` and mobile `ui_server.rs::api_output`; keep JSON-string unwrapping on both.
3. Add mobile shim name to `frontend-mobile/dist/assets/js/mobile-shim.js` `APP_METHODS` (dialogs to `DIALOG_METHODS` if server-side; shim handles some client-side).
4. Emit new events through `ServiceState.events` and register in `events.rs::known_events()`; add CLI compatibility list only if part of the stable launcher contract (`output::known_events()`).
5. Add tests (`*_tests.rs`, `ui_server` loopback tests, `cli_tests`).

**Versioning and release**
Version lives in `Cargo.toml` `[workspace.package] version`, `voxlink-core/src/lib.rs` `APP_VERSION`, `src-tauri/tauri.conf.json`, and `app/rust/android/platforms/app/build.gradle` (`versionName` + `versionCode`). Add `changelog-<version>.md`.

`ci.yml` runs fmt/clippy/tests + Android arm64 CLI cross-compile check. `release.yml` builds 5 CLI targets and 3 desktop UI targets, generates `SHA256SUMS-v<version>.txt`, and publishes a GitHub Release on a tag. Android APK/CLI and checksum are uploaded manually; sync the same files to Gitee.

## Build and test (short)

```bash
cargo fmt --all -- --check
cargo clippy -p voxlink-core -p voxlink-cli --all-targets -- -D warnings
cargo test -p voxlink-core -p voxlink-cli --no-fail-fast
# Windows: cmd /c "scripts\cargo-host-test.cmd" -p voxlink-core -p voxlink-cli

cargo build -p voxlink-cli --release             # target/release/voxlink
cmd /c scripts\tauri-build.cmd                    # target/release/voxlink-desktop.exe
bash scripts/build-android.sh                     # needs JDK 17, SDK 34, NDK r26d
```

See comments in `scripts/*.cmd` for hard-coded local Windows paths (MSVC/SDK) and Android SDK/JDK/Gradle defaults. `scripts/build-all.sh <version>` wipes `dist/VoxLink-*` first. Android signing config (`keystore.properties`, `keystore/`) is local and gitignored; changing keys prevents in-place upgrades.