---
name: impact
description: Assess what breaks before changing code. Use when the user says "what breaks if I change X", "impact of X", "is it safe to change X", or before editing a widely-called function.
argument-hint: <symbol>
allowed-tools: [mcp__ganglia__code_impact, mcp__ganglia__code_search, mcp__ganglia__code_callers]
---

# Impact Analysis

Before changing a symbol, assess the blast radius.

1. If the symbol name is ambiguous, run `code_search(query=...)` to pin the exact one.
2. `code_impact(name=..., depth=2)` — read severity per dependent.
3. Report worst-first: CRITICAL/HIGH callers, file:line, why. Recommend whether to proceed, and
   which callers to update if the change is breaking.

Analysis only — do not edit as part of this skill.

> These tools are not listed by default. Call read-only ones through `gng_run`, e.g. `return gng.code.impact({name: "x", depth: 2})`.
