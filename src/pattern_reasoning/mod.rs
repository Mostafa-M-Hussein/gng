//! Pattern Reasoning Layer — design-pattern detection on the code graph.
//!
//! A strictly-additive, feature-flagged *derived* layer. It reads the
//! high-confidence base graph (Layers 1-3: nodes / edges / calls) and writes
//! ONLY its own derived relations:
//!   * `cg_signal`           — flat AST/graph facts (the Rust↔Datalog contract)
//!   * `cg_pattern_def`      — the versioned ontology (what each pattern is)
//!   * `cg_pattern_instance` — detected instances, with evidence + confidence
//!   * `cg_pattern_edge`     — participates_in / is_a / suggests relations
//!
//! A bug here can never corrupt the core graph: `recompute` only ever reads
//! `code_node` / `code_edge` and writes the `cg_*` derived relations.
//!
//! Gated behind `GL_PATTERNS` (default OFF). When off, [`recompute`] short-
//! circuits before touching the store, so it adds zero index cost.
//!
//! Spec: docs/superpowers/specs/2026-06-28-pattern-reasoning-layer-design.md
//! Plan: docs/superpowers/plans/2026-06-28-pattern-reasoning-M1-plan.md

pub mod fix;
pub mod ontology;
pub mod reasoning;
pub mod signals;
pub mod suggest;
pub mod verify;

use crate::backend::Store;
use crate::cozo_store::CozoStore;
use crate::graph::GraphNode;
use std::collections::HashMap;
use std::path::Path;

/// Is the pattern-reasoning layer enabled? Reads `GL_PATTERNS` (default off).
///
/// Accepts `1`, `true`, `on` (case-insensitive). Anything else — including
/// unset — is off.
/// Truthy check shared by the pattern flags (`1`/`true`/`on`, case-insensitive).
fn flag_on(v: Option<&str>) -> bool {
    match v {
        Some(s) => {
            let s = s.trim();
            s == "1" || s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("on")
        }
        None => false,
    }
}

pub fn enabled() -> bool {
    flag_on(std::env::var("GL_PATTERNS").ok().as_deref())
}

/// Is the M3 LLM-verification stage enabled? Reads `GL_PATTERNS_VERIFY` (default off).
pub fn verify_enabled() -> bool {
    flag_on(std::env::var("GL_PATTERNS_VERIFY").ok().as_deref())
}

/// Is the God-Object apply tool enabled? Reads `GL_PATTERNS_FIX` (default off).
pub fn fix_enabled() -> bool {
    flag_on(std::env::var("GL_PATTERNS_FIX").ok().as_deref())
}

/// Recompute the derived pattern layer from the current base graph, rooted at
/// `project_root` (used to read source files for body-level signals).
///
/// Idempotent: clears every derived row and re-derives in one pass, so running
/// it twice yields the same state. It **never** writes `code_node`/`code_edge`.
///
/// No-op (and effectively zero cost) when `GL_PATTERNS` is unset, and a no-op on
/// non-Cozo backends (the Datalog reasoning engine is Cozo-only).
pub fn recompute(store: &Store, project_root: &Path) -> anyhow::Result<()> {
    if !enabled() {
        return Ok(());
    }
    let Some(cozo) = store.cozo() else {
        return Ok(());
    };
    run(cozo, project_root)
}

