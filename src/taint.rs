//! Taint layer (#9) — the security view over the data-flow graph.
//!
//! Builds on the intra-procedural def-use layer ([`crate::dataflow_resolver`]):
//! a *source* (untrusted input — a request/param/env read) that reaches a
//! *sink* (a dangerous call — SQL exec, shell, `eval`, DOM write) along def-use
//! edges is a candidate injection path. This is the raw material of the security
//! audit ("does user input reach `execute()` unsanitized?").
//!
//! Taint propagates through assignments: if a tainted value is *used* on a line
//! that *defines* another variable, that variable becomes tainted too (a
//! fixpoint over the def-use pairs). A finding is emitted when any tainted
//! variable is used on a line that matches a sink.
//!
//! ## Conservative by construction
//!
//! Sources and sinks are matched from deliberately narrow keyword sets — a missed
//! path is acceptable, a fabricated one is not. This is a heuristic *lead
//! generator* for review, not a proof; findings are labeled by category, never
//! auto-acted on.

use crate::config::Language;
use crate::dataflow_resolver::{self, DefUse};
use crate::graph::{EdgeRelation, GraphBuilder, GraphEdge, GraphNode};
use crate::parser::{ElementKind, ParseResult};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

/// One candidate source→sink taint path within a function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaintFinding {
    /// Enclosing function name.
    pub function: String,
    /// The tainted variable used at the sink.
    pub variable: String,
    /// 1-indexed line where that variable was defined (its taint entry point).
    pub source_line: usize,
    /// Sink category: `sql` | `command` | `eval` | `xss` | `deserialize`.
    pub category: &'static str,
    /// The sink keyword that matched (e.g. `execute`, `system`).
    pub sink: String,
    /// 1-indexed line of the sink.
    pub sink_line: usize,
}

/// Variable names that are, by convention, untrusted input.
const SOURCE_NAMES: &[&str] = &[
    "req",
    "request",
    "input",
    "args",
    "argv",
    "params",
    "param",
    "body",
    "query",
    "form",
    "payload",
    "userinput",
    "user_input",
    "stdin",
    "headers",
    "header",
    "cookie",
    "cookies",
    "untrusted",
];

/// Sink patterns → category. Kept narrow: each is a well-known dangerous call.
const SINKS: &[(&str, &str)] = &[
    (r"\bexecute\s*\(", "sql"),
    (r"\bexecutemany\s*\(", "sql"),
    (r"\braw_?sql\s*\(", "sql"),
    (r"\.query\s*\(", "sql"),
    (r"\.raw\s*\(", "sql"),
    (r"\beval\s*\(", "eval"),
    (r"\bexec\s*\(", "eval"),
    (r"\bFunction\s*\(", "eval"),
    (r"\bsystem\s*\(", "command"),
    (r"\bpopen\s*\(", "command"),
    (r"\bspawn\w*\s*\(", "command"),
    (r"os\.system", "command"),
    (r"subprocess\.", "command"),
    (r"child_process", "command"),
    (r"Runtime\.getRuntime", "command"),
    (r"\.innerHTML", "xss"),
    (r"dangerouslySetInnerHTML", "xss"),
    (r"\bpickle\.loads?\s*\(", "deserialize"),
    (r"yaml\.load\s*\(", "deserialize"),
];

fn source_call_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(getenv|os\.environ|process\.env|request\.|req\.|\binput\s*\(|readline|scanf|argv|params\[|\.body|\.query|getparameter|\$_(get|post|request|cookie))",
        )
        .expect("source-call regex is valid")
    })
}

fn sink_res() -> &'static Vec<(Regex, &'static str)> {
    static RES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RES.get_or_init(|| {
        SINKS
            .iter()
            .filter_map(|(pat, cat)| Regex::new(pat).ok().map(|re| (re, *cat)))
            .collect()
    })
}

