---
name: statusline
description: Manage the JFLab Statusline plugin in Codex CLI. Use to check binary version, update the binary from GitHub Releases, restart/stop the shared daemon, and inspect or toggle segments.
---

# Managing statusline in Codex CLI

Run commands using `../../bin/statusline` relative to the directory of this `SKILL.md`.
Always use the installed plugin path even if the current working directory differs. The wrapper automatically sets `--host=codex` and resolves `~/.jflab-ai/statusline/bin/statusline`.

| Request | Wrapper arguments | Result |
| --- | --- | --- |
| `$statusline version` | `--version` | Show the installed binary version. |
| `$statusline update` | `update` | Check the latest GitHub Release, download the update, and verify SHA256. Report the actual outcome (including any errors). |
| `$statusline restart` | `restart` | Restart the shared daemon with the current binary and verify its version response. |
| `$statusline stop` | `stop` | Stop the shared daemon (auto-starts on next read). |
| `$statusline segments` | `segments` | Show the segments table in a code block and summarize enabled, disabled, and errored (`└`) segments. |
| `$statusline enable <seg>...` | `enable <seg>...` | Enable segment(s) in `~/.jflab-ai/statusline/config.json`. |
| `$statusline disable <seg>...` | `disable <seg>...` | Disable segment(s) in `~/.jflab-ai/statusline/config.json`. |

Notes:
- The Codex MCP server (`bin/statusline --mcp`) talks to the shared daemon over Unix socket, so `statusline restart` and `statusline stop` apply to Codex as well.
- After installing a new binary via `statusline update`, restart Codex CLI if you also want the long-lived stdio MCP client process itself reloaded.
