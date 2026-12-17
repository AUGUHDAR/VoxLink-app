# VoxLink CLI

VoxLink provides a headless command-line client (CLI) for creating and joining rooms, browsing the lobby, syncing mods and submitting tickets. Commands print JSON lines on stdout.

## Runtime model

- The executable is named `VoxLink-CLI-<os>-<arch>` (`.exe` on Windows).
- Each invocation runs one command and prints one result envelope. Room sessions, tunnels, connection state, in-flight ModSync downloads and gate state are held in process memory and disappear when the process exits.
- Settings, tickets, logs and ModSync configuration are stored as files under `VOXLINK_HOME`.
- `room create` and `room join` are used with `--events ndjson --timeout 0`: the process keeps running and writes both the result envelope and events to stdout. SIGINT/Ctrl+C closes the session and exits. If the process is killed, the room is removed after the server heartbeat TTL (about 5 minutes).
- Other commands (lobby, room info, settings, tickets) can run in separate processes while a session process is active.

## Documentation

| Page | Contents |
|---|---|
| [Quick start](quickstart.md) | Hosting and joining steps with output examples |
| [CLI basics](cli.md) | Command syntax, global flags, output format, exit codes, environment |
| [Commands](commands.md) | All commands: flags, `--json` fields and response shapes |
| [Events](events.md) | Event fields, connection phases and event order |
| [Errors](errors.md) | Error codes, exit codes and common problems |

See also: [Project README](../../README.md) · [中文文档](../zh-CN/README.md)