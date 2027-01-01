---
description: Reshape an API across every caller (args change, not just a rename)
---
Reshape the API of **$ARGUMENTS** across all call sites.

Use this when the SHAPE of the arguments changes (add/remove/wrap args), not just the name.

1. Edit the definition of `$ARGUMENTS` first.
2. Run `code_propagate(symbol="$ARGUMENTS")` to get every call site as JSON (file, line,
   current_call, args, ctx).
3. Rewrite each call site to match the new shape.
4. Verify per file with `code_verify_edit(file="...")`. On any FAIL, `git restore .` and retry.

For a pure rename (name only), use `code_rename_symbol` instead. For blast-radius only, use /impact.

> `code_propagate` and `code_rename_symbol` are not listed by default. If you cannot call them, find the call sites with `code_grep`, edit with `code_apply_batch`, then run `code_build`.