/// Analyze one function (`function = Some`) or every function (`None`) in
/// `source` for the given language, returning candidate taint paths.
pub fn analyze(source: &str, function: Option<&str>, lang: Language) -> Vec<TaintFinding> {
    let pairs = match function {
        Some(f) => dataflow_resolver::resolve_named(source, f, lang),
        None => dataflow_resolver::resolve_defuse(source, lang),
    };
    if pairs.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = source.lines().collect();

    // Group def-use pairs by enclosing function.
    let mut by_fn: HashMap<&str, Vec<&DefUse>> = HashMap::new();
    for p in &pairs {
        by_fn.entry(p.function.as_str()).or_default().push(p);
    }

    let mut findings = Vec::new();
    for (func, fpairs) in by_fn {
        findings.extend(analyze_one(func, &fpairs, &lines));
    }
    findings.sort_by(|a, b| {
        a.function
            .cmp(&b.function)
            .then(a.sink_line.cmp(&b.sink_line))
            .then(a.variable.cmp(&b.variable))
    });
    findings.dedup();
    findings
}

/// A parameter of a function that reaches a dangerous sink inside its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamSink {
    /// 0-based positional index of the parameter.
    pub param_index: usize,
    /// Sink category the parameter reaches.
    pub category: &'static str,
    /// The matched sink keyword.
    pub sink: String,
}

/// Which of `param_names` (positional) reach a sink inside `function`. Seeds
/// taint on one parameter at a time so each finding maps to a parameter index.
pub fn param_sinks(
    source: &str,
    function: &str,
    param_names: &[String],
    lang: Language,
) -> Vec<ParamSink> {
    let pairs = dataflow_resolver::resolve_named(source, function, lang);
    if pairs.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = source.lines().collect();
    let fpairs: Vec<&DefUse> = pairs.iter().filter(|p| p.function == function).collect();
    let mut out = Vec::new();
    for (i, pname) in param_names.iter().enumerate() {
        let bare_target = pname.trim_start_matches(['$', '@', '&']).to_string();
        let findings = analyze_one_with(function, &fpairs, &lines, |bare, _| {
            bare == bare_target.as_str()
        });
        for f in findings {
            out.push(ParamSink {
                param_index: i,
                category: f.category,
                sink: f.sink,
            });
        }
    }
    out
}

/// True if `bare` (a `$`/`@`/`&`-stripped identifier) is a conventional
/// untrusted-input source name.
pub fn is_source_name(bare: &str) -> bool {
    SOURCE_NAMES.contains(&bare)
}

/// The set of a function's variables tainted by an in-function source — its
/// parameters/vars named like untrusted input, plus anything that flows from
/// them. Used by the cross-file pass to decide whether an argument is tainted.
pub fn tainted_locals(source: &str, function: &str, lang: Language) -> HashSet<String> {
    let pairs = dataflow_resolver::resolve_named(source, function, lang);
    let lines: Vec<&str> = source.lines().collect();
    let fpairs: Vec<&DefUse> = pairs.iter().filter(|p| p.function == function).collect();

    let mut defined_on: HashMap<usize, HashSet<String>> = HashMap::new();
    let mut def_line_of: HashMap<String, usize> = HashMap::new();
    for p in &fpairs {
        defined_on
            .entry(p.def_line)
            .or_default()
            .insert(p.variable.clone());
        def_line_of
            .entry(p.variable.clone())
            .and_modify(|l| {
                if p.def_line < *l {
                    *l = p.def_line
                }
            })
            .or_insert(p.def_line);
    }

    let mut tainted: HashSet<String> = HashSet::new();
    for (var, &dline) in &def_line_of {
        let bare = var.trim_start_matches(['$', '@', '&']);
        if SOURCE_NAMES.contains(&bare) || source_call_re().is_match(line_text(&lines, dline)) {
            tainted.insert(var.clone());
        }
    }
    loop {
        let mut added = false;
        for p in &fpairs {
            if tainted.contains(&p.variable) {
                if let Some(defs) = defined_on.get(&p.use_line) {
                    for d in defs {
                        if tainted.insert(d.clone()) {
                            added = true;
                        }
                    }
                }
            }
        }
        if !added {
            break;
        }
    }
    tainted
}

