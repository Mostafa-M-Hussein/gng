---
description: What breaks if I change this — blast radius + severity for a symbol
---
Analyze the impact of changing **$ARGUMENTS**.

Run `code_impact(name="$ARGUMENTS", depth=2)` and present the affected symbols worst-first:
severity, caller, file:line. Call out CRITICAL/HIGH dependents explicitly. If the symbol is
ambiguous, run `code_search(query="$ARGUMENTS")` first to disambiguate. Do not edit anything —
this is analysis only.

> These tools are not listed by default. Call read-only ones through `gng_run`, e.g. `return gng.code.impact({name: "x", depth: 2})`.
