//! Database lineage graph layer.
//!
//! Scans arbitrary source text for embedded SQL statements and extracts which
//! database tables are read, written, or altered. This lets a code graph answer
//! questions like "what code touches table X" or "what breaks if I drop this
//! column".
//!
//! The module is **pure**: it takes source text and returns table references.
//! No filesystem, no async, no graph. SQL keywords are distinctive enough that
//! this also works on SQL embedded inside string literals of any host language.
//!
//! Detection is deliberately **conservative** — a missed table is acceptable, a
//! wrongly-reported one is not — so only clear SQL keyword patterns are matched.

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use regex::{Regex, RegexBuilder};

/// A single reference to a database table found in source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    /// Normalized table name. Surrounding quotes/backticks/brackets are stripped;
    /// a `schema.table` qualifier is kept (e.g. `public.users`).
    pub table: String,
    /// Kind of access: `"read"`, `"write"`, or `"ddl"`.
    pub op: &'static str,
    /// 1-indexed line of the match.
    pub line: usize,
}

/// Compiled, case-insensitive SQL matchers, split so write/DDL matches can claim
/// their table offsets before read matches run (this prevents `DELETE FROM t`
/// from also being reported as a read of `t` via the bare `FROM` matcher).
struct Compiled {
    reads: Vec<(Regex, &'static str)>,
    writes: Vec<(Regex, &'static str)>,
}

/// Build (and cache) the compiled matcher set.
fn compiled() -> &'static Compiled {
    static CELL: OnceLock<Compiled> = OnceLock::new();
    CELL.get_or_init(build_compiled)
}

/// Compile one case-insensitive regex, returning `None` on a bad pattern rather
/// than panicking (house style: no `.unwrap()`/`.expect()` in library code).
fn build_one(pat: &str) -> Option<Regex> {
    RegexBuilder::new(pat).case_insensitive(true).build().ok()
}

fn build_compiled() -> Compiled {
    // A single table token: an identifier, optionally schema-qualified, each part
    // optionally quoted with double-quotes, backticks, or square brackets.
    let part = r#"(?:"[^"]+"|`[^`]+`|\[[^\]]+\]|[A-Za-z_][A-Za-z0-9_$]*)"#;
    let t = format!(r"({p}(?:\.{p})?)", p = part);

    let mut reads: Vec<(Regex, &'static str)> = Vec::new();
    let mut writes: Vec<(Regex, &'static str)> = Vec::new();

    let push = |target: &mut Vec<(Regex, &'static str)>, pat: String, op: &'static str| {
        if let Some(re) = build_one(&pat) {
            target.push((re, op));
        }
    };

    // Reads.
    push(&mut reads, format!(r"\bFROM\s+{t}", t = t), "read");
    push(&mut reads, format!(r"\bJOIN\s+{t}", t = t), "read");

    // Writes.
    push(
        &mut writes,
        format!(r"\bINSERT\s+INTO\s+{t}", t = t),
        "write",
    );
    push(&mut writes, format!(r"\bUPDATE\s+{t}", t = t), "write");
    push(
        &mut writes,
        format!(r"\bDELETE\s+FROM\s+{t}", t = t),
        "write",
    );

    // DDL.
    push(
        &mut writes,
        format!(r"\bCREATE\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?{t}", t = t),
        "ddl",
    );
    push(&mut writes, format!(r"\bALTER\s+TABLE\s+{t}", t = t), "ddl");
    push(
        &mut writes,
        format!(r"\bDROP\s+TABLE\s+(?:IF\s+EXISTS\s+)?{t}", t = t),
        "ddl",
    );
    push(
        &mut writes,
        format!(r"\bTRUNCATE\s+(?:TABLE\s+)?{t}", t = t),
        "ddl",
    );

    Compiled { reads, writes }
}

/// SQL keywords that must never be treated as a table name when they appear
/// bare (unquoted) after a table-introducing keyword, e.g. `FROM SELECT`.
fn is_keyword(word: &str) -> bool {
    matches!(
        word,
        "select"
            | "where"
            | "order"
            | "group"
            | "having"
            | "limit"
            | "offset"
            | "into"
            | "values"
            | "set"
            | "on"
            | "using"
            | "join"
            | "inner"
            | "left"
            | "right"
            | "outer"
            | "full"
            | "cross"
            | "natural"
            | "union"
            | "as"
            | "and"
            | "or"
            | "not"
            | "table"
    )
}

/// Strip surrounding quote characters (`"`, `` ` ``, `[`, `]`) from a raw token,
/// keeping the `schema.table` dot and identifier characters.
fn normalize(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !matches!(c, '"' | '`' | '[' | ']'))
        .collect();
    cleaned.trim().to_string()
}

/// 1-indexed line number of a byte offset within `content`.
fn line_of(content: &str, offset: usize) -> usize {
    content[..offset].bytes().filter(|&b| b == b'\n').count() + 1
}

/// Build a `TableRef` from a captured token, or `None` if it is a bare SQL
/// keyword (and therefore not a real table).
fn make_ref(content: &str, raw: &str, offset: usize, op: &'static str) -> Option<TableRef> {
    let quoted = raw.starts_with('"') || raw.starts_with('`') || raw.starts_with('[');
    let table = normalize(raw);
    if table.is_empty() {
        return None;
    }
    if !quoted {
        let first = table.split('.').next().unwrap_or("").to_ascii_lowercase();
        if is_keyword(&first) {
            return None;
        }
    }
    Some(TableRef {
        table,
        op,
        line: line_of(content, offset),
    })
}

/// Scan arbitrary source text (any language) for embedded SQL table references.
///
/// Works on SQL inside string literals too — SQL keywords are distinctive enough.
/// Identical `(table, op, line)` triples are de-duplicated; results are returned
/// in first-seen (document) order.
pub fn scan_sql(content: &str) -> Vec<TableRef> {
    let set = compiled();

    // Table-start offsets claimed by write/DDL matches. A bare `FROM` match at
    // the same offset (as in `DELETE FROM t`) is then suppressed.
    let mut claimed: HashSet<usize> = HashSet::new();
    let mut found: Vec<(usize, TableRef)> = Vec::new();

    for (re, op) in &set.writes {
        for cap in re.captures_iter(content) {
            if let Some(m) = cap.get(1) {
                let off = m.start();
                claimed.insert(off);
                if let Some(tr) = make_ref(content, m.as_str(), off, op) {
                    found.push((off, tr));
                }
            }
        }
    }

    for (re, op) in &set.reads {
        for cap in re.captures_iter(content) {
            if let Some(m) = cap.get(1) {
                let off = m.start();
                if claimed.contains(&off) {
                    continue;
                }
                if let Some(tr) = make_ref(content, m.as_str(), off, op) {
                    found.push((off, tr));
                }
            }
        }
    }

    // Document order = first-seen order.
    found.sort_by_key(|(off, _)| *off);

    let mut seen: HashSet<(String, &'static str, usize)> = HashSet::new();
    let mut out: Vec<TableRef> = Vec::new();
    for (_, tr) in found {
        let key = (tr.table.clone(), tr.op, tr.line);
        if seen.insert(key) {
            out.push(tr);
        }
    }
    out
}

/// Aggregate references from many `(file, refs)` inputs into a
/// `table -> sorted list of (file, op, line)` map, for a lineage summary.
///
/// Pure helper. Each per-table list is sorted and de-duplicated.
pub fn aggregate(
    files: &[(String, Vec<TableRef>)],
) -> BTreeMap<String, Vec<(String, &'static str, usize)>> {
    let mut map: BTreeMap<String, Vec<(String, &'static str, usize)>> = BTreeMap::new();
    for (file, refs) in files {
        for r in refs {
            map.entry(r.table.clone())
                .or_default()
                .push((file.clone(), r.op, r.line));
        }
    }
    for v in map.values_mut() {
        v.sort();
        v.dedup();
    }
    map
}

// ── Indexer wiring: materialize table lineage into graph nodes + edges ──────

use crate::graph::{EdgeRelation, GraphBuilder, GraphEdge, GraphNode};
use crate::parser::{ElementKind, ParseResult};

fn is_callable(kind: ElementKind) -> bool {
    matches!(
        kind,
        ElementKind::Function | ElementKind::Method | ElementKind::Route
    )
}

/// Node id of the innermost function/method enclosing `line`, or the file node.
fn enclosing_id(
    file_path: &str,
    line: usize,
    parse: &ParseResult,
    builder: &GraphBuilder,
) -> String {
    // Nearest preceding callable. We drop the `line <= end_line` upper bound
    // because some parsers report a callable's span as just its signature line,
    // which would push every body statement to the file node.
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

/// Scan one parsed file's SQL and emit a `table` node per referenced table plus a
/// `READS_TABLE` / `WRITES_TABLE` / `ALTERS_TABLE` edge from the enclosing
/// function to it — so "which code touches table X" is a graph query, joinable
/// with the call graph. One edge per (function, table, op).
pub fn resolve(
    file_path: &str,
    content: &str,
    parse: &ParseResult,
    builder: &GraphBuilder,
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let refs = scan_sql(content);
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut seen_nodes: HashSet<String> = HashSet::new();
    let mut seen_edges: HashSet<(String, String, &'static str)> = HashSet::new();

    for r in &refs {
        let source_id = enclosing_id(file_path, r.line, parse, builder);
        let target_id = format!("table:{}", r.table);
        if seen_nodes.insert(target_id.clone()) {
            nodes.push(GraphNode {
                id: target_id.clone(),
                name: r.table.clone(),
                kind: "table".to_string(),
                file_path: file_path.to_string(),
                start_line: r.line,
                end_line: r.line,
                ..Default::default()
            });
        }
        let relation = match r.op {
            "write" => EdgeRelation::WritesTable,
            "ddl" => EdgeRelation::AltersTable,
            _ => EdgeRelation::ReadsTable,
        };
        if seen_edges.insert((source_id.clone(), target_id.clone(), relation.as_str())) {
            edges.push(GraphEdge {
                source_id,
                target_id,
                relation,
                target_name: Some(r.table.clone()),
                call_line: r.line,
            });
        }
    }
    (nodes, edges)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables(content: &str) -> Vec<(String, &'static str, usize)> {
        scan_sql(content)
            .into_iter()
            .map(|r| (r.table, r.op, r.line))
            .collect()
    }

    #[test]
    fn select_from_is_read() {
        let refs = scan_sql("SELECT id, name FROM users WHERE active = 1");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].table, "users");
        assert_eq!(refs[0].op, "read");
        assert_eq!(refs[0].line, 1);
    }

    #[test]
    fn join_is_read() {
        let refs = scan_sql("SELECT * FROM a INNER JOIN orders ON a.id = orders.a_id");
        // a (from) and orders (join) both read.
        assert!(refs.iter().any(|r| r.table == "a" && r.op == "read"));
        assert!(refs.iter().any(|r| r.table == "orders" && r.op == "read"));
    }

    #[test]
    fn insert_update_are_writes() {
        assert_eq!(
            tables("INSERT INTO events (a) VALUES (1)"),
            vec![("events".to_string(), "write", 1)]
        );
        assert_eq!(
            tables("UPDATE accounts SET balance = 0"),
            vec![("accounts".to_string(), "write", 1)]
        );
    }

    #[test]
    fn delete_from_is_write_not_read() {
        // The bare FROM matcher must not also report `sessions` as a read.
        let refs = scan_sql("DELETE FROM sessions WHERE id = 5");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].table, "sessions");
        assert_eq!(refs[0].op, "write");
    }

    #[test]
    fn create_table_is_ddl_with_schema() {
        let refs = scan_sql("CREATE TABLE IF NOT EXISTS public.accounts (id int)");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].table, "public.accounts");
        assert_eq!(refs[0].op, "ddl");
    }

    #[test]
    fn alter_drop_truncate_are_ddl() {
        let refs = scan_sql(
            "ALTER TABLE users ADD COLUMN x int; DROP TABLE IF EXISTS old_logs; TRUNCATE TABLE cache;",
        );
        assert!(refs.iter().any(|r| r.table == "users" && r.op == "ddl"));
        assert!(refs.iter().any(|r| r.table == "old_logs" && r.op == "ddl"));
        assert!(refs.iter().any(|r| r.table == "cache" && r.op == "ddl"));
    }

    #[test]
    fn quoted_backtick_bracket_and_schema_normalized() {
        let refs = scan_sql(
            "SELECT * FROM `orders`; SELECT * FROM \"public\".\"users\"; SELECT * FROM [dbo].[items];",
        );
        let names: Vec<&str> = refs.iter().map(|r| r.table.as_str()).collect();
        assert!(names.contains(&"orders"));
        assert!(names.contains(&"public.users"));
        assert!(names.contains(&"dbo.items"));
    }

    #[test]
    fn subquery_from_paren_not_captured() {
        // `FROM (` opens a subquery; nothing bogus should be captured, and with
        // no inner table there are zero references.
        let refs = scan_sql("SELECT x FROM (SELECT 1 AS x) t");
        assert!(refs.is_empty(), "unexpected refs: {:?}", refs);
    }

    #[test]
    fn keyword_following_from_is_skipped() {
        // `FROM SELECT` — SELECT is a bare keyword, not a table.
        assert!(scan_sql("SELECT * FROM SELECT").is_empty());
    }

    #[test]
    fn detected_inside_python_string_literal() {
        let src = "query = \"SELECT id FROM customers WHERE active = 1\"\n";
        let refs = scan_sql(src);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].table, "customers");
        assert_eq!(refs[0].op, "read");
        assert_eq!(refs[0].line, 1);
    }

    #[test]
    fn detected_inside_js_template_literal() {
        let src = "const q = `INSERT INTO events (a) VALUES (1)`;\n";
        let refs = scan_sql(src);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].table, "events");
        assert_eq!(refs[0].op, "write");
    }

    #[test]
    fn line_numbers_are_correct() {
        let src = "line1\nSELECT * FROM users\nINSERT INTO logs VALUES (1)\n";
        let refs = scan_sql(src);
        let users = refs.iter().find(|r| r.table == "users").expect("users");
        let logs = refs.iter().find(|r| r.table == "logs").expect("logs");
        assert_eq!(users.line, 2);
        assert_eq!(users.op, "read");
        assert_eq!(logs.line, 3);
        assert_eq!(logs.op, "write");
    }

    #[test]
    fn dedup_identical_triples() {
        // Two identical reads on the same line collapse to one.
        let refs = scan_sql("SELECT a FROM users; SELECT b FROM users");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].table, "users");
    }

    #[test]
    fn realistic_multiline_snippet() {
        let src = "\
def sync():
    read = \"SELECT o.id FROM orders o JOIN customers c ON o.cid = c.id\"
    cur.execute(\"INSERT INTO audit_log (msg) VALUES ('sync')\")
    cur.execute(\"UPDATE orders SET synced = 1 WHERE synced = 0\")
    cur.execute(\"DELETE FROM stale_rows WHERE ts < now()\")
    cur.execute(\"CREATE TABLE IF NOT EXISTS reporting.daily (d date)\")
";
        let refs = scan_sql(src);
        // orders read (line 2), customers read (line 2)
        assert!(
            refs.iter()
                .any(|r| r.table == "orders" && r.op == "read" && r.line == 2)
        );
        assert!(
            refs.iter()
                .any(|r| r.table == "customers" && r.op == "read" && r.line == 2)
        );
        // audit_log write (line 3)
        assert!(
            refs.iter()
                .any(|r| r.table == "audit_log" && r.op == "write" && r.line == 3)
        );
        // orders write (line 4)
        assert!(
            refs.iter()
                .any(|r| r.table == "orders" && r.op == "write" && r.line == 4)
        );
        // stale_rows write only, not read (line 5)
        let stale: Vec<&TableRef> = refs.iter().filter(|r| r.table == "stale_rows").collect();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].op, "write");
        // reporting.daily ddl (line 6)
        assert!(
            refs.iter()
                .any(|r| r.table == "reporting.daily" && r.op == "ddl" && r.line == 6)
        );
    }

    #[test]
    fn aggregate_groups_by_table() {
        let files = vec![
            ("a.rs".to_string(), scan_sql("SELECT * FROM users")),
            (
                "b.rs".to_string(),
                scan_sql("INSERT INTO users (id) VALUES (1)"),
            ),
        ];
        let agg = aggregate(&files);
        let users = agg.get("users").expect("users entry");
        assert_eq!(
            users,
            &vec![
                ("a.rs".to_string(), "read", 1),
                ("b.rs".to_string(), "write", 1),
            ]
        );
    }
}
