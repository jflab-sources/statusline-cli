---
description: List statusline segments (enabled state, kind, weight, width, and source)
allowed-tools: Bash(statusline segments:*)
---
Output of `statusline segments`:

!`statusline segments 2>&1`

Show the table to the user as-is inside a code block. Below it, summarize in 1-2 lines:
how many segments are enabled, which ones are disabled or have errors (and why from `└` lines).
Remind the user: disable with `/statusline:disable <segment>`, enable with `/statusline:enable <segment>`. Do nothing else.
