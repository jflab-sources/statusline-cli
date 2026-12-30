---
description: Register statusline in ~/.claude/settings.json statusLine (--refresh N sets interval in seconds, 0 disables timer; default 2)
argument-hint: "[--refresh N]"
allowed-tools: Bash(statusline install:*)
---
!`statusline install $ARGUMENTS 2>&1`

Above is the installation output. Briefly tell the user what was written to `statusLine`
(binary command and refresh interval) and where the previous `statusLine` was saved, if any.
If an error occurred, report it as-is. Do nothing else.
