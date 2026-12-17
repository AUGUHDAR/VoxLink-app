# CLI basics

Published binaries are named `VoxLink-CLI-<os>-<arch>` (`.exe` on Windows, zipped copy alongside). Local builds produce `voxlink`. Behaviour is the same on every platform.

## Global flags

| Flag | Value | Notes |
|---|---|---|
| `--events` | `none` \| `ndjson` | `ndjson` keeps the process alive and streams events on stdout |
| `--timeout` | duration | `90s`, `5m`, `500ms`, `1h`; `0` means no limit (default) |
| `--json` | JSON object | Base command payload using field names from `describe --json`; explicit flags override matching fields |

Flags accept `--name value`, `--name=value` and `-name value`. For booleans use `--flag=true` or `--flag=false`; a bare boolean flag sets true and the next token is treated as positional.

## Version and contract

`--version` / `version` returns an envelope whose `data` has `version`, `protocolVersion`, `capabilities`, `build` (`cli`), `os`, `arch` (Go names such as `windows`, `linux`, `darwin`, `amd64`, `arm64`). `--help` is human text; don't parse it.

`describe --json` returns the machine-readable contract:

```json
{
  "ok": true,
  "data": {
    "version": "1.0.3",
    "protocolVersion": 7,
    "capabilities": ["relay", "ice_restart", "..."],
    "envelope": "{ok,data} / {ok:false,error,code,message}",
    "exitCodes": {"0": "ok", "1": "business failure", "2": "usage error"},
    "globalFlags": [...],
    "events": [...],
    "knownDefects": [...],
    "commands": [
      {"command": "room create", "summary": "...", "params": [
        {"name": "--port", "field": "hostPort", "kind": "int", "default": 25565, "help": "..."}
      ]}
    ]
  }
}
```

## Output and exit codes

One result envelope per invocation, plus event lines when `--events ndjson` is set. Keys are sorted and Go-style HTML escaped, but it is ordinary JSON.

```json
{"ok":true,"data":{...}}
{"ok":false,"code":"ROOM_NOT_FOUND","error":"ROOM_NOT_FOUND","message":"..."}
```

Parse each stdout line as JSON. The envelope has `ok`; events have `event`. Don't assume the envelope is the first line, and don't write anything else to stdout.

| Exit code | Meaning |
|---|---|
| `0` | Result envelope has `ok:true` |
| `1` | Command ran but failed: envelope `ok:false` (business or server error) |
| `2` | Usage/argument error: unknown command, bad flag, bad `--json`, invalid timeout or parameter type |

Argument parsing failures still print one JSON line with `code` `USAGE` or `INVALID_PARAMS`.

## Session lifetime

The CLI process owns its session in memory. A one-shot command prints one line and exits, so it cannot hold a room open. To host or join from a launcher, keep one long-running child with `--events ndjson --timeout 0` and stop it when the user leaves.

On Ctrl+C/SIGINT (or timeout), the process closes the session and sends `/room/leave`. If it is killed another way, the room stays until the server heartbeat TTL expires (about five minutes). `room leave` only affects a session inside that same process; a separate process cannot leave the long-running child's session.

## Client tag

`--client-tag` on `room create` applies to that room only; `settings save --client-tag` stores a persistent default. Max 10 characters (a CJK character counts as one). Allowed characters are ASCII letters/digits, `_`, `-`, CJK characters and single spaces; the value is trimmed, spaces collapsed and ASCII letters lowercased. Invalid input returns `INVALID_PARAMS`.

## Compatibility notes

`describe --json` exposes `knownDefects`. Current entries: `modsync settings save` is unreachable, and `describe`/`--version` ignore extra arguments. Read this list if you build UI from `describe`.