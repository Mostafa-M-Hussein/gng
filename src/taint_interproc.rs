//! Cross-file interprocedural taint — a graph-wide pass that propagates taint
//! across `CALLS` boundaries and materializes `TAINTS` edges. Runs at index
//! completion behind `GL_TAINT_INTERPROC`. Reuses the per-function taint engine
//! (`crate::taint`) plus captured call arguments (`CallSite.args`).

use crate::cozo_store::CozoStore;
use crate::graph::GraphBuilder;
use crate::parser::{CodeParser, ElementKind, ParseResult};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// One function's taint-relevant summary, derived from a single parse.
pub struct FnSummary {
    pub node_id: String,
    pub name: String,
    /// (param index, sink category) — parameters that reach a sink.
    pub param_sinks: Vec<(usize, &'static str)>,
    /// Sink categories the function reaches from its own in-function sources.
    pub direct_sinks: Vec<&'static str>,
    /// The function's tainted local variables.
    pub tainted_locals: HashSet<String>,
    /// The function's parameter names, positionally (for param-level propagation).
    pub param_names: Vec<String>,
    /// Call sites: (callee bare name, positional arg identifiers).
    pub calls: Vec<(String, Vec<String>)>,
}

/// Bare last segment of a possibly-qualified callee (`a.b.run` -> `run`).
fn bare(callee: &str) -> &str {
    callee.rsplit([':', '.']).next().unwrap_or(callee)
}

/// Build summaries for every callable in one already-parsed file.
fn summaries_from_parse(file: &str, src: &str, parse: &ParseResult) -> Vec<FnSummary> {
    let builder = GraphBuilder;
    let lang = parse.language;
    let mut out = Vec::new();
    for el in &parse.elements {
        if !matches!(
            el.kind,
            ElementKind::Function | ElementKind::Method | ElementKind::Route
        ) {
            continue;
        }
        let name = el.name.clone();
        let node_id = builder.node_id_for(file, el, &parse.elements);
        let param_names: Vec<String> = el.parameters.iter().map(|p| p.name.clone()).collect();
        let param_sinks = crate::taint::param_sinks(src, &name, &param_names, lang)
            .into_iter()
            .map(|ps| (ps.param_index, ps.category))
            .collect();
        let direct_sinks: Vec<&'static str> = crate::taint::analyze(src, Some(&name), lang)
            .into_iter()
            .map(|f| f.category)
            .collect();
        let tainted_locals = crate::taint::tainted_locals(src, &name, lang);
        let calls = parse
            .calls
            .iter()
            .filter(|c| c.caller == name)
            .map(|c| (bare(&c.callee).to_string(), c.args.clone()))
            .collect();
        out.push(FnSummary {
            node_id,
            name,
            param_sinks,
            direct_sinks,
            tainted_locals,
            param_names,
            calls,
        });
    }
    out
}

/// The distinct indexed file paths (relative), from the graph.
#[allow(dead_code)]
fn indexed_files(store: &CozoStore) -> Vec<String> {
    let rows = match store.run_query("?[file_path] := *code_node{file_path}, file_path != ''") {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    let mut set: HashSet<String> = HashSet::new();
    for row in rows.rows {
        if let Some(f) = CozoStore::as_str(row[0].clone()) {
            set.insert(f);
        }
    }
    set.into_iter().collect()
}

/// Parse every indexed file once; return all summaries + a name→indices map.
#[allow(dead_code)]
fn build_summaries(
    store: &CozoStore,
    root: &Path,
) -> (Vec<FnSummary>, HashMap<String, Vec<usize>>) {
    let mut parser = CodeParser::new();
    let mut all: Vec<FnSummary> = Vec::new();
    for file in indexed_files(store) {
        let Ok(src) = std::fs::read_to_string(root.join(&file)) else {
            continue;
        };
        let Ok(parse) = parser.parse(Path::new(&file), &src) else {
            continue;
        };
        all.extend(summaries_from_parse(&file, &src, &parse));
    }
    let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, s) in all.iter().enumerate() {
        by_name.entry(s.name.clone()).or_default().push(i);
    }
    (all, by_name)
}

use crate::graph::{EdgeRelation, GraphChanges, GraphEdge, GraphNode};

/// Fixpoint over the call graph. Tracks, per function: which sink categories a
/// *source-introduced* value reaches (`reaches`), and which categories each
/// parameter reaches (`param_reaches`, the interprocedural summary that lets
/// taint cross multiple hops through pass-through functions). Returns
/// `(node_id, category)` for every function that introduces untrusted input
/// reaching a sink via a cross-file / multi-hop path (i.e. excluding the
/// intraproc `direct_sinks`, which the per-file pass already materialized).
fn propagate(
    summaries: &[FnSummary],
    by_name: &HashMap<String, Vec<usize>>,
) -> Vec<(String, &'static str)> {
    let n = summaries.len();
    let mut reaches: Vec<HashSet<&'static str>> = summaries
        .iter()
        .map(|s| s.direct_sinks.iter().copied().collect())
        .collect();
    let mut param_reaches: Vec<HashMap<usize, HashSet<&'static str>>> = (0..n)
        .map(|i| {
            let mut m: HashMap<usize, HashSet<&'static str>> = HashMap::new();
            for (pidx, cat) in &summaries[i].param_sinks {
                m.entry(*pidx).or_default().insert(*cat);
            }
            m
        })
        .collect();

    loop {
        let mut added = false;
        for i in 0..n {
            let s = &summaries[i];
            for (callee, args) in &s.calls {
                let Some(cands) = by_name.get(callee) else {
                    continue;
                };
                for &j in cands {
                    // Snapshot callee j's param reachability (j may equal i for
                    // recursion; snapshotting avoids an aliasing borrow).
                    let gp: Vec<(usize, Vec<&'static str>)> = param_reaches[j]
                        .iter()
                        .map(|(k, v)| (*k, v.iter().copied().collect()))
                        .collect();
                    for (pj, cats) in gp {
                        let Some(arg) = args.get(pj) else {
                            continue;
                        };
                        let barearg = arg.trim_start_matches(['$', '@', '&']);
                        let src_tainted =
                            crate::taint::is_source_name(barearg) || s.tainted_locals.contains(arg);
                        let as_param = s.param_names.iter().position(|p| p == arg);
                        for cat in cats {
                            if src_tainted && reaches[i].insert(cat) {
                                added = true;
                            }
                            if let Some(pi) = as_param {
                                if param_reaches[i].entry(pi).or_default().insert(cat) {
                                    added = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        if !added {
            break;
        }
    }

    let mut out = Vec::new();
    for i in 0..n {
        let direct: HashSet<&'static str> = summaries[i].direct_sinks.iter().copied().collect();
        for c in &reaches[i] {
            if !direct.contains(c) {
                out.push((summaries[i].node_id.clone(), *c));
            }
        }
    }
    out
}

/// Graph-wide cross-file taint pass: clear prior interproc edges, re-derive, and
/// insert `fn -> sink:<category>` `TAINTS` edges (`target_name="interproc"`) for
/// every function that carries untrusted input to a sink across files/hops.
pub fn recompute(store: &crate::backend::Store, project_root: &Path) -> anyhow::Result<()> {
    let Some(cozo) = store.cozo() else {
        return Ok(());
    };
    cozo.remove_edges_with_target_name("interproc");
    let (summaries, by_name) = build_summaries(cozo, project_root);
    let reaching = propagate(&summaries, &by_name);

    let mut changes = GraphChanges {
        file_path: String::new(),
        nodes: Vec::new(),
        edges: Vec::new(),
    };
    let mut seen_nodes: HashSet<String> = HashSet::new();
    let mut seen_edges: HashSet<(String, String)> = HashSet::new();
    for (fn_id, cat) in reaching {
        let target_id = format!("sink:{cat}");
        if seen_nodes.insert(target_id.clone()) {
            changes.nodes.push(GraphNode {
                id: target_id.clone(),
                name: cat.to_string(),
                kind: "taint_sink".to_string(),
                ..Default::default()
            });
        }
        if seen_edges.insert((fn_id.clone(), target_id.clone())) {
            changes.edges.push(GraphEdge {
                source_id: fn_id,
                target_id,
                relation: EdgeRelation::Taints,
                target_name: Some("interproc".to_string()),
                call_line: 0,
            });
        }
    }
    if !changes.edges.is_empty() {
        cozo.apply_changes_insert_only(&changes)?;
    }
    Ok(())
}

#[cfg(test)]
fn summaries_from_source(file: &str, src: &str) -> Vec<FnSummary> {
    let mut parser = CodeParser::new();
    let parse = parser
        .parse(std::path::Path::new(file), src)
        .expect("parses");
    summaries_from_parse(file, src, &parse)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_captures_param_sink_and_calls() {
        let src = "def handler(req):\n    run(req)\ndef run(x):\n    db.execute(x)\n";
        let summaries = summaries_from_source("app.py", src);
        let run = summaries
            .iter()
            .find(|s| s.name == "run")
            .expect("run summary");
        assert!(
            run.param_sinks.iter().any(|(i, c)| *i == 0 && *c == "sql"),
            "run param 0 reaches sql: {:?}",
            run.param_sinks
        );
        let handler = summaries
            .iter()
            .find(|s| s.name == "handler")
            .expect("handler");
        assert!(
            handler
                .calls
                .iter()
                .any(|(callee, args)| callee == "run" && args == &["req".to_string()]),
            "handler calls run(req): {:?}",
            handler.calls
        );
    }

    #[cfg(test)]
    fn propagate_for_test(files: &[(&str, &str)]) -> Vec<(String, &'static str)> {
        let mut all = Vec::new();
        for (f, s) in files {
            all.extend(summaries_from_source(f, s));
        }
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, s) in all.iter().enumerate() {
            by_name.entry(s.name.clone()).or_default().push(i);
        }
        propagate(&all, &by_name)
    }

    #[test]
    fn propagate_taints_entry_across_two_hops() {
        // handler(req) -> run(req) -> deeper(y) -> db.execute(y): 2 hops to a
        // sink. Only handler introduces untrusted input, so only handler is
        // flagged; run and deeper are conduits.
        let files = [
            ("routes.py", "def handler(req):\n    run(req)\n"),
            ("svc.py", "def run(x):\n    deeper(x)\n"),
            ("db.py", "def deeper(y):\n    db.execute(y)\n"),
        ];
        let edges = propagate_for_test(&files);
        assert!(
            edges
                .iter()
                .any(|(src, cat)| src.contains("handler") && *cat == "sql"),
            "handler taints sql across two hops: {edges:?}"
        );
        assert!(
            !edges
                .iter()
                .any(|(src, _)| src.contains("run") || src.contains("deeper")),
            "conduits (run/deeper) introduce no source, so no edge: {edges:?}"
        );
    }

    #[test]
    fn propagate_ignores_constant_and_clean_callee() {
        let files = [
            ("a.py", "def handler():\n    run(42)\n"),
            ("b.py", "def run(x):\n    db.execute(x)\n"),
            ("c.py", "def caller(req):\n    safe(req)\n"),
            ("d.py", "def safe(x):\n    return x + 1\n"),
        ];
        let edges = propagate_for_test(&files);
        assert!(
            !edges.iter().any(|(s, _)| s.contains("handler")),
            "constant arg => no taint: {edges:?}"
        );
        assert!(
            !edges.iter().any(|(s, _)| s.contains("caller")),
            "clean callee => no taint: {edges:?}"
        );
    }

    #[test]
    fn propagate_via_tainted_local() {
        // handler assigns req to a local, then passes the local across a file.
        let files = [
            ("h.py", "def handler(req):\n    q = req\n    run(q)\n"),
            ("r.py", "def run(x):\n    db.execute(x)\n"),
        ];
        let edges = propagate_for_test(&files);
        assert!(
            edges
                .iter()
                .any(|(s, c)| s.contains("handler") && *c == "sql"),
            "tainted local passed cross-file taints the entry: {edges:?}"
        );
    }

    #[test]
    fn build_summaries_reads_store_files_and_propagates_crossfile() {
        use crate::cozo_store::CozoStore;
        use crate::graph::GraphNode;
        let dir = std::env::temp_dir().join(format!("cfti-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("routes.py"), "def handler(req):\n    run(req)\n").unwrap();
        std::fs::write(dir.join("db.py"), "def run(x):\n    db.execute(x)\n").unwrap();

        let store = CozoStore::new_in_memory().unwrap();
        store
            .bulk_insert_nodes(&[
                GraphNode {
                    id: "routes_handler".to_string(),
                    name: "handler".to_string(),
                    kind: "FUNCTION".to_string(),
                    file_path: "routes.py".to_string(),
                    ..Default::default()
                },
                GraphNode {
                    id: "db_run".to_string(),
                    name: "run".to_string(),
                    kind: "FUNCTION".to_string(),
                    file_path: "db.py".to_string(),
                    ..Default::default()
                },
            ])
            .unwrap();

        let (summaries, by_name) = build_summaries(&store, &dir);
        assert!(
            summaries.iter().any(|s| s.name == "handler"),
            "handler summarized"
        );
        assert!(
            summaries.iter().any(|s| s.name == "run"),
            "run summarized (other file)"
        );
        let edges = propagate(&summaries, &by_name);
        assert!(
            edges
                .iter()
                .any(|(s, c)| s.contains("handler") && *c == "sql"),
            "cross-file: handler taints sql through run: {edges:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
