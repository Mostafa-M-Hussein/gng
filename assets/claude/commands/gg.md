---
description: Ganglion — capture, roll back, or publish a feature as a portable object
---
Manage a Ganglion (portable feature) for: **$ARGUMENTS**

A Ganglion captures a feature as a branch-backed, removable object with graph-driven impact
(removing a feature tells you what else must go with it). Requires `GL_GANGLION=1`.

- Capture: `gng gg save $ARGUMENTS` (dry-run; add `--apply` to write).
- List: `gng gg log`.
- Roll back: `gng gg rollback $ARGUMENTS` — removes the feature and its dependents.
- Publish: `gng gg remote push $ARGUMENTS` — to the configured hub/registry.

Always show the dry-run impact before applying anything destructive.
