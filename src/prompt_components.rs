// Prompt components — "n8n for MCP agents".
//
// Each component is a Markdown template with `{{slot}}` placeholders that get
// filled from the project's call graph at render time. Components can be
// chained into a pipeline (output of step N feeds into step N+1) so an AI
// coding assistant can issue a single tool call and receive a fully-grounded
// prompt that already names the right functions, callers, tests, and recent
// changes — instead of a generic "refactor this" that has to fish for context.
//
// Slot grammar (resolved by `Renderer::resolve_slot`):
//   {{target}}              the symbol name passed to the component
//   {{signature}}           target's signature (cheap — 86% fewer tokens than body)
//   {{body}}                target's full source
//   {{callers}}             list of callers (top 10)
//   {{callees}}             list of callees (top 10)
//   {{tests}}               tests covering the target
//   {{related}}             related symbols (siblings)
//   {{previous_step}}       output of the previous pipeline step, if any
//
// Adding a component: append to LIBRARY. Adding a slot: extend `resolve_slot`.
// Both are pure data + a few async hops through the existing graph tools, so
// the cost of a new component is small.

use serde::{Deserialize, Serialize};

/// Prepended to every rendered prompt. Forces the downstream AI assistant
/// to keep using gng tools for follow-up lookups instead of falling back to
/// raw Read/Grep/Glob — which is the entire reason the call graph exists.
///
/// Kept short and unambiguous so it survives prompt truncation. The verify
/// list at the bottom of each component template names the exact tools to
/// call before declaring the task done, so this preamble doesn't have to.
pub const GNG_PREAMBLE: &str = "\
> [!IMPORTANT] **Use Ganglia (`gng`) MCP tools for every code lookup.** \
Native `Read` / `Grep` / `Glob` on code files are blocked in this project — \
they waste 90%+ tokens and miss caller-impact analysis.
>
> | When you need... | Use |
> |---|---|
> | A function's source | `code_get(name=\"X\")` (or `section=\"signature\"`) |
> | Who calls X | `code_callers(name=\"X\")` |
> | What X calls | `code_callees(name=\"X\")` |
> | Blast radius of a change | `code_impact(name=\"X\", depth=2)` |
> | Pre-flight check before applying an edit | `code_verify_edit(name=\"X\", new_body=\"…\")` |
> | Build / test / lint | `code_build()` / `code_test(filter=\"X\")` / `code_lint()` |
>
> The context blocks below were already filled from the call graph — they are \
the source of truth as of this render. For anything beyond what's shown, \
call the matching `code_*` tool instead of falling back to raw file reads.

