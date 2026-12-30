---
description: Enable statusline segments (use keys from /statusline:segments)
argument-hint: "<segment>..."
allowed-tools: Bash(statusline enable:*)
---
!`statusline enable $ARGUMENTS 2>&1`

Above is the output. In one line, tell the user what was enabled (status line updates within 1-2s).
If arguments are missing or an error occurred, report it as-is and suggest `/statusline:segments`.
Do nothing else.
