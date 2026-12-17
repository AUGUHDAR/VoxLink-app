# VoxLink App Integration Documentation

For third-party launchers, tools and Android apps that want to integrate with VoxLink App. If you're looking for the project's own code style and build setup, see [Engineering conventions](engineering.md).

There are three integration surfaces:

- **CLI**: JSON per command and NDJSON event stream for hosting/joining rooms, lobby, tickets, ModSync and updates. This is the main surface for desktop launchers and scripts.
- **Android sidecar**: the Android CLI build renamed to `libvoxlink.so` and started as a child process from your launcher.
- **Local HTTP/WebSocket API**: `ui serve` exposes `/api/{method}`, `/ws` and static assets on `127.0.0.1`. The official Android app and overlay use it; your own Android UI can too.

| Page | Contents |
|---|---|
| [Quick start](quickstart.md) | Minimal host/join flow and Android sidecar example |
| [CLI reference](cli.md) | Invocation, flags, commands, result envelope, exit codes, session lifetime |
| [Events reference](events.md) | Event list, fields, transport formats, connection lifecycle |
| [Android integration](android.md) | Packaging `libvoxlink.so`, ProcessBuilder, environment, local HTTP/WS API, limits |
| [Errors & troubleshooting](errors.md) | Error codes, exit codes, common integration failures, logs |
| [Engineering conventions](engineering.md) | Source layout, internal conventions and a short build/test reference |

Project home: [README](../../README.md) · [中文](../zh-CN/README.md)