# Subagent Provider API (v1)

A launcher plugin can display its subagents beneath the status line of an active Codex CLI thread. When launching a subagent, store the parent thread ID alongside the run record. `statusline` passes that thread ID to the provider process via `STATUSLINE_KEY`, allowing multiple conversations in the same working directory to stay isolated.

## Registration

Declare an `agentProvider` segment in `statusline.json` at the plugin root:

```json
{
  "segments": {
    "workers": {
      "agentProvider": {
        "stream": "exec \"$PLUGIN_ROOT/bin/runner\" watch-agents"
      }
    }
  }
}
```

`statusline` automatically discovers providers in enabled Codex plugins listed in `~/.codex/config.toml`. For local development, add the plugin checkout path to `pluginDirs` in `~/.jflab-ai/statusline/config.json`:

```json
{
  "pluginDirs": ["/path/to/my-runner"]
}
```

The plugin name is read from its manifest (`.codex-plugin/plugin.json`, `plugin.json`, etc.) or falls back to the directory name. Disable a provider by adding `<plugin>/<segment>` (or `bundled/agents` for the built-in Codex provider) to `disabled` in `config.json`.

## Wire protocol

`statusline` spawns one process per `(provider, thread)` pair. The process writes a complete JSON snapshot on stdout immediately and again whenever subagent state changes. Each snapshot must be a single newline-terminated JSON line up to 64 KiB (including `\n`). Flush stdout after every line; write diagnostics to stderr.

```json
{"version":1,"threadId":"thread-42","agents":[{"id":"review-7","subject":"Check migration","status":"inProgress","startedAtMs":1795593600000,"model":"gpt-6.2","reasoning":"high","usedTokens":18000,"contextWindow":200000}]}
```

| Field | Description |
| --- | --- |
| `version`, `threadId`, `agents` | Required top-level fields: `version` is `1`, `threadId` must exactly match `STATUSLINE_KEY`, `agents` lists the current or latest turn of each subagent. |
| `id` | Non-empty stable subagent ID within this provider and thread. Duplicate IDs across different providers are allowed. |
| `name` | Optional display name. Defaults to `agent N` when omitted. |
| `subject` | Work summary string shown in the footer. |
| `status` | `inProgress` (`●`), `completed` (`✓`), `failed` or `interrupted` (`×`). Any other terminal state renders as `?`. |
| `startedAtMs`, `endedAtMs` | Integer Unix timestamps in milliseconds. `startedAtMs` is required. Active turns omit `endedAtMs` (or set `null`); finished turns require `endedAtMs >= startedAtMs`. |
| `model`, `reasoning` | Optional model name and reasoning effort strings. |
| `usedTokens`, `contextWindow` | Optional non-negative integers (or `null`) for context usage. |

Each snapshot completely replaces the previous one for that provider and thread. To mark a turn finished, emit the entry with a terminal `status` and `endedAtMs`. Keep completed entries from the current group in the snapshot while you want them displayed alongside active turns; the engine hides a completed group 3 seconds after its last turn finishes.

An empty `agents` array immediately clears rows from that provider. Snapshots with a mismatched `version` or `threadId` are ignored and clear existing rows. Invalid rows or duplicate IDs within a snapshot are skipped.

Within a group, finished turns are ordered by `endedAtMs` ascending, followed by active turns ordered by `startedAtMs` ascending. The footer displays the bottom two rows of the combined list. The `bundled/active-agents` segment counts all `inProgress` entries across all enabled providers and hides when zero.

```json
{"version":1,"threadId":"thread-42","agents":[]}
```

The process must exit on stdin EOF. Idle thread providers stop automatically after 10 seconds by default (configurable via `idleMs`). See [Stream API](stream-api.md) for full lifecycle details.

## Testing from the terminal

Run the provider command with a thread ID and press `Ctrl-D` to send EOF:

```sh
STATUSLINE_KEY=thread-42 ./bin/runner watch-agents
```

The built-in Codex adapter outputs the same JSON format:

```sh
STATUSLINE_KEY=thread-42 statusline codex-agents
```
