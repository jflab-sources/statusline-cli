# statusline

Fast, customizable, agent-agnostic status line daemon and CLI for **Claude Code**, **Antigravity CLI (`agy`)**, and **Codex CLI** — written in Rust with native macOS, Linux, and Windows support.

![Multi-host terminal preview](docs/assets/preview-hosts.svg)

## Highlights

- **Shared background daemon** — one lightweight native process per user caches slow commands (like `git status`), maintains persistent [stream segments](docs/stream-api.md), and auto-exits when idle.
- **Agent-agnostic core** — host specifics live strictly in isolated host adapters (`claude`, `agy`, `codex`), while the segment engine, templates, palettes, and caching are completely shared.
- **Customizable out of the box** — override colors, palettes, widths, alignment, separators, and progress bar styles in `~/.jflab-ai/statusline/config.json` without rewriting templates.
- **6 progress bar styles** — `braille` (default), `blocks`, `line`, `dots`, `ascii`, and animated `infinity` spinner/wave.
- **Cross-platform** — prebuilt binaries for macOS (Apple Silicon & Intel), Linux (`x86_64` & `aarch64`, static musl), and Windows (`x86_64`), with built-in `statusline update`.

---

## Installation

### macOS & Linux

```sh
curl -fsSL https://github.com/jflab-sources/statusline-cli/releases/latest/download/install.sh | sh
```

### Windows (PowerShell)

```powershell
irm https://github.com/jflab-sources/statusline-cli/releases/latest/download/install.ps1 | iex
```

### From source

```sh
cargo install --git https://github.com/jflab-sources/statusline-cli
```

---

## Connecting to your CLI

This repository is a self-contained plugin marketplace for **Claude Code** (`.claude-plugin/marketplace.json`), **Antigravity CLI** (`.antigravity-plugin/marketplace.json`), and **Codex CLI** (`.agents/plugins/marketplace.json`). You can install either via each tool's plugin marketplace or as a standalone binary. On Windows without Git Bash (`sh`), install the standalone binary via `install.ps1` and run `statusline --host=claude install` or `statusline --host=agy install`.

### Claude Code

**Via plugin marketplace** (adds `/statusline:*` commands and automatic background updates):

```text
/plugin marketplace add jflab-sources/statusline-cli
/plugin install statusline@jflab-statusline
/statusline:install
```

**Standalone CLI** (registers `statusline` directly in `~/.claude/settings.json` and backs up any existing `statusLine`):

```sh
statusline --host=claude install
# Optional: customize polling interval in seconds (default: 2, 0 disables)
statusline --host=claude install --refresh 2
```

Restore previous settings at any time:

```sh
statusline --host=claude uninstall
```

### Antigravity CLI (`agy`)

**Via plugin marketplace** (adds the `statusline` skill and `SessionStart` background update hook — see [integrations/agy/README.md](integrations/agy/README.md)):

```sh
agy plugin install https://github.com/jflab-sources/statusline-cli/tree/main/integrations/agy
~/.gemini/config/plugins/statusline/bin/statusline install
```

**Standalone CLI**:

```sh
statusline --host=agy install
```

### Codex CLI

**Via plugin marketplace** (connects `statusline --mcp --host=codex` as a stdio MCP provider backed by the shared daemon, including live subagent rows):

```sh
codex plugin marketplace add https://github.com/jflab-sources/statusline-cli
codex plugin add statusline@jflab-statusline
```

---

## Progress Bar Styles

![Progress bar styles](docs/assets/preview-bars.svg)

| Style | Preview | Notes |
| --- | --- | --- |
| `braille` *(default)* | `⣿⣿⣄⣀⣀` | 6 sub-steps per cell with persistent bottom track |
| `blocks` | `███▌░░` | 8 sub-steps per cell using Unicode block elements |
| `line` | `━━━───` | Clean thin/thick horizontal line |
| `dots` | `●●●○○○` | Circular dot indicators |
| `ascii` | `===---` | Pure ASCII for minimal terminal fonts |
| `infinity` | `⠋` / `⣷⣿⣀⣀⣄` | Animated indeterminate spinner (`width=1`) or scrolling wave (`width>1`) |