";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentSpec {
    pub name: String,
    pub description: String,
    pub template: String,
    /// Input parameters the component expects. `target` is the universal one.
    pub inputs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineStep {
    pub component: String,
    /// JSON object of named inputs. Referenced via `$steps.<save_as>` (output
    /// of an earlier step) or `$args.<name>` (raw caller args) — substitution
    /// is performed before the component renders.
    #[serde(default)]
    pub inputs: serde_json::Value,
    /// Optional name to save this step's output under so later steps can
    /// reference it via `{{previous_step}}` or `$steps.<save_as>`.
    pub save_as: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineSpec {
    pub steps: Vec<PipelineStep>,
}

/// The shipped library. Five components covering the highest-leverage
/// daily-driver flows for an AI-coding-assistant user.
pub fn library() -> Vec<ComponentSpec> {
    vec![
        ComponentSpec {
            name: "refactor_safely".to_string(),
            description: "Refactor a function without breaking its callers. \
                Auto-fills signature, body, and the call sites that must keep working."
                .to_string(),
            inputs: vec!["target".to_string()],
            template: r#"## Refactor `{{target}}` safely

You're refactoring this function. Preserve the externally-observable contract
exactly — the callers listed below MUST keep working without changes.

### Current signature
{{signature}}

### Current body
{{body}}

### Callers that depend on the current behavior
{{callers}}

### What to do
1. Identify a refactor that improves readability, performance, or clarity.
2. Do NOT change the function's argument list, return type, or thrown errors.
3. Do NOT touch the callers above.
4. Return ONLY the new body, no explanation.

### Verify with gng before declaring done
- `code_verify_edit(name="{{target}}", new_body="…")` — must return PASS
- `code_impact(name="{{target}}", depth=2)` — re-confirm no new HIGH/CRITICAL dependents broke
- `code_build()` — must compile clean
- `code_test(filter="{{target}}")` — every related test must still pass
"#
            .to_string(),
        },
        ComponentSpec {
            name: "write_tests".to_string(),
            description: "Write tests for a function. Auto-fills body, callers \
                (so test fixtures match real use), and any existing test files."
                .to_string(),
            inputs: vec!["target".to_string()],
            template: r#"## Write tests for `{{target}}`

### Function under test
{{body}}

### How it's used in practice
{{callers}}

### Existing tests that cover it (if any)
{{tests}}

### What to do
1. Write unit tests covering the happy path AND every visible branch.
2. Use the same testing framework already used in the existing tests above.
3. Mirror the calling shapes from "How it's used in practice" — those are
   the real inputs the function sees.
4. Return ONLY the new test code, no commentary.

### Verify with gng before declaring done
- `code_test(filter="{{target}}")` — every new test must pass
- `code_test_for(name="{{target}}")` — re-run to confirm coverage now includes the new tests
- `code_build()` — must compile clean
"#
            .to_string(),
        },
        ComponentSpec {
            name: "explain_function".to_string(),
            description: "Explain a function to a teammate. Includes signature, \
                body, what it calls, and who calls it — full context in one prompt."
                .to_string(),
            inputs: vec!["target".to_string()],
            template: r#"## Explain `{{target}}` to a new teammate

### Signature
{{signature}}

### Body
{{body}}

### What it calls
{{callees}}

### Where it gets called from
{{callers}}

### What to do
Write a 5-bullet explanation in plain English:
1. What problem does this function solve?
2. What are the inputs and outputs in normal English?
3. What are the side effects, if any?
4. What's the trickiest line and why?
5. What's the gotcha a new contributor would hit?

### Need more depth? Stay in gng — don't switch to file reads
- `code_changelog(name="{{target}}")` — how the function evolved
- `code_trace(name="{{target}}")` — full call chain downstream
- `code_related(name="{{target}}")` — siblings + linked knowledge notes
"#
            .to_string(),
        },
        ComponentSpec {
            name: "audit_dead_code".to_string(),
            description: "Audit a function for dead code it transitively depends on. \
                Auto-fills callees so the AI can spot unreachable downstream code."
                .to_string(),
            inputs: vec!["target".to_string()],
            template: r#"## Audit dead code reachable from `{{target}}`

### Function
{{body}}

### Everything it calls (transitively, top level)
{{callees}}

### Related symbols in the same module
{{related}}

### What to do
1. For each callee above, decide if it has any OTHER caller besides `{{target}}`.
2. If a callee is ONLY called by `{{target}}`, flag it as a candidate for
   inlining or removal.
3. Output a Markdown table: `function | only-caller? | recommendation`.
4. Do not propose changes yet — this is the audit pass.

### Verify with gng before declaring done
- For each suspected callee, run `code_callers(name="<callee>")` to confirm
  the only-caller claim — DO NOT trust the rendered list alone, it's a snapshot.
- `code_dead()` — cross-check against the project-wide dead-code report.
- `code_impact(name="<callee>", depth=2)` — confirm safe to delete.
"#
            .to_string(),
        },
        ComponentSpec {
            name: "summarize_pr_impact".to_string(),
            description: "Summarize the impact of touching this function for a PR \
                description. Auto-fills callers + recent activity around the symbol."
                .to_string(),
            inputs: vec!["target".to_string()],
            template: r#"## Summarize impact of changing `{{target}}`

### Signature
{{signature}}

### Direct callers (these are the change's blast radius)
{{callers}}

### What this function calls (these are the dependencies)
{{callees}}

### What to do
Write a PR description with these sections:
- **What changed** (1 line — to be filled in by the author)
- **Why** (1 line — to be filled in by the author)
- **Blast radius** (auto-derived from the callers above — list them by name)
- **Reviewer checklist** (3-5 specific things to look at, derived from the
  callees — e.g. "verify that the new error path in fetchX is handled in Y")

### Verify with gng before posting the PR description
- `code_impact(name="{{target}}", depth=2)` — re-confirm the blast-radius list
  hasn't grown since this prompt was rendered.
- `code_diff_context()` — sanity-check that the PR diff matches the symbols
  named in the blast radius (no surprise changes).
"#
            .to_string(),
        },
        ComponentSpec {
            name: "fix_bug".to_string(),
            description: "Fix a bug in a function. Auto-fills body, callees \
                (the bug may be downstream), and existing tests so the AI \
                reproduces before fixing."
                .to_string(),
            inputs: vec!["target".to_string()],
            template: r#"## Fix the bug in `{{target}}`

### Function with the suspected bug
{{body}}

### What it calls (the root cause may be downstream)
{{callees}}

### Existing tests — reproduce the bug here first
{{tests}}

### What to do
1. FIRST add a failing test that reproduces the bug. Do not fix anything yet.
2. Trace the root cause through the callees above — the bug may not be in
   `{{target}}` itself.
3. Apply the smallest fix that makes the new test pass.
4. Return the new body AND the failing-then-passing test.

### Verify with gng before declaring done
- `code_test(filter="{{target}}")` — the new test must go red, then green.
- `code_verify_edit(name="{{target}}", new_body="…")` — must return PASS.
- `code_impact(name="{{target}}", depth=2)` — confirm the fix broke no dependents.
- `code_build()` — must compile clean.
"#
            .to_string(),
        },
        ComponentSpec {
            name: "document_function".to_string(),
            description: "Write a doc comment for a function. Auto-fills \
                signature, body, and callees so the docs describe real behavior."
                .to_string(),
            inputs: vec!["target".to_string()],
            template: r#"## Write a doc comment for `{{target}}`

### Signature
{{signature}}

### Body
{{body}}

### What it calls
{{callees}}

### What to do
Write an idiomatic doc comment in the language's native style:
1. One-line summary of what the function does.
2. Each parameter — what it means, not just its type.
3. Return value and any error / panic conditions.
4. One short usage example.
Return ONLY the doc comment, formatted to drop directly above the function.

### Need more depth? Stay in gng — don't switch to file reads
- `code_changelog(name="{{target}}")` — how the behavior evolved, for accurate docs.
- `code_related(name="{{target}}")` — siblings + linked knowledge notes to cross-reference.
"#
            .to_string(),
        },
        ComponentSpec {
            name: "review_diff".to_string(),
            description: "Review a change to a function as a strict senior \
                engineer. Auto-fills signature, callers (the contract), and callees."
                .to_string(),
            inputs: vec!["target".to_string()],
            template: r#"## Review the change to `{{target}}`

### Current signature
{{signature}}

### Callers whose contract must still hold
{{callers}}

### What it calls
{{callees}}

### What to do
Review as a strict senior engineer. For each issue, give file-relative
severity (blocker / nit) and a concrete fix. Check specifically:
1. Does the change preserve the contract every caller above relies on?
2. Error / edge-case handling — null, empty, overflow, concurrency.
3. Any new dependency on a callee that could fail silently.
Output a Markdown table: `severity | issue | fix`.

### Verify with gng before approving
- `code_impact(name="{{target}}", depth=2)` — confirm the blast radius matches
  what the diff claims to touch.
- `code_diff_context()` — read the actual diff, not just this snapshot.
- `code_test(filter="{{target}}")` — the change must not regress existing tests.
"#
            .to_string(),
        },
        ComponentSpec {
            name: "migrate_callers".to_string(),
            description: "Reshape a function's signature and update every caller. \
                Auto-fills the new signature, body, and the full caller list to rewrite."
                .to_string(),
            inputs: vec!["target".to_string()],
            template: r#"## Migrate every caller of `{{target}}` to its new shape

### New signature (already changed on the definition)
{{signature}}

### New body
{{body}}

### Every caller that must be updated
{{callers}}

### What to do
1. For each caller above, rewrite the call site to match the new signature —
   argument order, new/removed params, changed return handling.
2. Do NOT change the definition again; it is already in its final form.
3. Return one patch per caller, grouped by file.

### Verify with gng before declaring done
- `code_propagate(symbol="{{target}}")` — confirm no call site was missed.
- `code_impact(name="{{target}}", depth=2)` — re-confirm the caller set is complete.
- `code_build()` — must compile clean across every touched file.
- `code_test(filter="{{target}}")` — every related test must still pass.
"#
            .to_string(),
        },
    ]
}

/// A named, ready-to-run pipeline so a user doesn't have to hand-author the
/// `spec` JSON for the common multi-step flows. Run one with
/// `code_prompt_pipeline(preset="<name>", args={ "target": "fn_name" })`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelinePreset {
    pub name: String,
    pub description: String,
    pub spec: PipelineSpec,
}

