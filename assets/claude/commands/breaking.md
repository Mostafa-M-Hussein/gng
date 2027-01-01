---
description: API-surface diff vs a git ref — REMOVED / SIGNATURE_CHANGED / ADDED
---
Diff the public API surface against **$ARGUMENTS** (a git ref, e.g. a tag or branch).

Run `code_breaking_changes(base="$ARGUMENTS", include_added=true)` and report REMOVED,
SIGNATURE_CHANGED, and ADDED symbols. Flag REMOVED and SIGNATURE_CHANGED as the breaking ones a
release note must cover. Use before tagging a release.

> These tools are not listed by default. Call read-only ones through `gng_run`, e.g. `return gng.code.breaking_changes({base: "v1.0"})`.
