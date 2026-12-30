# statusline plugin for Antigravity CLI (`agy`)

This plugin adds the `statusline` skill and a `SessionStart` hook for background binary updates.
The shared binary lives in `~/.jflab-ai/statusline/bin/statusline`, and the plugin wrapper (`bin/statusline`) automatically passes `--host=agy`.

## Installation & setup

From the repository root:

```sh
agy plugin install "$PWD/integrations/agy"
~/.gemini/config/plugins/statusline/bin/statusline install
```

The first command installs the plugin into `~/.gemini/config/plugins/statusline`. The second command downloads the latest prebuilt binary from [GitHub Releases](https://github.com/jflab-sources/statusline-cli/releases) (on first run), writes its direct path (`--host=agy`) into `~/.gemini/antigravity-cli/settings.json`, and backs up any previous `statusLine` entry into `~/.jflab-ai/statusline/config.json`.

For local development, set `JFLAB_STATUSLINE_BIN=/path/to/statusline` to use a locally built binary.

## Management via skill and CLI

Inside an `agy` session you can use the `statusline` skill, or run `~/.gemini/config/plugins/statusline/bin/statusline` directly (`--host=agy` is injected automatically):

- `statusline install` / `statusline uninstall` — register or restore `statusLine` in `settings.json`
- `statusline update` — download the latest GitHub Release and verify SHA-256
- `statusline --version`, `statusline restart`, `statusline stop` — inspect or control the shared daemon
- `statusline segments`, `statusline enable <key>...`, `statusline disable <key>...` — manage segments

To uninstall:

```sh
~/.gemini/config/plugins/statusline/bin/statusline uninstall
agy plugin uninstall statusline
```

## Hooks

`hooks.json` registers a `SessionStart` hook (`bin/statusline-hook session-start`) that triggers `statusline-install --background` (checks for a new release at most once every 6 hours without delaying session startup).

## Manual setup

Without the plugin, install the standalone binary and add the following to `~/.gemini/antigravity-cli/settings.json` (or run `statusline --host=agy install`):

```json
{
  "statusLine": {
    "type": "command",
    "command": "/Users/<user>/.jflab-ai/statusline/bin/statusline --host=agy",
    "enabled": true
  }
}
```
