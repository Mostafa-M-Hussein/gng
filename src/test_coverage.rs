//! Test-coverage layer (#27) — real coverage over the call graph.
//!
//! The heuristic version matched a symbol's *name* inside test files. This layer
//! is structural: a symbol is *covered* when a test function transitively CALLS
//! it. So coverage is a reachability question over the persisted call graph —
//! deterministic, and honest about transitive reach (a test that calls a helper
//! that calls the target still counts).
//!
//! Pure and graph-shape-agnostic: the caller projects the graph to
//! `(id, name, kind, file)` node tuples and `(src, tgt, relation)` edge tuples.

use std::collections::{HashMap, HashSet};

/// Is `path` a test file? Matches conventional test locations and filenames
/// across ecosystems (jest/vitest, go, pytest, rspec, rust integration tests).
pub fn is_test_file(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);

    // A directory segment that means "tests".
    if lower.split('/').any(|seg| {
        matches!(
            seg,
            "test" | "tests" | "spec" | "specs" | "__tests__" | "e2e"
        )
    }) {
        return true;
    }
    // Filename conventions.
    for ext in ["ts", "tsx", "js", "jsx", "mjs"] {
        if file.ends_with(&format!(".test.{ext}")) || file.ends_with(&format!(".spec.{ext}")) {
            return true;
        }
    }
    file.ends_with("_test.go")
        || file.ends_with("_test.py")
        || file.starts_with("test_") && file.ends_with(".py")
        || file.ends_with("_test.rb")
        || file.ends_with("_spec.rb")
        || file.ends_with("test.java")
        || file.ends_with("tests.cs")
        || file.ends_with("_test.rs")
}

fn is_callable(kind: &str) -> bool {
    matches!(
        kind,
        "FUNCTION" | "METHOD" | "Function" | "Method" | "function" | "method"
    )
}

/// A `(name, file)` pair identifying a covering test.
pub type Test = (String, String);

struct Graph<'a> {
    /// node id → (name, kind, file)
    by_id: HashMap<&'a str, (&'a str, &'a str, &'a str)>,
    /// name → node ids
    by_name: HashMap<&'a str, Vec<&'a str>>,
    /// CALLS reverse adjacency: callee id → caller ids
    callers: HashMap<&'a str, Vec<&'a str>>,
    /// CALLS forward adjacency: caller id → callee ids
    callees: HashMap<&'a str, Vec<&'a str>>,
}

fn build<'a>(
    nodes: &'a [(String, String, String, String)],
    edges: &'a [(String, String, String)],
) -> Graph<'a> {
    let mut by_id = HashMap::new();
    let mut by_name: HashMap<&str, Vec<&str>> = HashMap::new();
    for (id, name, kind, file) in nodes {
        by_id.insert(id.as_str(), (name.as_str(), kind.as_str(), file.as_str()));
        by_name.entry(name.as_str()).or_default().push(id.as_str());
    }
    let mut callers: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut callees: HashMap<&str, Vec<&str>> = HashMap::new();
    for (s, t, rel) in edges {
        if rel == "CALLS" {
            callers.entry(t.as_str()).or_default().push(s.as_str());
            callees.entry(s.as_str()).or_default().push(t.as_str());
        }
    }
    Graph {
        by_id,
        by_name,
        callers,
        callees,
    }
}

fn is_test_node(g: &Graph, id: &str) -> bool {
    g.by_id
        .get(id)
        .map(|(_, kind, file)| is_callable(kind) && is_test_file(file))
        .unwrap_or(false)
}

