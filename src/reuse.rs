//! Graph-gated cross-project reuse (Slice 5).
//!
//! Before a symbol from one project can be reused in another, you need to know
//! *everything it depends on*. [`dependency_closure`] walks the code graph from
//! a root symbol over its "run-needs" edges (CALLS / IMPORTS / USES_TYPE /
//! EXTENDS / IMPLEMENTS) and returns the transitive closure: the portable
//! bundle that a later compatibility check diffs against a target project's
//! graph. Structural edges (CONTAINS / HAS_METHOD) and routing/DI are left out
//! on purpose — this is what the symbol *needs to run*, not where it lives.

use crate::cozo_store::CozoStore;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Edges that mean "the source needs the target to work."
const DEP_RELATIONS: &[&str] = &["CALLS", "IMPORTS", "USES_TYPE", "EXTENDS", "IMPLEMENTS"];

/// Safety cap so a pathological graph can't produce an unbounded closure.
pub const DEFAULT_MAX_NODES: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClosureNode {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub file: String,
    pub language: String,
    pub depth: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClosureEdge {
    pub from: String,
    pub relation: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DependencyClosure {
    pub root: String,
    /// Language of the root symbol — the first gate of reuse ("same language?").
    pub language: String,
    /// Whether the root symbol was found in the graph at all.
    pub found: bool,
    /// Dependency nodes (root excluded), in BFS discovery order.
    pub nodes: Vec<ClosureNode>,
    /// Edges connecting root + dependencies.
    pub edges: Vec<ClosureEdge>,
    /// True if the node cap was hit and the closure is partial.
    pub truncated: bool,
}

/// Coarse language tag from a file path — the "same language?" gate.
pub fn language_of(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "rs" => "rust",
        "py" | "pyi" => "python",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "jsx",
        "go" => "go",
        "java" => "java",
        "rb" => "ruby",
        "astro" => "astro",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" => "cpp",
        "cs" => "csharp",
        "php" => "php",
        _ => "unknown",
    }
}

fn dep_relations_cozo_list() -> String {
    let quoted: Vec<String> = DEP_RELATIONS.iter().map(|r| format!("'{r}'")).collect();
    format!("[{}]", quoted.join(", "))
}

/// Compute the transitive dependency closure of `root` — BFS over the run-needs
/// edges, cycle-safe and bounded. `max_depth` limits hop distance; `max_nodes`
/// caps the result (0 → [`DEFAULT_MAX_NODES`]).
pub fn dependency_closure(
    store: &CozoStore,
    root: &str,
    max_depth: usize,
    max_nodes: usize,
) -> Result<DependencyClosure> {
    let max_nodes = if max_nodes == 0 {
        DEFAULT_MAX_NODES
    } else {
        max_nodes
    };
    let rel_list = dep_relations_cozo_list();

    // Resolve the root symbol by name → its node ids + language.
    let root_rows = store.run_query(&format!(
        "?[id, file_path] := *code_node{{id, name: \"{}\", file_path}}",
        CozoStore::esc(root)
    ))?;
    let mut root_ids: Vec<String> = Vec::new();
    let mut root_lang = "unknown";
    for row in &root_rows.rows {
        let mut it = row.iter().cloned();
        let id = it.next().and_then(CozoStore::as_str);
        let file = it.next().and_then(CozoStore::as_str);
        if let Some(id) = id {
            root_ids.push(id);
        }
        if let Some(f) = &file {
            root_lang = language_of(f);
        }
    }

    let mut closure = DependencyClosure {
        root: root.to_string(),
        language: root_lang.to_string(),
        found: !root_ids.is_empty(),
        nodes: Vec::new(),
        edges: Vec::new(),
        truncated: false,
    };
    if root_ids.is_empty() {
        return Ok(closure);
    }

    let mut visited: HashSet<String> = root_ids.iter().cloned().collect();
    // BFS frontier of (node id, depth). Root nodes are depth 0.
    let mut frontier: std::collections::VecDeque<(String, usize)> =
        root_ids.into_iter().map(|id| (id, 0usize)).collect();

    while let Some((src_id, depth)) = frontier.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let rows = store.run_query(&format!(
            "?[src_name, rel, tgt_id, tgt_name, tgt_type, tgt_file] := \
               *code_node{{id: \"{sid}\", name: src_name}}, \
               *code_edge{{source: \"{sid}\", target: tgt_id, relation: rel}}, \
               rel in {rels}, \
               *code_node{{id: tgt_id, name: tgt_name, node_type: tgt_type, file_path: tgt_file}}",
            sid = CozoStore::esc(&src_id),
            rels = rel_list
        ))?;
        for row in &rows.rows {
            let mut it = row.iter().cloned();
            let src_name = it.next().and_then(CozoStore::as_str).unwrap_or_default();
            let rel = it.next().and_then(CozoStore::as_str).unwrap_or_default();
            let tgt_id = it.next().and_then(CozoStore::as_str).unwrap_or_default();
            let tgt_name = it.next().and_then(CozoStore::as_str).unwrap_or_default();
            let tgt_type = it.next().and_then(CozoStore::as_str).unwrap_or_default();
            let tgt_file = it.next().and_then(CozoStore::as_str).unwrap_or_default();
            if tgt_id.is_empty() {
                continue;
            }
            closure.edges.push(ClosureEdge {
                from: src_name,
                relation: rel,
                to: tgt_name.clone(),
            });
            if visited.insert(tgt_id.clone()) {
                if closure.nodes.len() >= max_nodes {
                    closure.truncated = true;
                    continue;
                }
                closure.nodes.push(ClosureNode {
                    id: tgt_id.clone(),
                    name: tgt_name,
                    kind: tgt_type,
                    file: tgt_file.clone(),
                    language: language_of(&tgt_file).to_string(),
                    depth: depth + 1,
                });
                frontier.push_back((tgt_id, depth + 1));
            }
        }
    }
    Ok(closure)
}

