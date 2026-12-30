---
description: Remove statusline from ~/.claude/settings.json statusLine and restore the previous value
allowed-tools: Bash(statusline uninstall:*)
---
!`statusline uninstall 2>&1`

Above is the output. Briefly tell the user whether the previous `statusLine` was restored or
`statusLine` was removed. If an error occurred, report it as-is. Do nothing else.