/// Build a step that targets `$args.target` and optionally saves its output.
fn preset_step(component: &str, save_as: Option<&str>) -> PipelineStep {
    PipelineStep {
        component: component.to_string(),
        inputs: serde_json::json!({ "target": "$args.target" }),
        save_as: save_as.map(|s| s.to_string()),
    }
}

/// The shipped pipeline presets. Each chains components from `library()` and
/// expects a single `target` arg, threaded into every step via `$args.target`.
pub fn pipeline_presets() -> Vec<PipelinePreset> {
    vec![
        PipelinePreset {
            name: "understand_then_test".to_string(),
            description: "Explain a function, then write tests for it — the \
                explanation primes the test author with real call shapes."
                .to_string(),
            spec: PipelineSpec {
                steps: vec![
                    preset_step("explain_function", Some("explanation")),
                    preset_step("write_tests", None),
                ],
            },
        },
        PipelinePreset {
            name: "safe_refactor".to_string(),
            description: "Understand, refactor without breaking callers, then \
                re-test — the full safe-change loop in one call."
                .to_string(),
            spec: PipelineSpec {
                steps: vec![
                    preset_step("explain_function", Some("explanation")),
                    preset_step("refactor_safely", None),
                    preset_step("write_tests", None),
                ],
            },
        },
        PipelinePreset {
            name: "ship_pr".to_string(),
            description: "Refactor safely, then draft the PR impact summary — \
                go from change to review-ready PR description."
                .to_string(),
            spec: PipelineSpec {
                steps: vec![
                    preset_step("refactor_safely", Some("refactor")),
                    preset_step("summarize_pr_impact", None),
                ],
            },
        },
        PipelinePreset {
            name: "diagnose_bug".to_string(),
            description: "Explain the function, then fix the bug — the \
                explanation surfaces the trickiest line before the fix begins."
                .to_string(),
            spec: PipelineSpec {
                steps: vec![
                    preset_step("explain_function", Some("explanation")),
                    preset_step("fix_bug", None),
                ],
            },
        },
    ]
}