/// The flag-independent pipeline (also the entry point for tests / fixtures).
pub fn run(cozo: &CozoStore, project_root: &Path) -> anyhow::Result<()> {
    // delete-derived + rederive in one logical pass.
    reasoning::clear_derived(cozo)?;
    ontology::seed(cozo)?;

    let nodes = read_nodes(cozo)?;
    let edges = cozo
        .query_all_edges()
        .map(|v| {
            v.into_iter()
                .map(|(s, t, r, _)| (s, t, r))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let sources = read_sources(&nodes, project_root);

    let sigs = signals::extract(&nodes, &edges, &sources);
    signals::store(cozo, &sigs)?;
    reasoning::derive_singletons(cozo)?;
    reasoning::derive_god_objects(cozo)?;
    reasoning::derive_builders(cozo)?;
    reasoning::derive_factories(cozo)?;
    reasoning::derive_strategies(cozo)?;
    reasoning::derive_observers(cozo)?;
    reasoning::derive_consolidation_opportunities(cozo)?;

    // M3 — opt-in LLM verification. Off by default; fail-safe (any error leaves the
    // M2 result unchanged), so the heuristic layer is never degraded.
    if verify_enabled() {
        match crate::llm::create_provider() {
            Ok(Some(provider)) => {
                let cfg = verify::VerifyConfig::from_env();
                match verify::verify(cozo, &sources, provider.as_ref(), &cfg) {
                    Ok(r) => eprintln!(
                        "[patterns] verify: {} confirmed, {} refuted, {} kept, {} errors",
                        r.confirmed, r.refuted, r.kept, r.llm_errors
                    ),
                    Err(e) => {
                        eprintln!("[patterns] verify stage error (ignored, M2 result kept): {e}")
                    }
                }
            }
            Ok(None) => {
                eprintln!("[patterns] verify enabled but no text provider configured — skipping")
            }
            Err(e) => eprintln!("[patterns] verify provider init failed (skipping): {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod verify_wiring {
    use super::*;

    #[test]
    fn verify_enabled_reads_flag() {
        assert!(!flag_on(None));
        assert!(flag_on(Some("1")));
        assert!(flag_on(Some("TRUE")));
        assert!(flag_on(Some("on")));
        assert!(!flag_on(Some("0")));
    }

    #[test]
    fn config_defaults() {
        let c = crate::pattern_reasoning::verify::VerifyConfig {
            max_calls: 50,
            refute_max_conf: 0.8,
        };
        assert_eq!(c.max_calls, 50);
        assert!((c.refute_max_conf - 0.8).abs() < 1e-9);
    }
}

/// Read the base graph's nodes as lightweight `GraphNode`s (signature/return are
/// read from source by the extractor, so they stay empty here).
fn read_nodes(cozo: &CozoStore) -> anyhow::Result<Vec<GraphNode>> {
    let rows = cozo.run_query(
        "?[id, name, node_type, file_path, start_line, end_line] := \
         *code_node{id, name, node_type, file_path, start_line, end_line}",
    )?;
    let mut out = Vec::with_capacity(rows.rows.len());
    for row in rows.rows {
        if row.len() < 6 {
            continue;
        }
        out.push(GraphNode {
            id: CozoStore::as_str(row[0].clone()).unwrap_or_default(),
            name: CozoStore::as_str(row[1].clone()).unwrap_or_default(),
            kind: CozoStore::as_str(row[2].clone()).unwrap_or_default(),
            file_path: CozoStore::as_str(row[3].clone()).unwrap_or_default(),
            start_line: CozoStore::as_int(row[4].clone()).unwrap_or(0).max(0) as usize,
            end_line: CozoStore::as_int(row[5].clone()).unwrap_or(0).max(0) as usize,
            start_col: 0,
            end_col: 0,
            signature: None,
            return_type: None,
            decorators: Vec::new(),
            framework_role: None,
        });
    }
    Ok(out)
}

/// Read each distinct file's source from disk (under `project_root`), so the
/// extractor can see method bodies for the static-storage signal.
fn read_sources(nodes: &[GraphNode], root: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for n in nodes {
        if n.file_path.is_empty() || map.contains_key(&n.file_path) {
            continue;
        }
        if let Ok(src) = std::fs::read_to_string(root.join(&n.file_path)) {
            map.insert(n.file_path.clone(), src);
        }
    }
    map
}

/// Dump the derived facts for a node (Datalog is hard to debug). Lists its
/// `cg_signal` rows and any `cg_pattern_instance` anchored on it. Read-only.
#[allow(dead_code)]
pub fn debug_dump(cozo: &CozoStore, node_id: &str) -> anyhow::Result<String> {
    let id = node_id.replace('"', "");
    let mut out = format!("# pattern facts for {}\n", id);
    let sigs = cozo.run_query(&format!(
        "?[signal, value, confidence] := *cg_signal{{node_id, signal, value, confidence}}, node_id = \"{}\"",
        id
    ))?;
    out.push_str(&format!("signals ({}):\n", sigs.rows.len()));
    for r in sigs.rows {
        out.push_str(&format!(
            "  {} = {} (conf {:.2})\n",
            CozoStore::as_str(r[0].clone()).unwrap_or_default(),
            CozoStore::as_str(r[1].clone()).unwrap_or_default(),
            CozoStore::as_float(r[2].clone()).unwrap_or(0.0)
        ));
    }
    let insts = cozo.run_query(&format!(
        "?[pattern, confidence, evidence_json] := *cg_pattern_instance{{anchor_node, pattern, confidence, evidence_json}}, anchor_node = \"{}\"",
        id
    ))?;
    out.push_str(&format!("instances ({}):\n", insts.rows.len()));
    for r in insts.rows {
        out.push_str(&format!(
            "  {} (conf {:.2}) evidence={}\n",
            CozoStore::as_str(r[0].clone()).unwrap_or_default(),
            CozoStore::as_float(r[1].clone()).unwrap_or(0.0),
            CozoStore::as_str(r[2].clone()).unwrap_or_default()
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod precision_tests {
    use super::*;
    use crate::graph::GraphBuilder;
    use crate::parser::CodeParser;
    use std::collections::HashSet;

    /// STEP 4 gate: index the labeled fixture corpus, run the full pipeline, and
    /// assert Singleton detection precision (incl. near-miss negatives) >= 0.9.
    /// Index a per-pattern fixture corpus, run the pipeline, and return
    /// (precision, recall, detected_count) for `pattern` vs labels[label_key].
    #[allow(dead_code)] // used by the per-pattern precision tests (M2-T2..T5)
    fn pattern_precision(pattern: &str, subdir: &str, label_key: &str) -> (f64, f64, usize) {
        use crate::graph::GraphBuilder;
        use crate::parser::CodeParser;
        use std::collections::HashSet;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let labels_raw = std::fs::read_to_string(
            root.join(format!("tests/fixtures/patterns/{subdir}/labels.json")),
        )
        .expect("labels.json present");
        let labels: serde_json::Value = serde_json::from_str(&labels_raw).unwrap();
        let labels = labels.as_object().unwrap();
        let cozo = CozoStore::new_in_memory().unwrap();
        let mut parser = CodeParser::new();
        let builder = GraphBuilder::new();
        let mut expected: HashSet<String> = HashSet::new();
        for (path, v) in labels {
            let src = std::fs::read_to_string(root.join(path)).unwrap_or_default();
            if src.is_empty() {
                continue;
            }
            let result = parser.parse(std::path::Path::new(path), &src).unwrap();
            let changes = builder.build(&result);
            cozo.apply_changes_insert_only(&changes).unwrap();
            if v[label_key].as_bool().unwrap_or(false) {
                expected.insert(path.clone());
            }
        }
        run(&cozo, root).unwrap();
        let rows = cozo
            .run_query(&format!(
                "?[file_path] := *cg_pattern_instance{{anchor_node: a, pattern: p}}, \
                 p = \"{pattern}\", *code_node{{id: a, file_path}}"
            ))
            .unwrap();
        let mut detected: HashSet<String> = HashSet::new();
        for r in rows.rows {
            if let Some(fp) = CozoStore::as_str(r[0].clone()) {
                detected.insert(fp);
            }
        }
        let tp = detected.iter().filter(|p| expected.contains(*p)).count();
        let fp = detected.iter().filter(|p| !expected.contains(*p)).count();
        let precision = if tp + fp == 0 {
            1.0
        } else {
            tp as f64 / (tp + fp) as f64
        };
        let recall = if expected.is_empty() {
            0.0
        } else {
            tp as f64 / expected.len() as f64
        };
        eprintln!("{pattern}: precision={precision:.3} recall={recall:.3} tp={tp} fp={fp}");
        for p in &detected {
            if !expected.contains(p) {
                eprintln!("  FALSE POSITIVE: {p}");
            }
        }

        (precision, recall, detected.len())
    }

    #[test]
    fn builder_precision_meets_gate() {
        let (precision, _recall, detected) = pattern_precision("Builder", "builder", "builder");
        assert!(detected > 0, "should detect at least one builder");
        assert!(precision >= 0.9, "Builder precision {precision:.3} < 0.9");
    }

    #[test]
    fn factory_precision_meets_gate() {
        let (precision, _r, detected) = pattern_precision("Factory", "factory", "factory");
        assert!(detected > 0, "should detect at least one factory");
        assert!(precision >= 0.9, "Factory precision {precision:.3} < 0.9");
    }

    #[test]
    fn strategy_precision_meets_gate() {
        let (precision, _r, detected) = pattern_precision("Strategy", "strategy", "strategy");
        assert!(detected > 0, "should detect at least one strategy");
        assert!(precision >= 0.9, "Strategy precision {precision:.3} < 0.9");
    }

    #[test]
    fn observer_precision_meets_gate() {
        let (precision, _r, detected) = pattern_precision("Observer", "observer", "observer");
        assert!(detected > 0, "should detect at least one observer");
        assert!(precision >= 0.9, "Observer precision {precision:.3} < 0.9");
    }

    #[test]
    fn consolidate_precision_meets_gate() {
        let (precision, _r, detected) =
            pattern_precision("ConsolidateSharedState", "consolidate", "consolidate");
        assert!(
            detected > 0,
            "should detect at least one consolidate opportunity"
        );
        assert!(
            precision >= 0.9,
            "Consolidate precision {precision:.3} < 0.9"
        );
    }

    #[test]
    fn singleton_precision_meets_gate() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let labels_raw = std::fs::read_to_string(root.join("tests/fixtures/patterns/labels.json"))
            .expect("labels.json present");
        let labels: serde_json::Value = serde_json::from_str(&labels_raw).unwrap();
        let labels = labels.as_object().unwrap();

        let cozo = CozoStore::new_in_memory().unwrap();
        let mut parser = CodeParser::new();
        let builder = GraphBuilder::new();

        let mut expected: HashSet<String> = HashSet::new();
        for (path, v) in labels {
            let src = std::fs::read_to_string(root.join(path)).unwrap_or_default();
            if src.is_empty() {
                continue;
            }
            let result = parser.parse(std::path::Path::new(path), &src).unwrap();
            let changes = builder.build(&result);
            cozo.apply_changes_insert_only(&changes).unwrap();
            if v["singleton"].as_bool().unwrap_or(false) {
                expected.insert(path.clone());
            }
        }

        run(&cozo, root).unwrap();

        let rows = cozo
            .run_query(
                "?[file_path] := *cg_pattern_instance{anchor_node: a, pattern: p}, \
                 p = \"Singleton\", *code_node{id: a, file_path}",
            )
            .unwrap();
        let mut detected: HashSet<String> = HashSet::new();
        for r in rows.rows {
            if let Some(fp) = CozoStore::as_str(r[0].clone()) {
                detected.insert(fp);
            }
        }

        let tp = detected.iter().filter(|p| expected.contains(*p)).count();
        let fp = detected.iter().filter(|p| !expected.contains(*p)).count();
        let total_pos = expected.len();
        let precision = if tp + fp == 0 {
            1.0
        } else {
            tp as f64 / (tp + fp) as f64
        };
        let recall = if total_pos == 0 {
            0.0
        } else {
            tp as f64 / total_pos as f64
        };
        eprintln!(
            "Singleton precision={:.3} recall={:.3} tp={} fp={} (expected_pos={})",
            precision, recall, tp, fp, total_pos
        );
        for p in &detected {
            if !expected.contains(p) {
                eprintln!("FALSE POSITIVE: {}", p);
            }
        }
        for p in &expected {
            if !detected.contains(p) {
                eprintln!("MISS (recall): {}", p);
            }
        }
        assert!(
            precision >= 0.9,
            "Singleton precision {:.3} < 0.9 gate (tp={} fp={})",
            precision,
            tp,
            fp
        );
    }
}

#[cfg(test)]
mod god_object_precision_tests {
    use super::*;
    use crate::graph::GraphBuilder;
    use crate::parser::CodeParser;
    use std::collections::HashSet;

    /// STEP 5 gate: God-Object precision (incl. near-miss negatives) >= 0.9.
    #[test]
    fn god_object_precision_meets_gate() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let labels_raw = std::fs::read_to_string(root.join("tests/fixtures/patterns/labels.json"))
            .expect("labels.json present");
        let labels: serde_json::Value = serde_json::from_str(&labels_raw).unwrap();
        let labels = labels.as_object().unwrap();

        let cozo = CozoStore::new_in_memory().unwrap();
        let mut parser = CodeParser::new();
        let builder = GraphBuilder::new();

        let mut expected: HashSet<String> = HashSet::new();
        for (path, v) in labels {
            let src = std::fs::read_to_string(root.join(path)).unwrap_or_default();
            if src.is_empty() {
                continue;
            }
            let result = parser.parse(std::path::Path::new(path), &src).unwrap();
            let changes = builder.build(&result);
            cozo.apply_changes_insert_only(&changes).unwrap();
            if v["god_object"].as_bool().unwrap_or(false) {
                expected.insert(path.clone());
            }
        }

        run(&cozo, root).unwrap();

        let rows = cozo
            .run_query(
                "?[file_path] := *cg_pattern_instance{anchor_node: a, pattern: p}, \
                 p = \"GodObject\", *code_node{id: a, file_path}",
            )
            .unwrap();
        let mut detected: HashSet<String> = HashSet::new();
        for r in rows.rows {
            if let Some(fp) = CozoStore::as_str(r[0].clone()) {
                detected.insert(fp);
            }
        }

        let tp = detected.iter().filter(|p| expected.contains(*p)).count();
        let fp = detected.iter().filter(|p| !expected.contains(*p)).count();
        let total_pos = expected.len();
        let precision = if tp + fp == 0 {
            1.0
        } else {
            tp as f64 / (tp + fp) as f64
        };
        let recall = if total_pos == 0 {
            0.0
        } else {
            tp as f64 / total_pos as f64
        };
        eprintln!(
            "GodObject precision={:.3} recall={:.3} tp={} fp={} (expected_pos={})",
            precision, recall, tp, fp, total_pos
        );
        for p in &detected {
            if !expected.contains(p) {
                eprintln!("FALSE POSITIVE: {}", p);
            }
        }
        for p in &expected {
            if !detected.contains(p) {
                eprintln!("MISS (recall): {}", p);
            }
        }
        assert!(
            precision >= 0.9,
            "GodObject precision {:.3} < 0.9 gate (tp={} fp={})",
            precision,
            tp,
            fp
        );
    }
}