/// Test functions that transitively reach `target` via CALLS (up to `max_depth`
/// hops). Deduped by (name, file), sorted.
pub fn covering_tests(
    target: &str,
    nodes: &[(String, String, String, String)],
    edges: &[(String, String, String)],
    max_depth: usize,
) -> Vec<Test> {
    let g = build(nodes, edges);
    let seeds: Vec<&str> = g.by_name.get(target).cloned().unwrap_or_default();
    let mut seen: HashSet<&str> = seeds.iter().copied().collect();
    let mut frontier: Vec<&str> = seeds;
    let mut found: HashSet<Test> = HashSet::new();
    for _ in 0..max_depth {
        let mut next = Vec::new();
        for id in &frontier {
            if let Some(cs) = g.callers.get(id) {
                for c in cs {
                    if is_test_node(&g, c) {
                        if let Some((n, _, f)) = g.by_id.get(c) {
                            found.insert((n.to_string(), f.to_string()));
                        }
                    }
                    if seen.insert(c) {
                        next.push(*c);
                    }
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    let mut v: Vec<Test> = found.into_iter().collect();
    v.sort();
    v
}

/// Coverage over the whole graph: (covered non-test functions, total non-test
/// functions, uncovered names ranked by how many callers they have — the
/// riskiest untested code first).
pub fn coverage_gaps(
    nodes: &[(String, String, String, String)],
    edges: &[(String, String, String)],
    max_depth: usize,
) -> (usize, usize, Vec<(String, usize)>) {
    let g = build(nodes, edges);

    // Forward reach from every test function → the covered set.
    let test_ids: Vec<&str> = g
        .by_id
        .keys()
        .copied()
        .filter(|id| is_test_node(&g, id))
        .collect();
    let mut covered: HashSet<&str> = HashSet::new();
    let mut frontier = test_ids.clone();
    for _ in 0..max_depth {
        let mut next = Vec::new();
        for id in &frontier {
            if let Some(cs) = g.callees.get(id) {
                for c in cs {
                    if covered.insert(c) {
                        next.push(*c);
                    }
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }

    let mut total = 0usize;
    let mut covered_n = 0usize;
    let mut uncovered: Vec<(String, usize)> = Vec::new();
    for (id, (name, kind, file)) in &g.by_id {
        if !is_callable(kind) || is_test_file(file) {
            continue;
        }
        total += 1;
        if covered.contains(id) {
            covered_n += 1;
        } else {
            let callers = g.callers.get(id).map(|v| v.len()).unwrap_or(0);
            uncovered.push((name.to_string(), callers));
        }
    }
    uncovered.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    uncovered.dedup_by(|a, b| a.0 == b.0);
    (covered_n, total, uncovered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_test_files() {
        assert!(is_test_file("src/foo.test.ts"));
        assert!(is_test_file("pkg/user_test.go"));
        assert!(is_test_file("tests/test_api.py"));
        assert!(is_test_file("spec/models/user_spec.rb"));
        assert!(is_test_file("src/__tests__/x.js"));
        assert!(!is_test_file("src/user.ts"));
        assert!(!is_test_file("src/latest.go"), "'latest' is not 'test'");
    }

    // test_login (in a test file) → login → validate. Both login and validate
    // are covered transitively; helper (uncalled by tests) is not.
    fn fixture() -> (
        Vec<(String, String, String, String)>,
        Vec<(String, String, String)>,
    ) {
        let n = |id: &str, name: &str, file: &str| {
            (id.into(), name.into(), "FUNCTION".to_string(), file.into())
        };
        let nodes = vec![
            n("t", "test_login", "tests/test_auth.py"),
            n("l", "login", "src/auth.py"),
            n("v", "validate", "src/auth.py"),
            n("h", "helper", "src/util.py"),
        ];
        let e = |s: &str, t: &str| (s.into(), t.into(), "CALLS".to_string());
        let edges = vec![e("t", "l"), e("l", "v")];
        (nodes, edges)
    }

    #[test]
    fn transitive_coverage() {
        let (n, e) = fixture();
        assert_eq!(
            covering_tests("validate", &n, &e, 6),
            vec![("test_login".to_string(), "tests/test_auth.py".to_string())]
        );
        assert!(!covering_tests("login", &n, &e, 6).is_empty());
    }

    #[test]
    fn uncovered_symbol_has_no_tests() {
        let (n, e) = fixture();
        assert!(covering_tests("helper", &n, &e, 6).is_empty());
    }

    #[test]
    fn gaps_report() {
        let (n, e) = fixture();
        let (covered, total, uncovered) = coverage_gaps(&n, &e, 6);
        assert_eq!(total, 3, "login, validate, helper (test excluded)");
        assert_eq!(covered, 2, "login + validate reached by the test");
        assert!(uncovered.iter().any(|(name, _)| name == "helper"));
    }
}