Use in templates with `{expr | bar}`, `{expr | bar:8}`, `{expr | bar:blocks}`, or `{expr | bar:8:infinity}` — or configure globally / per-segment in `config.json`.

---

## Customization (`~/.jflab-ai/statusline/config.json`)

![Custom palettes, colors, and sizes](docs/assets/preview-custom.svg)

Customize built-in segments, palettes, colors, widths, separators, and progress bars without touching templates:

```json
{
  "separator": "  •  ",
  "disabled": ["bundled/cache"],
  "bar": {
    "style": "blocks",
    "width": 6
  },
  "palettes": {
    "usage": ["cyan <60", "magenta <85", "bright_red"],
    "git": ["green =clean", "yellow =dirty", "red"]
  },
  "segments": {
    "bundled/model": {
      "color": "bold+bright_cyan",
      "width": 12
    },
    "bundled/context": {
      "width": 20,
      "barStyle": "line",
      "barWidth": 6
    },
    "bundled/limits": {
      "weight": 30,
      "barStyle": "dots"
    }
  }
}
```

### Supported `config.json` keys

| Key | Description |
| --- | --- |
| `separator` | Separator between segments (default: `" \| "`) |
| `disabled` | Array of segment keys to hide (e.g. `["bundled/cache", "bundled/effort"]`) |
| `bar` | Global progress bar defaults: `{ "style": "braille\|blocks\|line\|dots\|ascii\|infinity", "width": 5 }` |
| `palettes` | Override or define threshold/value color palettes (`usage`, `git`, `effort`, `cache`, `permissions`, `weekly_usage`, etc.) |
| `segments.<key>` | Per-segment overrides: `enabled`, `weight`, `width`, `align` (`left`\|`right`), `color`, `barStyle`, `barWidth`, `palettes`, `template` |
| `pluginDirs` | Local plugin checkout directories (override installed plugins with matching name) |

Custom user segments can also be dropped as JSON files into `~/.jflab-ai/statusline/segments/*.json` (keys `user/<filename>`).

---

## CLI Commands

| Command | Description |
| --- | --- |
| `statusline --host=<claude\|agy\|codex>` | Render status line for session JSON on stdin |
| `statusline --host=<claude\|agy> install [--refresh N]` | Register `statusLine` in host `settings.json` |
| `statusline --host=<claude\|agy> uninstall` | Restore previous `statusLine` in host `settings.json` |
| `statusline --host=<claude\|agy\|codex> segments [--project DIR]` | List discovered segments, weights, widths, and errors |
| `statusline --host=<claude\|agy\|codex> enable\|disable <key>...` | Toggle segments in `config.json` |
| `statusline update [--check] [--force] [--version TAG]` | Update binary from GitHub Releases with SHA-256 verification |
| `statusline restart` / `statusline stop` | Restart or stop the shared background daemon |
| `statusline --version` / `statusline --help` | Print version or usage |

---

## Environment Variables

| Variable | Description |
| --- | --- |
| `JFLAB_STATUSLINE_DIR` | Override daemon runtime directory (default: `~/.jflab-ai/statusline/run`) |
| `JFLAB_STATUSLINE_IDLE_SECS` | Daemon idle exit timeout in seconds (default: `1800`) |
| `JFLAB_STATUSLINE_REPO` | Override GitHub repository for `update` / installers (default: `jflab-sources/statusline-cli`) |
| `JFLAB_STATUSLINE_VERSION` | Pin a specific release tag (e.g. `v0.2.0`) |
| `JFLAB_STATUSLINE_BIN` | Override binary path used by plugin wrappers |
| `NO_COLOR` | Disable ANSI escape sequences in output |

---

## Extending `statusline`

- [Stream API (v1)](docs/stream-api.md) — build long-lived streaming segments that push live snapshots over stdout.
- [Subagent Provider API (v1)](docs/agent-provider-api.md) — stream subagent rows into the Codex CLI footer.

## Development

```sh
cargo test --locked
```

## License

[MIT](LICENSE)