fn line_text<'a>(lines: &'a [&'a str], line: usize) -> &'a str {
    line.checked_sub(1)
        .and_then(|i| lines.get(i))
        .copied()
        .unwrap_or("")
}

fn analyze_one(func: &str, pairs: &[&DefUse], lines: &[&str]) -> Vec<TaintFinding> {
    analyze_one_with(func, pairs, lines, |bare, dline| {
        SOURCE_NAMES.contains(&bare) || source_call_re().is_match(line_text(lines, dline))
    })
}

/// Core taint pass with a caller-supplied seed predicate `is_seed(bare_var,
/// def_line)`. Intraprocedural analysis seeds on source names; parameter-sink
/// summaries seed on a single parameter name.
fn analyze_one_with<F: Fn(&str, usize) -> bool>(
    func: &str,
    pairs: &[&DefUse],
    lines: &[&str],
    is_seed: F,
) -> Vec<TaintFinding> {
    // vars defined on a given line, and each var's earliest def line.
    let mut defined_on: HashMap<usize, HashSet<String>> = HashMap::new();
    let mut def_line_of: HashMap<String, usize> = HashMap::new();
    for p in pairs {
        defined_on
            .entry(p.def_line)
            .or_default()
            .insert(p.variable.clone());
        def_line_of
            .entry(p.variable.clone())
            .and_modify(|l| {
                if p.def_line < *l {
                    *l = p.def_line
                }
            })
            .or_insert(p.def_line);
    }

    // Seed taint: a variable is a source if its name is conventionally untrusted,
    // or the line that defines it reads external input.
    let mut tainted: HashSet<String> = HashSet::new();
    for (var, &dline) in &def_line_of {
        let bare = var.trim_start_matches(['$', '@', '&']);
        if is_seed(bare, dline) {
            tainted.insert(var.clone());
        }
    }

    // Fixpoint: if a tainted var is used on a line that defines another var, that
    // var inherits taint.
    loop {
        let mut added = false;
        for p in pairs {
            if tainted.contains(&p.variable) {
                if let Some(defs) = defined_on.get(&p.use_line) {
                    for d in defs {
                        if tainted.insert(d.clone()) {
                            added = true;
                        }
                    }
                }
            }
        }
        if !added {
            break;
        }
    }

    // Emit: a tainted variable used on a sink line.
    let mut out = Vec::new();
    let mut seen: HashSet<(String, usize)> = HashSet::new();
    for p in pairs {
        if !tainted.contains(&p.variable) {
            continue;
        }
        let text = line_text(lines, p.use_line);
        for (re, cat) in sink_res() {
            if let Some(m) = re.find(text) {
                if seen.insert((p.variable.clone(), p.use_line)) {
                    let sink = m
                        .as_str()
                        .trim_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != '_')
                        .to_string();
                    out.push(TaintFinding {
                        function: func.to_string(),
                        variable: p.variable.clone(),
                        source_line: *def_line_of.get(&p.variable).unwrap_or(&p.use_line),
                        category: cat,
                        sink,
                        sink_line: p.use_line,
                    });
                }
                break;
            }
        }
    }
    out
}

/// Render findings as a compact human-readable report.
pub fn format_findings(findings: &[TaintFinding]) -> String {
    if findings.is_empty() {
        return "No taint paths found (untrusted input reaching a dangerous sink).".to_string();
    }
    let mut out = format!("{} candidate taint path(s):\n", findings.len());
    for f in findings {
        out.push_str(&format!(
            "  [{}] {} (L{}) → {} at L{} in {}\n",
            f.category, f.variable, f.source_line, f.sink, f.sink_line, f.function
        ));
    }
    out.push_str("\n(Heuristic leads for review — not proof; verify each before acting.)\n");
    out
}

fn is_callable(kind: ElementKind) -> bool {
    matches!(
        kind,
        ElementKind::Function | ElementKind::Method | ElementKind::Route
    )
}

/// Node id of the nearest *preceding* callable enclosing `line` (start_line <=
/// line, maximal start_line). Falls back to the file node. Nearest-preceding —
/// not a start<=line<=end bound — avoids attributing body statements to the file
/// node when a parser reports a signature-only end_line.
fn enclosing_id(
    file_path: &str,
    line: usize,
    parse: &ParseResult,
    builder: &GraphBuilder,
) -> String {
    let enclosing = parse
        .elements
        .iter()
        .filter(|e| is_callable(e.kind) && e.start_line <= line)
        .max_by_key(|e| e.start_line);
    match enclosing {
        Some(e) => builder.node_id_for(file_path, e, &parse.elements),
        None => builder.file_node_id(file_path),
    }
}