/// Render a closure for humans/agents, foregrounding the reuse gate: the root
/// language and any dependency in a *different* language (those don't port as a
/// copy). Meant for the `code_closure` tool output.
pub fn format_closure(c: &DependencyClosure) -> String {
    if !c.found {
        return format!("No symbol named `{}` in this project's graph.", c.root);
    }
    let mut out = format!(
        "Dependency closure of `{}` [{}] \u{2014} {} dep(s){}\n",
        c.root,
        c.language,
        c.nodes.len(),
        if c.truncated {
            ", truncated (node cap hit)"
        } else {
            ""
        }
    );
    if c.nodes.is_empty() {
        out.push_str("  (no run-needs dependencies \u{2014} self-contained)\n");
        return out;
    }
    for n in &c.nodes {
        let flag = if n.language != c.language {
            "  \u{26A0} cross-language"
        } else {
            ""
        };
        out.push_str(&format!(
            "  d{} {:<28} {:<10} {:<11} {}{}\n",
            n.depth, n.name, n.kind, n.language, n.file, flag
        ));
    }
    let foreign: std::collections::BTreeSet<&str> = c
        .nodes
        .iter()
        .map(|n| n.language.as_str())
        .filter(|l| *l != c.language)
        .collect();
    out.push_str(&format!("\n{} edge(s) traversed.\n", c.edges.len()));
    if foreign.is_empty() {
        out.push_str(&format!(
            "Reuse gate: all deps are {} \u{2014} language matches, portable as code.\n",
            c.language
        ));
    } else {
        out.push_str(&format!(
            "Reuse gate: {} dep(s) in other language(s) [{}] \u{2014} structural port only, not a verbatim copy.\n",
            c.nodes.iter().filter(|n| n.language != c.language).count(),
            foreign.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Cross-project compatibility diff
// ---------------------------------------------------------------------------

/// Status of one closure dependency when checked against a target project.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DepStatus {
    pub name: String,
    pub kind: String,
    pub language: String,
    /// Whether a symbol of this name exists in the target project's graph.
    pub present: bool,
    /// The target's node_type for this name, when present.
    pub target_kind: Option<String>,
}

/// The compatibility verdict: can a closure captured in a *source* project be
/// reused in a *target* project? Diffs the closure's dependencies against the
/// target's graph and reports what's already satisfied vs. what must be ported.
#[derive(Debug, Clone, Serialize)]
pub struct CompatReport {
    pub root: String,
    /// Language of the source closure's root.
    pub source_language: String,
    /// Distinct languages present in the target project (sorted).
    pub target_languages: Vec<String>,
    /// Whether the target speaks the source language at all — the first gate.
    pub language_ok: bool,
    /// Dependencies the target already provides (reuse in place).
    pub satisfied: Vec<DepStatus>,
    /// Dependencies absent from the target (must come along / be ported).
    pub missing: Vec<DepStatus>,
    /// Whether a same-language port is feasible (language gate passes).
    pub portable: bool,
    /// One-line human summary.
    pub verdict: String,
}

/// Diff a source-project [`DependencyClosure`] against a `target` project's
/// graph: which of its run-needs the target already provides, which are missing,
/// and whether the language gate passes.
pub fn compatibility_check(
    target: &CozoStore,
    closure: &DependencyClosure,
) -> Result<CompatReport> {
    // 1. Gather the distinct languages present in the target project.
    let file_rows = target.run_query("?[file_path] := *code_node{file_path}")?;
    let mut lang_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for row in &file_rows.rows {
        if let Some(f) = row.iter().next().cloned().and_then(CozoStore::as_str) {
            let l = language_of(&f);
            if l != "unknown" {
                lang_set.insert(l.to_string());
            }
        }
    }
    let target_languages: Vec<String> = lang_set.iter().cloned().collect();
    let language_ok = lang_set.contains(&closure.language);

    // 2. For each closure dependency, probe the target by name.
    let mut satisfied: Vec<DepStatus> = Vec::new();
    let mut missing: Vec<DepStatus> = Vec::new();
    for dep in &closure.nodes {
        let rows = target.run_query(&format!(
            "?[node_type] := *code_node{{name: \"{}\", node_type}}",
            CozoStore::esc(&dep.name)
        ))?;
        let target_kind = rows
            .rows
            .first()
            .and_then(|r| r.iter().next().cloned())
            .and_then(CozoStore::as_str);
        if target_kind.is_some() {
            satisfied.push(DepStatus {
                name: dep.name.clone(),
                kind: dep.kind.clone(),
                language: dep.language.clone(),
                present: true,
                target_kind,
            });
        } else {
            missing.push(DepStatus {
                name: dep.name.clone(),
                kind: dep.kind.clone(),
                language: dep.language.clone(),
                present: false,
                target_kind: None,
            });
        }
    }

    // 3. Portability: a same-language port is feasible when the language gate
    //    passes — missing deps aren't a blocker, they just travel with the feature.
    let portable = language_ok;
    let verdict = if !language_ok {
        format!(
            "Not portable: target project has no {} code (languages: {}).",
            closure.language,
            if target_languages.is_empty() {
                "none".to_string()
            } else {
                target_languages.join(", ")
            }
        )
    } else {
        format!(
            "Portable ({} match): {} of {} dep(s) already in target, {} must be ported.",
            closure.language,
            satisfied.len(),
            satisfied.len() + missing.len(),
            missing.len()
        )
    };

    Ok(CompatReport {
        root: closure.root.clone(),
        source_language: closure.language.clone(),
        target_languages,
        language_ok,
        satisfied,
        missing,
        portable,
        verdict,
    })
}

/// Render a [`CompatReport`] for humans/agents — the compatibility diff.
pub fn format_compat_report(r: &CompatReport) -> String {
    let mut out = format!(
        "Compatibility of `{}` [{}] against target\n",
        r.root, r.source_language
    );
    let langs = if r.target_languages.is_empty() {
        "none".to_string()
    } else {
        r.target_languages.join(", ")
    };
    out.push_str(&format!(
        "Language gate: {} \u{2014} target speaks [{}]\n",
        if r.language_ok { "MATCH" } else { "NO MATCH" },
        langs
    ));
    if r.satisfied.is_empty() {
        out.push_str("\nSatisfied deps (reuse target's): (none)\n");
    } else {
        out.push_str(&format!(
            "\nSatisfied deps (reuse target's) \u{2014} {}:\n",
            r.satisfied.len()
        ));
        for d in &r.satisfied {
            out.push_str(&format!(
                "  \u{2713} {:<28} {:<10} \u{2192} target {}\n",
                d.name,
                d.kind,
                d.target_kind.as_deref().unwrap_or("?")
            ));
        }
    }
    if r.missing.is_empty() {
        out.push_str("\nMissing deps (must port): (none)\n");
    } else {
        out.push_str(&format!(
            "\nMissing deps (must port) \u{2014} {}:\n",
            r.missing.len()
        ));
        for d in &r.missing {
            out.push_str(&format!(
                "  \u{2717} {:<28} {:<10} {}\n",
                d.name, d.kind, d.language
            ));
        }
    }
    out.push_str(&format!("\nVerdict: {}\n", r.verdict));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeRelation, GraphEdge, GraphNode};

    fn node(id: &str, name: &str, kind: &str, file: &str) -> GraphNode {
        GraphNode {
            id: id.to_string(),
            name: name.to_string(),
            kind: kind.to_string(),
            file_path: file.to_string(),
            ..Default::default()
        }
    }

    fn edge(src: &str, rel: EdgeRelation, dst: &str) -> GraphEdge {
        GraphEdge {
            source_id: src.to_string(),
            target_id: dst.to_string(),
            relation: rel,
            target_name: None,
            call_line: 0,
        }
    }

    /// processPayment --CALLS--> formatAmount --CALLS--> round2 --CALLS--> (cycle back to root)
    ///               --USES_TYPE--> Money
    ///               --IMPORTS--> StripeClient --EXTENDS--> HttpClient
    ///               --CONTAINS--> helperBlock   (structural: must be EXCLUDED)
    fn seed() -> CozoStore {
        let store = CozoStore::new_in_memory().unwrap();
        store
            .bulk_insert_nodes(&[
                node("n_pp", "processPayment", "FUNCTION", "src/payment.ts"),
                node("n_fa", "formatAmount", "FUNCTION", "src/payment.ts"),
                node("n_r2", "round2", "FUNCTION", "src/util.ts"),
                node("n_money", "Money", "TYPE", "src/types.ts"),
                node("n_stripe", "StripeClient", "CLASS", "src/stripe.ts"),
                node("n_http", "HttpClient", "CLASS", "src/http.ts"),
                node("n_helper", "helperBlock", "FUNCTION", "src/payment.ts"),
                node("n_native", "sign_blob", "FUNCTION", "src/crypto.py"), // cross-language dep
            ])
            .unwrap();
        store
            .bulk_insert_edges(&[
                edge("n_pp", EdgeRelation::Calls, "n_fa"),
                edge("n_pp", EdgeRelation::UsesType, "n_money"),
                edge("n_pp", EdgeRelation::Imports, "n_stripe"),
                edge("n_pp", EdgeRelation::Contains, "n_helper"), // excluded
                edge("n_fa", EdgeRelation::Calls, "n_r2"),
                edge("n_r2", EdgeRelation::Calls, "n_pp"), // cycle
                edge("n_stripe", EdgeRelation::Extends, "n_http"),
                edge("n_stripe", EdgeRelation::Calls, "n_native"), // TS -> Python dep
            ])
            .unwrap();
        store
    }

    fn names(c: &DependencyClosure) -> Vec<String> {
        let mut v: Vec<String> = c.nodes.iter().map(|n| n.name.clone()).collect();
        v.sort();
        v
    }

    #[test]
    fn language_tags_from_extension() {
        assert_eq!(language_of("a/b/c.ts"), "typescript");
        assert_eq!(language_of("x.tsx"), "tsx");
        assert_eq!(language_of("m.py"), "python");
        assert_eq!(language_of("s/main.rs"), "rust");
        assert_eq!(language_of("Makefile"), "unknown");
    }

    #[test]
    fn full_closure_follows_dep_edges_and_excludes_structural() {
        let store = seed();
        let c = dependency_closure(&store, "processPayment", 10, 0).unwrap();
        assert!(c.found);
        assert_eq!(c.language, "typescript", "root language");
        // formatAmount, Money, StripeClient (d1); round2, HttpClient, sign_blob (d2)
        assert_eq!(
            names(&c),
            vec![
                "HttpClient",
                "Money",
                "StripeClient",
                "formatAmount",
                "round2",
                "sign_blob"
            ]
        );
        // CONTAINS target is structural — never in the closure.
        assert!(!c.nodes.iter().any(|n| n.name == "helperBlock"));
        // The root itself never reappears despite the round2 -> processPayment cycle.
        assert!(!c.nodes.iter().any(|n| n.name == "processPayment"));
    }

    #[test]
    fn cross_language_dependency_is_tagged() {
        let store = seed();
        let c = dependency_closure(&store, "processPayment", 10, 0).unwrap();
        let native = c.nodes.iter().find(|n| n.name == "sign_blob").unwrap();
        assert_eq!(native.language, "python", "TS feature reaches a Python dep");
    }

    #[test]
    fn depth_bound_limits_hops() {
        let store = seed();
        let c = dependency_closure(&store, "processPayment", 1, 0).unwrap();
        // Only direct deps at depth 1.
        assert_eq!(names(&c), vec!["Money", "StripeClient", "formatAmount"]);
    }

    #[test]
    fn max_nodes_truncates() {
        let store = seed();
        let c = dependency_closure(&store, "processPayment", 10, 2).unwrap();
        assert!(c.truncated, "hit the node cap");
        assert_eq!(c.nodes.len(), 2);
    }

    #[test]
    fn missing_root_is_graceful() {
        let store = seed();
        let c = dependency_closure(&store, "doesNotExist", 10, 0).unwrap();
        assert!(!c.found);
        assert!(c.nodes.is_empty());
        assert_eq!(c.language, "unknown");
    }

    // --- Cross-project compatibility diff ---------------------------------

    /// A hand-built TS closure: two deps a target might have, one it won't.
    fn ts_closure() -> DependencyClosure {
        DependencyClosure {
            root: "processPayment".to_string(),
            language: "typescript".to_string(),
            found: true,
            nodes: vec![
                ClosureNode {
                    id: "n_fa".to_string(),
                    name: "formatAmount".to_string(),
                    kind: "FUNCTION".to_string(),
                    file: "src/payment.ts".to_string(),
                    language: "typescript".to_string(),
                    depth: 1,
                },
                ClosureNode {
                    id: "n_money".to_string(),
                    name: "Money".to_string(),
                    kind: "TYPE".to_string(),
                    file: "src/types.ts".to_string(),
                    language: "typescript".to_string(),
                    depth: 1,
                },
                ClosureNode {
                    id: "n_stripe".to_string(),
                    name: "StripeClient".to_string(),
                    kind: "CLASS".to_string(),
                    file: "src/stripe.ts".to_string(),
                    language: "typescript".to_string(),
                    depth: 1,
                },
            ],
            edges: vec![],
            truncated: false,
        }
    }

    /// A TS target that has formatAmount + Money but NOT StripeClient.
    fn ts_target() -> CozoStore {
        let store = CozoStore::new_in_memory().unwrap();
        store
            .bulk_insert_nodes(&[
                node("t_fa", "formatAmount", "METHOD", "app/money.ts"),
                node("t_money", "Money", "INTERFACE", "app/models.ts"),
                node("t_other", "unrelated", "FUNCTION", "app/misc.ts"),
            ])
            .unwrap();
        store
    }

    #[test]
    fn compat_classifies_satisfied_and_missing() {
        let report = compatibility_check(&ts_target(), &ts_closure()).unwrap();
        assert!(report.language_ok, "target has typescript");
        assert!(report.portable, "same-language port is feasible");

        let mut sat: Vec<&str> = report.satisfied.iter().map(|d| d.name.as_str()).collect();
        sat.sort();
        assert_eq!(sat, vec!["Money", "formatAmount"]);

        let missing: Vec<&str> = report.missing.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(missing, vec!["StripeClient"]);

        // Satisfied deps carry the target's own kind.
        let fa = report
            .satisfied
            .iter()
            .find(|d| d.name == "formatAmount")
            .unwrap();
        assert_eq!(fa.target_kind.as_deref(), Some("METHOD"));
        assert!(fa.present);
        // Missing deps have no target kind.
        assert!(
            report
                .missing
                .iter()
                .all(|d| !d.present && d.target_kind.is_none())
        );
    }

    #[test]
    fn compat_language_gate_detects_mismatch() {
        // A Python-only target can't take a TypeScript feature.
        let store = CozoStore::new_in_memory().unwrap();
        store
            .bulk_insert_nodes(&[
                node("p1", "handler", "FUNCTION", "svc/app.py"),
                node("p2", "Money", "CLASS", "svc/models.py"),
            ])
            .unwrap();
        let report = compatibility_check(&store, &ts_closure()).unwrap();
        assert!(!report.language_ok, "no typescript in a python target");
        assert!(!report.portable);
        assert_eq!(report.target_languages, vec!["python".to_string()]);
        // Name-based probe still finds Money (present regardless of language).
        assert!(report.satisfied.iter().any(|d| d.name == "Money"));
    }

    #[test]
    fn compat_language_gate_passes_when_target_has_source_language() {
        let report = compatibility_check(&ts_target(), &ts_closure()).unwrap();
        assert!(report.language_ok);
        assert!(report.target_languages.contains(&"typescript".to_string()));
    }
}
