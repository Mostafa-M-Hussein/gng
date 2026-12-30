//! Code-mode capability policy — FAIL-CLOSED.
//!
//! Code-mode (`gng_run`) must have zero persistent side effects, so a prompt
//! injection that hijacks a sandbox cannot edit files, run shell, or write
//! memory/graph/config. We enforce that with an **allowlist**: a tool is
//! callable inside `gng_run` ONLY if it is in [`READ_ONLY_TOOLS`]. Everything
//! else — every mutating tool, and every NEW or UNKNOWN tool — is blocked by
//! default. A tool added to the server later is non-callable from code-mode
//! until someone deliberately allowlists it, so the gate cannot silently leak.
//!
//! Allowlisting rule: only add a tool here if it is certainly read-only (no
//! source/file/store/config write, no shell, no spawn, no global-state change).
//! When unsure, leave it out — the cost of omission is a read tool being
//! unavailable in code-mode (annoying, fixable), never a security hole.

/// Tools that are safe to run inside `gng_run` (read / analysis / query only).
/// Audited against the registered tool set; see the `read_only_tools_are_registered`
/// guard test in `src/mcp/mod.rs`.
pub const READ_ONLY_TOOLS: &[&str] = &[
    // navigation / read
    "code_overview",
    "code_summary",
    "code_structure",
    "code_signature",
    "code_get",
    "code_context",
    "code_search",
    "code_grep",
    "code_files",
    "code_toc",
    "code_projects",
    // graph relationships
    "code_callers",
    "code_callees",
    "code_config_deps",
    "code_owners",
    "code_deps",
    "code_hierarchy",
    "code_type_graph",
    "code_taint",
    "code_policy",
    "code_db_lineage",
    "code_runtime",
    "code_infra",
    "code_service_map",
    "code_related",
    "code_map",
    "code_hotspots",
    "code_trace",
    "code_impact",
    "code_imports",
    "code_type",
    "code_type_usages",
    "code_slice",
    "code_dataflow",
    "code_cfg",
    "code_cpg",
    // quality analysis (read-only)
    "code_dead",
    "code_cycles",
    "code_duplicates",
    "code_breaking_changes",
    "code_error_context",
    "code_patterns_detected",
    // diffs / history (read)
    "code_diff_context",
    "code_semantic_diff",
    "code_diff_plan",
    "code_changelog",
    "code_history",
    // structured lookups
    "code_route",
    "code_route_trace",
    "code_schema",
    "code_env",
    "code_rules",
    // semantic
    "code_semantic_search",
    "code_similar",
    "code_smart_grep", // synthesises across matches; does NOT persist a digest
    // pre-flight / observation (no persistence)
    "code_test_for",
    "code_test_coverage",
    "code_verify_edit",
    "code_worktree_conflicts",
    "code_profile",
    "code_plan_status",
    "code_plan_wait",
    // build/test/lint observe the existing repo (run no injected code; spec §4)
    "code_build",
    "code_test",
    "code_lint",
    // prompt composition (returns text, no side effect)
    "code_prompt_components",
    "code_prompt_component",
    "code_prompt_pipeline",
    // routing / classification
    "code_quick",
    "intent_classify",
    // docs (read)
    "doc_get",
    "doc_list",
    "doc_query",
    "doc_toc",
    // deliberation (read results)
    "deliberation_result",
    "deliberation_status",
    // squad (read roster)
    "squad_members",
    "squad_status",
    "squad_conflicts",
    "conductor_ci",
    "conductor_suggest",
    "conductor_plan",
    "code_query",
    "remember",
    "code_closure",
    "code_compat_check",
];

/// Is `tool_name` callable inside code-mode? Fail-closed: only the allowlist.
pub fn is_read_only(tool_name: &str) -> bool {
    READ_ONLY_TOOLS.contains(&tool_name)
}

/// Phase 1 "freeze" (pick-the-spear): the core tool surface. When
/// `GL_TOOL_SURFACE=core` (see [`tool_surface_is_core`]) `tools/list` advertises
/// ONLY these — the graph-native navigation / impact / safe-edit tools that are
/// the product. Everything else is hidden from discovery but stays fully callable
/// (dispatch routes by name regardless of `tools/list`), so the freeze is
/// reversible and non-destructive. Tune this from real usage (`gng usage --tools`).
pub const CORE_TOOLS: &[&str] = &[
    // orient
    "code_overview",
    "code_files",
    "code_toc",
    // find
    "code_grep",
    "code_search",
    "code_get",
    "code_signature",
    // graph
    "code_context",
    "code_callers",
    "code_callees",
    "code_trace",
    "code_impact",
    // review / health (the moat)
    "code_diff_context",
    "code_changelog",
    "code_dead",
    "code_cycles",
    "code_breaking_changes",
    // safe edit
    "code_apply_batch",
    "code_verify_edit",
    "code_propagate",
    "code_safe_move",
    // build / test loop
    "code_build",
    "code_test",
    "code_lint",
    // token-efficiency entry points
    "code_quick",
    "gng_run",
];

