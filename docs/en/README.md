# VoxLink App CLI integration

Everything a launcher needs to build against the VoxLink CLI without reading VoxLink source. This covers the CLI only.

## How the CLI is meant to be driven

- One executable, `VoxLink-CLI-<os>-<arch>` (`.exe` on Windows). Every invocation runs one command and prints JSON lines on stdout.
- **Session state lives inside the process.** Hosting, joining, the tunnel, connection state, ModSync downloads and gate bypasses are all in-memory in the process that started them. Another CLI process cannot see or control them. Persistent data (settings, tickets, logs, ModSync config) is stored as files under `VOXLINK_HOME`.
- A launcher that hosts or joins should keep **one dedicated long-running child process** (`--events ndjson --timeout 0`) and read its stdout from the moment it starts until the user leaves. All other features (lobby, room info, settings, tickets, ModSync setup) can be one-shot commands in separate processes.
- To leave a room, stop the session child with SIGINT/Ctrl+C so it calls `/room/leave`. A hard-killed process leaves the room up until the server heartbeat expires (about 5 minutes).

## Pages

| Page | Contents |
|---|---|
| [Quick start](quickstart.md) | Working host and join flow, line formats, environment and files |
| [CLI basics](cli.md) | Process model, flags, envelopes, exit codes, `describe`, environment |
| [Commands](commands.md) | Every command with flags, raw JSON fields, response shapes |
| [Events](events.md) | Every event, its fields, connection phases and ordering |
| [Errors](errors.md) | Error codes, exit codes, retry rules and troubleshooting |

Back to [project README](../../README.md) · [中文文档](../zh-CN/README.md)