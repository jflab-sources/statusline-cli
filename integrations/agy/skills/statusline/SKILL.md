---
name: statusline
description: Install, configure, and update JFLab Statusline in Antigravity CLI (agy). Use to register/unregister statusLine in settings.json, update the binary from GitHub Releases, check version, restart/stop the daemon, and manage segments.
---

# Managing statusline in Antigravity CLI (agy)

Run commands using `../../bin/statusline` relative to the directory of this `SKILL.md`.
Always use the installed plugin path even if the current working directory differs. The wrapper automatically sets `--host=agy` and resolves `~/.jflab-ai/statusline/bin/statusline`.

| Task | Wrapper command | Action and response |
| --- | --- | --- |
| Register / configure `statusLine` in agy | `statusline install` | Downloads the binary on first run and writes its direct path (`--host=agy`) to `~/.gemini/antigravity-cli/settings.json`. Report the configured command and whether any previous `statusLine` was saved. |
| Unregister `statusLine` in agy | `statusline uninstall` | Restores any previous `statusLine` (or removes the field from `settings.json`). Report the actual outcome. |
| Update binary now | `statusline update` | Checks the latest GitHub Release, downloads and verifies SHA256. Report the installed version, daemon state, or exact error. |
| Check binary version | `statusline --version` | Show the installed binary version. |
| Restart daemon | `statusline restart` | Restarts the shared native daemon and checks its version response. |
| Stop daemon | `statusline stop` | Stops the daemon (it will auto-start on the next render). |
| List segments | `statusline segments` | Show the table as-is in a code block and briefly summarize enabled, disabled, and errored (`└`) segments. |
| Enable segment(s) | `statusline enable <segment>...` | Report what was enabled (status line updates within 1-2s). |
| Disable segment(s) | `statusline disable <segment>...` | Report what was disabled (status line updates within 1-2s). |

Notes:
- `statusline install` writes the direct binary path with `--host=agy` into `~/.gemini/antigravity-cli/settings.json` (no shell wrapper on every render).
- When updating the binary, `statusline update` stops the running daemon; the next render in `agy` starts the new version automatically (`statusline restart` starts it immediately).
- `update` downloads prebuilt binaries from GitHub Releases (`jflab-sources/statusline-cli`) and requires write access to `~/.jflab-ai/statusline`; `install` and `uninstall` require write access to `~/.gemini/antigravity-cli/settings.json`.