/// Materialize this file's taint findings as graph edges: each tainted function
/// `--TAINTS-->` a per-category `sink:<category>` node. Pure — no filesystem, no
/// async. Languages `analyze` doesn't support yield empty vecs.
pub fn resolve(
    file_path: &str,
    content: &str,
    parse: &ParseResult,
    builder: &GraphBuilder,
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let findings = analyze(content, None, parse.language);
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut seen_nodes: HashSet<String> = HashSet::new();
    let mut seen_edges: HashSet<(String, String, &'static str)> = HashSet::new();

    for f in &findings {
        // The sink site belongs to the function we flag.
        let source_id = enclosing_id(file_path, f.sink_line, parse, builder);
        let target_id = format!("sink:{}", f.category);
        if seen_nodes.insert(target_id.clone()) {
            nodes.push(GraphNode {
                id: target_id.clone(),
                name: f.category.to_string(),
                kind: "taint_sink".to_string(),
                file_path: file_path.to_string(),
                start_line: f.sink_line,
                end_line: f.sink_line,
                ..Default::default()
            });
        }
        let relation = EdgeRelation::Taints;
        if seen_edges.insert((source_id.clone(), target_id.clone(), relation.as_str())) {
            edges.push(GraphEdge {
                source_id,
                target_id,
                relation,
                target_name: Some(f.sink.clone()),
                call_line: f.sink_line,
            });
        }
    }
    // Interprocedural (same-file, single-hop): an untrusted argument passed to a
    // same-file function whose matching parameter reaches a sink taints the caller.
    let funcs_by_name: std::collections::HashMap<&str, &crate::parser::CodeElement> = parse
        .elements
        .iter()
        .filter(|e| is_callable(e.kind))
        .map(|e| (e.name.as_str(), e))
        .collect();
    let mut summary_cache: HashMap<String, Vec<ParamSink>> = HashMap::new();
    for call in &parse.calls {
        let callee_bare = call
            .callee
            .rsplit([':', '.'])
            .next()
            .unwrap_or(call.callee.as_str());
        let Some(g) = funcs_by_name.get(callee_bare) else {
            continue;
        };
        let summary = summary_cache
            .entry(callee_bare.to_string())
            .or_insert_with(|| {
                let pnames: Vec<String> = g.parameters.iter().map(|p| p.name.clone()).collect();
                param_sinks(content, callee_bare, &pnames, parse.language)
            });
        for ps in summary.iter() {
            let Some(arg) = call.args.get(ps.param_index) else {
                continue;
            };
            let bare = arg.trim_start_matches(['$', '@', '&']);
            if !SOURCE_NAMES.contains(&bare) {
                continue;
            }
            // Attribute the flow to the calling function (introduces the input).
            let source_id = enclosing_id(file_path, call.line, parse, builder);
            let target_id = format!("sink:{}", ps.category);
            if seen_nodes.insert(target_id.clone()) {
                nodes.push(GraphNode {
                    id: target_id.clone(),
                    name: ps.category.to_string(),
                    kind: "taint_sink".to_string(),
                    file_path: file_path.to_string(),
                    start_line: call.line,
                    end_line: call.line,
                    ..Default::default()
                });
            }
            let relation = EdgeRelation::Taints;
            if seen_edges.insert((source_id.clone(), target_id.clone(), relation.as_str())) {
                edges.push(GraphEdge {
                    source_id,
                    target_id,
                    relation,
                    target_name: Some(ps.sink.clone()),
                    call_line: call.line,
                });
            }
        }
    }

    (nodes, edges)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tainted_locals_flags_seeded_and_propagated() {
        // z is used (passed to sink) so it appears in the def-use graph; an
        // unused assignment can't reach a sink and is intentionally not tracked.
        let src = "def h(req):\n    x = req\n    y = 1\n    z = x\n    db.execute(z)\n";
        let t = tainted_locals(src, "h", Language::Python);
        assert!(t.contains("req"), "param source is tainted: {t:?}");
        assert!(t.contains("x"), "x = req is tainted: {t:?}");
        assert!(t.contains("z"), "z = x propagates: {t:?}");
        assert!(!t.contains("y"), "y = 1 is not tainted: {t:?}");
    }

    #[test]
    fn is_source_name_matches_conventions() {
        assert!(is_source_name("req"));
        assert!(is_source_name("params"));
        assert!(!is_source_name("total"));
    }

    #[test]
    fn resolve_flags_sql_sink() {
        let src = "def h(req):\n    db.execute(req)\n";
        let mut parser = crate::parser::CodeParser::new();
        let parse = parser
            .parse(std::path::Path::new("h.py"), src)
            .expect("parses");
        let builder = GraphBuilder::new();
        let (nodes, edges) = resolve("h.py", src, &parse, &builder);
        let taint_edges: Vec<_> = edges
            .iter()
            .filter(|e| e.relation == EdgeRelation::Taints)
            .collect();
        assert_eq!(taint_edges.len(), 1, "one tainted flow expected: {edges:?}");
        assert_eq!(taint_edges[0].target_id, "sink:sql");
        assert!(
            nodes
                .iter()
                .any(|n| n.id == "sink:sql" && n.kind == "taint_sink")
        );
    }

    #[test]
    fn resolve_clean_function_has_no_taint() {
        let src = "def h():\n    x = 42\n    db.execute(x)\n";
        let mut parser = crate::parser::CodeParser::new();
        let parse = parser
            .parse(std::path::Path::new("clean.py"), src)
            .expect("parses");
        let builder = GraphBuilder::new();
        let (_nodes, edges) = resolve("clean.py", src, &parse, &builder);
        assert!(
            edges.iter().all(|e| e.relation != EdgeRelation::Taints),
            "{edges:?}"
        );
    }

    #[test]
    fn resolve_dedups_same_category_in_one_function() {
        let src = "def h(req):\n    db.execute(req)\n    db.execute(req)\n";
        let mut parser = crate::parser::CodeParser::new();
        let parse = parser
            .parse(std::path::Path::new("h.py"), src)
            .expect("parses");
        let builder = GraphBuilder::new();
        let (nodes, edges) = resolve("h.py", src, &parse, &builder);
        let sql_edges = edges
            .iter()
            .filter(|e| e.relation == EdgeRelation::Taints && e.target_id == "sink:sql")
            .count();
        assert_eq!(
            sql_edges, 1,
            "same-category sinks collapse to one edge: {edges:?}"
        );
        assert_eq!(nodes.iter().filter(|n| n.id == "sink:sql").count(), 1);
    }

    #[test]
    fn param_flows_directly_to_sql_sink() {
        let src = "def h(req):\n    db.execute(req)\n";
        let f = analyze(src, None, Language::Python);
        assert!(
            f.iter()
                .any(|t| t.variable == "req" && t.category == "sql" && t.sink_line == 2),
            "{f:?}"
        );
    }

    #[test]
    fn taint_propagates_through_assignment() {
        // req → x → execute(x): x is tainted by propagation, sink at L3.
        let src = "def h(req):\n    x = req\n    db.execute(x)\n";
        let f = analyze(src, None, Language::Python);
        assert!(
            f.iter().any(|t| t.variable == "x" && t.sink_line == 3),
            "propagated taint {f:?}"
        );
    }

    #[test]
    fn env_read_is_a_source() {
        let src = "def h():\n    cmd = os.environ['CMD']\n    os.system(cmd)\n";
        let f = analyze(src, None, Language::Python);
        assert!(
            f.iter()
                .any(|t| t.variable == "cmd" && t.category == "command"),
            "{f:?}"
        );
    }

    #[test]
    fn clean_local_is_not_flagged() {
        // No source: a constant flowing to a sink is not tainted.
        let src = "def h():\n    x = 42\n    db.execute(x)\n";
        let f = analyze(src, None, Language::Python);
        assert!(f.is_empty(), "no source → no finding, got {f:?}");
    }

    #[test]
    fn javascript_request_to_eval() {
        let src = "function h(req) {\n  let code = req;\n  eval(code);\n}\n";
        let f = analyze(src, None, Language::JavaScript);
        assert!(
            f.iter().any(|t| t.category == "eval" && t.sink_line == 3),
            "{f:?}"
        );
    }

    #[test]
    fn no_sink_no_finding() {
        let src = "def h(req):\n    y = req + 1\n    return y\n";
        let f = analyze(src, None, Language::Python);
        assert!(f.is_empty(), "{f:?}");
    }

    #[test]
    fn format_is_readable() {
        let src = "def h(req):\n    db.execute(req)\n";
        let f = analyze(src, None, Language::Python);
        let s = format_findings(&f);
        assert!(s.contains("taint path"));
        assert!(s.contains("execute"));
    }

    #[test]
    fn empty_source_is_empty() {
        assert!(analyze("", None, Language::Python).is_empty());
    }

    #[test]
    fn taint_edges_persist_and_join_with_ownership() {
        use crate::cozo_store::CozoStore;
        let src = "def h(req):\n    db.execute(req)\n";
        let mut parser = crate::parser::CodeParser::new();
        let parse = parser
            .parse(std::path::Path::new("src/x.py"), src)
            .expect("parses");
        let builder = GraphBuilder::new();
        let (mut nodes, edges) = resolve("src/x.py", src, &parse, &builder);
        assert!(!edges.is_empty(), "resolve produced a taint edge");
        let fn_id = edges[0].source_id.clone();

        // Add the enclosing fn node + an owner + an OWNED_BY edge for the join.
        nodes.push(GraphNode {
            id: fn_id.clone(),
            name: "h".to_string(),
            kind: "FUNCTION".to_string(),
            file_path: "src/x.py".to_string(),
            start_line: 1,
            end_line: 2,
            ..Default::default()
        });
        nodes.push(GraphNode {
            id: "owner:@team".to_string(),
            name: "@team".to_string(),
            kind: "owner".to_string(),
            file_path: "src/x.py".to_string(),
            start_line: 1,
            end_line: 1,
            ..Default::default()
        });
        let mut all_edges = edges.clone();
        all_edges.push(GraphEdge {
            source_id: fn_id.clone(),
            target_id: "owner:@team".to_string(),
            relation: EdgeRelation::OwnedBy,
            target_name: None,
            call_line: 0,
        });

        let store = CozoStore::new_in_memory().unwrap();
        store.bulk_insert_nodes(&nodes).unwrap();
        store.bulk_insert_edges(&all_edges).unwrap();

        // TAINTS persisted under the relation string "TAINTS".
        let taints = store
            .run_query(
                "?[source, target] := *code_edge{source, target, relation}, relation = 'TAINTS'",
            )
            .unwrap();
        assert_eq!(taints.rows.len(), 1, "one TAINTS edge persisted");

        // The join thesis: a tainted function joins to its owner.
        let joined = store
            .run_query(
                "?[caller, owner] := *code_edge{source: caller, target: sink, relation: 'TAINTS'}, *code_edge{source: caller, target: owner, relation: 'OWNED_BY'}",
            )
            .unwrap();
        assert_eq!(joined.rows.len(), 1, "tainted fn joins to its owner");
    }
}

#[cfg(test)]
mod interproc_tests {
    use super::*;
    use crate::config::Language;

    #[test]
    fn param_sink_detects_sql_param() {
        let src = "def q(p):\n    db.execute(p)\n";
        let ps = param_sinks(src, "q", &["p".to_string()], Language::Python);
        assert!(
            ps.iter().any(|s| s.param_index == 0 && s.category == "sql"),
            "{ps:?}"
        );
    }

    #[test]
    fn param_sink_negative() {
        let src = "def q(p):\n    return p + 1\n";
        let ps = param_sinks(src, "q", &["p".to_string()], Language::Python);
        assert!(ps.is_empty(), "{ps:?}");
    }

    #[test]
    fn interprocedural_taint_edge() {
        let src = "def handler(req):\n    run(req)\ndef run(x):\n    db.execute(x)\n";
        let mut parser = crate::parser::CodeParser::new();
        let parse = parser.parse(std::path::Path::new("h.py"), src).unwrap();
        let builder = GraphBuilder::new();
        let (nodes, edges) = resolve("h.py", src, &parse, &builder);
        assert!(
            edges
                .iter()
                .any(|e| e.relation == EdgeRelation::Taints && e.target_id == "sink:sql"),
            "expected interprocedural TAINTS edge, got {edges:?}"
        );
        assert!(nodes.iter().any(|n| n.id == "sink:sql"));
    }

    #[test]
    fn interprocedural_constant_arg_no_edge() {
        let src = "def handler():\n    run(42)\ndef run(x):\n    db.execute(x)\n";
        let mut parser = crate::parser::CodeParser::new();
        let parse = parser.parse(std::path::Path::new("h.py"), src).unwrap();
        let builder = GraphBuilder::new();
        let (_n, edges) = resolve("h.py", src, &parse, &builder);
        assert!(
            !edges.iter().any(|e| e.relation == EdgeRelation::Taints),
            "no taint edge expected, got {edges:?}"
        );
    }
}
