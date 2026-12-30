---
description: Check for a statusline update (latest GitHub Release) and install it
allowed-tools: Bash(statusline update:*)
---
The statusline update check has finished; here is the output:

!`statusline update 2>&1`

Briefly (in 1-2 lines) report the result to the user: which version is now installed
(updated or already latest) and the daemon state (stopped so next render starts the new version, or not running).
If the output shows an error (download failure, checksum mismatch, or custom binary override), report it as-is. Do nothing else.