/// Is `tool_name` part of the core "spear" surface?
pub fn is_core_tool(tool_name: &str) -> bool {
    CORE_TOOLS.contains(&tool_name)
}

/// Should `tools/list` be narrowed to [`CORE_TOOLS`]? Reads `GL_TOOL_SURFACE`
/// (default `full` — the full surface, unchanged, until deliberately set to `core`).
pub fn tool_surface_is_core() -> bool {
    std::env::var("GL_TOOL_SURFACE")
        .map(|v| v.eq_ignore_ascii_case("core"))
        .unwrap_or(false)
}

/// Parse a truthy env value (`1` / `true` / `on`, case-insensitive).
pub(crate) fn truthy(val: &str) -> bool {
    let v = val.trim();
    v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on")
}

/// Is the single-door collapse enabled? Reads `GL_CODE_MODE_ONLY` (default off).
pub fn code_mode_only() -> bool {
    std::env::var("GL_CODE_MODE_ONLY")
        .map(|v| truthy(&v))
        .unwrap_or(false)
}

/// Should this tool stay visible in `tools/list` when the collapse is on?
/// The door + the NL router + every NON-read tool (the native, client-
/// permissioned surface) stay; read tools hide behind `gng_run`.
pub fn visible_under_code_mode_only(tool_name: &str) -> bool {
    tool_name == "gng_run" || tool_name == "code_quick" || !is_read_only(tool_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_tools_has_no_duplicates() {
        let mut seen = std::collections::HashSet::new();
        for t in CORE_TOOLS {
            assert!(seen.insert(*t), "duplicate in CORE_TOOLS: {t}");
        }
    }

    #[test]
    fn read_tools_allowed_mutating_blocked() {
        // read-only: callable in code-mode
        assert!(is_read_only("code_grep"));
        assert!(is_read_only("code_overview"));
        assert!(is_read_only("code_build"));
        assert!(is_read_only("code_patterns_detected"));
        // mutating / side-effecting: blocked
        assert!(!is_read_only("code_apply_batch"));
        // conductor + query analysis are read-only and callable in code-mode
        assert!(is_read_only("conductor_ci"));
        assert!(is_read_only("code_query"));
        assert!(is_read_only("squad_status"));
        // squad_launch spawns processes — must NOT be callable inside gng_run
        assert!(!is_read_only("squad_launch"));
        assert!(!is_read_only("squad_run"), "squad_run spawns processes");
        assert!(!is_read_only("ask_agent"), "ask_agent spawns a process");
        assert!(
            !is_read_only("ask_agent_result"),
            "ask_agent_result is paired with a process-spawning tool"
        );
        assert!(!is_read_only("code_exec"));
        assert!(!is_read_only("code_memory"));
        // the C1 vector: code_config writes the GLOBAL ~/.claude/CLAUDE.md
        assert!(!is_read_only("code_config"));
        assert!(!is_read_only("doc_index"));
        assert!(!is_read_only("code_switch_project"));
        // these persist state (digest save / git mutation) — must be blocked
        assert!(!is_read_only("code_smart_read"));
        assert!(!is_read_only("code_smart_diff"));
        assert!(!is_read_only("code_smart_context"));
        assert!(!is_read_only("code_plan_dry_merge"));
        assert!(is_read_only("code_smart_grep")); // grep does not persist
        // fail-closed: an unknown / future tool is blocked by default
        assert!(!is_read_only("code_some_new_tool_added_later"));
        // the door itself is never callable from inside itself
        assert!(!is_read_only("gng_run"));
    }

    #[test]
    fn read_only_list_has_no_duplicates() {
        let mut seen = std::collections::HashSet::new();
        for t in READ_ONLY_TOOLS {
            assert!(seen.insert(*t), "duplicate in READ_ONLY_TOOLS: {t}");
        }
    }

    #[test]
    fn truthy_parses_flag_values() {
        assert!(truthy("1"));
        assert!(truthy("true"));
        assert!(truthy("ON"));
        assert!(!truthy("0"));
        assert!(!truthy(""));
        assert!(!truthy("no"));
    }

    #[test]
    fn visibility_under_collapse() {
        assert!(visible_under_code_mode_only("gng_run"));
        assert!(visible_under_code_mode_only("code_quick"));
        assert!(visible_under_code_mode_only("code_apply_batch")); // native stays
        assert!(!visible_under_code_mode_only("code_grep")); // read hides behind door
        assert!(!visible_under_code_mode_only("code_overview"));
    }
}
