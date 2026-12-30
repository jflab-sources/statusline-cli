# Stream API: statusline stream segments (v1)

Contract between the `statusline` engine and a long-lived child process that pushes state snapshots for its segment. Use this when the data source already maintains state (a daemon, file watcher, or event subscription) so spawning a command on every render is unnecessary: one process runs per key for as long as the segment is active and emits a snapshot whenever state changes.

Engine implementation: `src/stream.rs`.

## Segment definition

In `statusline.json` at the plugin root (or `~/.jflab-ai/statusline/segments/*.json`):

```json
{
  "segments": [
    {
      "id": "index",
      "weight": 60,
      "width": 15,
      "stream": "\"${PLUGIN_ROOT}/bin/ai-index\" watch",
      "key": "{workspace.current_dir ?? cwd}",
      "idleMs": 300000,
      "template": "{data}"
    }
  ]
}
```

| Field | Default | Description |
| --- | --- | --- |
| `stream` | — | Command run via `/bin/sh -c` (Unix) or `cmd /C` (Windows); `${PLUGIN_ROOT}` is substituted |
| `key` | single shared process | Template evaluated against session JSON; each distinct value gets its own process |
| `idleMs` | `300000` | Stop the process if its key has not been requested for this duration (ms) |
| `template` | `{data}` | Segment template; the latest snapshot is exposed as `data` |
| `weight`, `width`, `align`, `color`, `barStyle`, `barWidth` | | Standard segment display options |

## Process launch

- Spawned on the **first render** requesting a new `key` value. Subsequent renders with the same key reuse the process.
- Runs in its own **process group** (Unix) or **Job Object** (Windows) so the entire process tree is terminated cleanly.
- Working directory is `workspace.current_dir` from session JSON (falling back to `cwd`) if it exists on disk.
- Inherits the daemon environment plus:

  | Variable | Description |
  | --- | --- |
  | `STATUSLINE_KEY` | Resolved `key` value for this process |
  | `STATUSLINE_WIDTH` | Segment `width` in columns (if configured) |
  | `PLUGIN_ROOT` | Plugin root directory (when loaded from a plugin) |
  | `NO_COLOR` | Present when ANSI color output is disabled |

- **stdin** is an open pipe to which the daemon never writes. **EOF on stdin means the daemon has exited** — the child process must exit. Session JSON is not sent on stdin.

## Snapshots: stdout

Each newline-terminated line (`\n`) on stdout is a **complete snapshot** of the segment state (not a delta). Only the latest snapshot is kept.

| Line | Parsed snapshot |
| --- | --- |
| JSON object, array, number, or string: `{"state":"indexing","percent":42}` | Exposed as `data` in `template` |
| Non-JSON text: `\x1b[32m✓ 620K\x1b[0m` | Raw string |
| `null`, `{}`, `""`, or blank line | Empty segment (hidden) |

- Lines exceeding **64 KiB** are dropped.
- Write complete lines and **flush stdout** after every line.
- Text may contain ANSI SGR colors and OSC 8 hyperlinks. The engine fits output to `width` (truncating with `…` or padding with spaces), though fitting within `STATUSLINE_WIDTH` yourself is recommended.

### When to emit

- Emit **only when visible state changes**.
- For animations (spinner, wave), emit one line per frame while active and nothing while idle.
- Emit an **initial snapshot immediately on startup**: the first render waits up to 150 ms for it.

## Errors and logging: stderr

Lines written to stderr are forwarded to the daemon log (`~/.jflab-ai/statusline/run/daemon.log`) prefixed with the segment key and `STATUSLINE_KEY`. Keep stderr output concise and diagnostic-only.

## Lifecycle

| Event | Engine behavior | Expected child behavior |
| --- | --- | --- |
| Key idle for `idleMs` | `SIGTERM` to process group, `SIGKILL` after 2 s (Windows: Job Object termination) | Exit cleanly on `SIGTERM` |
| Daemon shutdown (`statusline stop`, idle exit, update) | `SIGTERM` to process group (Windows: Job Object termination) | Exit cleanly |
| Daemon killed abruptly | — | Exit on **stdin EOF** (or `SIGPIPE`/`EPIPE` on stdout) |
| Process exits on its own | Snapshot cleared; restarted on next render with exponential backoff (1 s, 2 s, 4 s … up to 60 s; resets after 30 s uptime) | — |

Do **not** exit just because an upstream backend is temporarily unavailable — emit a status snapshot (e.g. `✗ offline`) and reconnect internally instead.

### Shell pitfall: background stdin in `sh`

In non-interactive `sh`, background jobs (`... &`) inherit `/dev/null` as stdin, so waiting for EOF in the background will trigger immediately:

```sh
( cat >/dev/null; kill $$ ) &                   # wrong: cat gets immediate EOF
exec 3<&0; ( cat <&3 >/dev/null; kill $$ ) &    # right: preserve stdin on fd 3
```

## Testing a stream process

Standalone with an open stdin:

```sh
cd /path/to/project
STATUSLINE_KEY="$PWD" STATUSLINE_WIDTH=15 <command>   # prints snapshots; Ctrl-D sends EOF
```

Inside the engine via a user segment in `~/.jflab-ai/statusline/segments/test.json`:

```sh
cat > ~/.jflab-ai/statusline/segments/test.json <<'EOF'
{ "width": 15, "stream": "<command>", "key": "{workspace.current_dir}" }
EOF
statusline stop
echo '{"workspace":{"current_dir":"'"$PWD"'"}}' | statusline --host=claude
tail ~/.jflab-ai/statusline/run/daemon.log
```