/// Substitute `$args.<key>` and `$steps.<save_as>` references in a step's
/// inputs JSON. Returns a new JSON value with references resolved.
pub fn resolve_pipeline_refs(
    inputs: &serde_json::Value,
    args: &serde_json::Value,
    steps: &std::collections::HashMap<String, String>,
) -> serde_json::Value {
    fn walk(
        v: &serde_json::Value,
        args: &serde_json::Value,
        steps: &std::collections::HashMap<String, String>,
    ) -> serde_json::Value {
        match v {
            serde_json::Value::String(s) => {
                if let Some(key) = s.strip_prefix("$args.") {
                    args.get(key).cloned().unwrap_or(serde_json::Value::Null)
                } else if let Some(key) = s.strip_prefix("$steps.") {
                    steps
                        .get(key)
                        .cloned()
                        .map(serde_json::Value::String)
                        .unwrap_or(serde_json::Value::Null)
                } else {
                    serde_json::Value::String(s.clone())
                }
            }
            serde_json::Value::Array(arr) => {
                serde_json::Value::Array(arr.iter().map(|x| walk(x, args, steps)).collect())
            }
            serde_json::Value::Object(obj) => serde_json::Value::Object(
                obj.iter()
                    .map(|(k, v)| (k.clone(), walk(v, args, steps)))
                    .collect(),
            ),
            _ => v.clone(),
        }
    }
    walk(inputs, args, steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_is_non_empty_and_unique() {
        let lib = library();
        assert!(!lib.is_empty());
        let mut names: Vec<&str> = lib.iter().map(|c| c.name.as_str()).collect();
        names.sort();
        let mut dedup = names.clone();
        dedup.dedup();
        assert_eq!(names, dedup, "component names must be unique");
    }

    #[test]
    fn every_component_declares_target_input() {
        for c in library() {
            assert!(
                c.inputs.contains(&"target".to_string()),
                "{} must declare 'target' input",
                c.name
            );
        }
    }

    #[test]
    fn every_template_funnels_followups_back_into_gng() {
        // Each template must keep the AI inside the gng toolset for any
        // follow-up work. We accept either a hard "Verify with gng" gate
        // (for components that produce edits) or a softer "stay in gng"
        // pointer (for explain-only components). Catching this in CI
        // prevents drift where a new component forgets the enforcement.
        for c in library() {
            let lower = c.template.to_lowercase();
            assert!(
                lower.contains("verify with gng")
                    || lower.contains("stay in gng")
                    || lower.contains("code_verify_edit")
                    || lower.contains("code_impact"),
                "component {} must include a gng-tool follow-up section \
                 (Verify with gng / stay in gng / code_verify_edit / code_impact)",
                c.name
            );
        }
    }

    #[test]
    fn gng_preamble_names_the_banned_native_tools() {
        let p = GNG_PREAMBLE.to_lowercase();
        assert!(
            p.contains("read") && p.contains("grep") && p.contains("glob"),
            "GNG_PREAMBLE must explicitly name Read/Grep/Glob as banned so the AI knows what to avoid"
        );
        assert!(
            p.contains("code_get") && p.contains("code_callers"),
            "GNG_PREAMBLE must point to concrete gng replacements"
        );
    }

    #[test]
    fn presets_reference_only_known_components() {
        let known: std::collections::HashSet<String> =
            library().into_iter().map(|c| c.name).collect();
        for p in pipeline_presets() {
            assert!(!p.spec.steps.is_empty(), "preset {} has no steps", p.name);
            for step in &p.spec.steps {
                assert!(
                    known.contains(&step.component),
                    "preset {} references unknown component '{}'",
                    p.name,
                    step.component
                );
            }
        }
    }

    #[test]
    fn presets_have_unique_names_and_thread_target() {
        let presets = pipeline_presets();
        assert!(!presets.is_empty());
        let mut names: Vec<&str> = presets.iter().map(|p| p.name.as_str()).collect();
        names.sort();
        let mut dedup = names.clone();
        dedup.dedup();
        assert_eq!(names, dedup, "preset names must be unique");
        // Every step must resolve a target — either from $args.target or a literal.
        for p in &presets {
            for step in &p.spec.steps {
                assert!(
                    step.inputs.get("target").is_some(),
                    "preset {} step '{}' has no 'target' input",
                    p.name,
                    step.component
                );
            }
        }
    }

    #[test]
    fn resolve_pipeline_refs_substitutes_args_and_steps() {
        let mut steps = std::collections::HashMap::new();
        steps.insert("ex".to_string(), "rendered explanation".to_string());
        let args = serde_json::json!({ "symbol": "Foo" });
        let inputs = serde_json::json!({
            "target": "$args.symbol",
            "context": "$steps.ex",
            "literal": "keep me",
        });
        let out = resolve_pipeline_refs(&inputs, &args, &steps);
        assert_eq!(out["target"], serde_json::json!("Foo"));
        assert_eq!(out["context"], serde_json::json!("rendered explanation"));
        assert_eq!(out["literal"], serde_json::json!("keep me"));
    }
}
