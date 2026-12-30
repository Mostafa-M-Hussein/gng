//! Policy-as-code resolver — the "what governs this path" graph layer.
//!
//! A repository declares governance rules over its own paths/symbols: which parts
//! are *frozen* (change at your peril), *protected* (extra care), require *approval*
//! from named owners, or carry a *blast-radius cap* (a change here may fan out to at
//! most N dependents). These rules are the policy counterpart to the ownership layer:
//! ownership answers "who is responsible", policy answers "what is allowed".
//!
//! The rules are authored as a small TOML document — one `[[rule]]` table per rule —
//! and evaluated against a repo-relative path. We keep the schema *loose*: every field
//! except the pattern is optional, so we parse into a generic `toml::Value` and read
//! fields defensively rather than through a rigid serde struct. A malformed or
//! unknown-kind rule is skipped rather than guessed at — a policy engine that invents
//! rules is worse than one that quietly drops a typo'd line.
//!
//! This module is pure: it parses a policy string and matches a path. No filesystem,
//! no graph, no I/O — the MCP handler supplies the document contents and the path.

/// The category of a policy rule — how strongly a matched path is governed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyKind {
    /// Do not change this path without an explicit, deliberate override.
    Frozen,
    /// Change with extra care; not frozen, but flagged.
    Protected,
    /// A change requires sign-off from the rule's `owners`.
    ApprovalRequired,
    /// A change here may affect at most `max_blast` dependents.
    BlastCap,
}

/// One policy rule: a path glob plus the governance it imposes on matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyRule {
    /// Gitignore-style path glob (kept as authored, for display + matching).
    pub pattern: String,
    /// The category of governance this rule imposes.
    pub kind: PolicyKind,
    /// Optional human explanation of why the rule exists.
    pub note: Option<String>,
    /// Owners who must approve a change (e.g. `["@security"]`), in file order.
    pub owners: Vec<String>,
    /// Blast-radius cap; only meaningful when `kind` is [`PolicyKind::BlastCap`].
    pub max_blast: Option<usize>,
}

/// Map a `kind` string from the TOML to a [`PolicyKind`]. Unknown strings yield
/// `None` so the caller can skip the rule rather than default to something wrong.
fn kind_from_str(s: &str) -> Option<PolicyKind> {
    match s.trim() {
        "frozen" => Some(PolicyKind::Frozen),
        "protected" => Some(PolicyKind::Protected),
        "approval" => Some(PolicyKind::ApprovalRequired),
        "blast_cap" => Some(PolicyKind::BlastCap),
        _ => None,
    }
}

/// A short, upper-case label for a kind, used in the human summary.
fn kind_label(kind: PolicyKind) -> &'static str {
    match kind {
        PolicyKind::Frozen => "FROZEN",
        PolicyKind::Protected => "PROTECTED",
        PolicyKind::ApprovalRequired => "APPROVAL REQUIRED",
        PolicyKind::BlastCap => "BLAST CAP",
    }
}

/// Parse a policy TOML document into ordered rules.
///
/// The expected shape is an array of `[[rule]]` tables, each with a required
/// `pattern` and an optional `kind` (default `protected`), `note`, `owners`, and
/// `max_blast`. A rule with no pattern, or an unknown `kind`, or a document that
/// isn't valid TOML, is skipped — never guessed at.
pub fn parse_policy(toml_str: &str) -> Vec<PolicyRule> {
    let value: toml::Value = match toml::from_str(toml_str) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };

    // Rules live under the `rule` array-of-tables key. Anything else → no rules.
    let entries = match value.get("rule").and_then(|r| r.as_array()) {
        Some(arr) => arr,
        None => return Vec::new(),
    };

    let mut rules = Vec::new();
    for entry in entries {
        // A pattern is mandatory; skip the rule if it's missing or not a string.
        let pattern = match entry.get("pattern").and_then(|p| p.as_str()) {
            Some(p) if !p.trim().is_empty() => p.to_string(),
            _ => continue,
        };

        // Kind defaults to `protected` when absent; an *unknown* kind is skipped.
        let kind = match entry.get("kind").and_then(|k| k.as_str()) {
            Some(k) => match kind_from_str(k) {
                Some(pk) => pk,
                None => continue,
            },
            None => PolicyKind::Protected,
        };

        let note = entry
            .get("note")
            .and_then(|n| n.as_str())
            .map(|n| n.to_string());

        let owners = match entry.get("owners").and_then(|o| o.as_array()) {
            Some(arr) => arr
                .iter()
                .filter_map(|o| o.as_str())
                .map(|o| o.to_string())
                .collect(),
            None => Vec::new(),
        };

        // `max_blast` is read as a non-negative integer; a negative or non-int is
        // treated as absent rather than clamped to a surprising value.
        let max_blast = entry
            .get("max_blast")
            .and_then(|m| m.as_integer())
            .and_then(|i| if i >= 0 { Some(i as usize) } else { None });

        rules.push(PolicyRule {
            pattern,
            kind,
            note,
            owners,
            max_blast,
        });
    }
    rules
}

/// Every rule whose pattern matches `path` (a repo-relative file path), in file
/// order. Unlike ownership (last-match-wins), *all* matching policies apply — a
/// path can be both blast-capped and approval-gated at once.
pub fn evaluate<'a>(path: &str, rules: &'a [PolicyRule]) -> Vec<&'a PolicyRule> {
    let norm = normalize(path);
    rules
        .iter()
        .filter(|rule| pattern_matches(&rule.pattern, &norm))
        .collect()
}

/// A one-line human verdict for a path — suitable for CLI output.
///
/// Example: `"src/payments/db.rs: FROZEN (PCI-critical path); approval required
/// from @security, @cto"`. When nothing applies: `"no policy applies to <path>"`.
pub fn summarize(path: &str, rules: &[PolicyRule]) -> String {
    let matches = evaluate(path, rules);
    if matches.is_empty() {
        return format!("no policy applies to {}", path);
    }

    let mut clauses: Vec<String> = Vec::new();
    for rule in &matches {
        let mut clause = kind_label(rule.kind).to_string();
        if let Some(note) = &rule.note {
            clause.push_str(&format!(" ({})", note));
        }
        if rule.kind == PolicyKind::BlastCap {
            if let Some(cap) = rule.max_blast {
                clause.push_str(&format!(" [max {} dependents]", cap));
            }
        }
        clauses.push(clause);
    }

    // Collect the distinct approval owners across all matching rules, in order.
    // Any rule that names owners requires their sign-off (a frozen or protected
    // path's owners are who may authorize an exception), not only `approval` rules.
    let mut owners: Vec<String> = Vec::new();
    for rule in &matches {
        for owner in &rule.owners {
            if !owners.contains(owner) {
                owners.push(owner.clone());
            }
        }
    }

    let mut verdict = format!("{}: {}", path, clauses.join("; "));
    if !owners.is_empty() {
        verdict.push_str(&format!("; approval required from {}", owners.join(", ")));
    }
    verdict
}

/// Normalize a path to repo-relative, forward slashes, no leading `./` or `/`.
fn normalize(path: &str) -> String {
    let p = path.replace('\\', "/");
    let p = p.strip_prefix("./").unwrap_or(&p);
    p.strip_prefix('/').unwrap_or(p).to_string()
}

/// Gitignore-style glob match. A pattern with a trailing `/` matches a directory's
/// contents; `**` spans directories, while `*` and `?` do not cross `/`. An
/// unanchored pattern (no `/` except a trailing one) matches at any depth; a pattern
/// with a leading or interior `/` is anchored to the repo root.
fn pattern_matches(pattern: &str, path: &str) -> bool {
    // `*` alone (or `**`) governs everything.
    if pattern == "*" || pattern == "**" {
        return true;
    }
    let mut pat = pattern.to_string();

    // Trailing slash → match everything inside that directory.
    if pat.ends_with('/') {
        pat.push_str("**");
    }

    // Anchored if it starts with `/` or has an interior `/` (ignoring a trailing `**`).
    let anchored = pat.starts_with('/') || pat.trim_end_matches("**").contains('/');
    let pat = pat.strip_prefix('/').unwrap_or(&pat).to_string();

    let mut regex = String::new();
    regex.push('^');
    if !anchored {
        // Unanchored: allow any leading directories.
        regex.push_str("(?:.*/)?");
    }
    regex.push_str(&glob_to_regex(&pat));
    regex.push('$');

    match regex::Regex::new(&regex) {
        Ok(re) => re.is_match(path),
        Err(_) => false,
    }
}

/// Translate a glob into a regex body. `**` → `.*`, `*` → `[^/]*`, `?` → `[^/]`;
/// every other character is escaped literally so path literals can't smuggle regex
/// metacharacters into the match.
fn glob_to_regex(glob: &str) -> String {
    let chars: Vec<char> = glob.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    // `**` (optionally followed by `/`) spans directories.
                    out.push_str(".*");
                    i += 1;
                    if i + 1 < chars.len() && chars[i + 1] == '/' {
                        i += 1; // consume the slash; `.*` already covers it
                    }
                } else {
                    out.push_str("[^/]*");
                }
            }
            '?' => out.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            other => out.push(other),
        }
        i += 1;
    }
    out
}

// ── Indexer wiring: materialize policy governance into graph nodes + edges ──

use crate::graph::{EdgeRelation, GraphBuilder, GraphEdge, GraphNode};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{OnceLock, RwLock};

const POLICY_LOCATIONS: &[&str] = &[
    ".gng/policy.toml",
    "ganglia.policy.toml",
    ".github/policy.toml",
];

fn rules_cache() -> &'static RwLock<HashMap<String, Vec<PolicyRule>>> {
    static CACHE: OnceLock<RwLock<HashMap<String, Vec<PolicyRule>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn rules_for_root(repo_root: &Path) -> Vec<PolicyRule> {
    let key = repo_root.to_string_lossy().to_string();
    if let Some(r) = rules_cache().read().ok().and_then(|c| c.get(&key).cloned()) {
        return r;
    }
    let rules = POLICY_LOCATIONS
        .iter()
        .find_map(|loc| std::fs::read_to_string(repo_root.join(loc)).ok())
        .map(|c| parse_policy(&c))
        .unwrap_or_default();
    if let Ok(mut c) = rules_cache().write() {
        c.insert(key, rules.clone());
    }
    rules
}

/// Materialize policy governance for one file: `GOVERNED_BY` edges from the file
/// node to each matching policy rule. No policy file → nothing emitted.
pub fn resolve(
    file_rel: &str,
    repo_root: &Path,
    builder: &GraphBuilder,
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let rules = rules_for_root(repo_root);
    if rules.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let matches = evaluate(file_rel, &rules);
    if matches.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let source_id = builder.file_node_id(file_rel);
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for rule in matches {
        let label = kind_label(rule.kind);
        let target_id = format!("policy:{}:{}", label, rule.pattern);
        nodes.push(GraphNode {
            id: target_id.clone(),
            name: format!("{} [{}]", rule.pattern, label),
            kind: "policy".to_string(),
            file_path: file_rel.to_string(),
            ..Default::default()
        });
        edges.push(GraphEdge {
            source_id: source_id.clone(),
            target_id,
            relation: EdgeRelation::GovernedBy,
            target_name: Some(label.to_string()),
            call_line: 0,
        });
    }
    (nodes, edges)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[[rule]]
pattern = "src/payments/**"
kind = "frozen"
note = "PCI-critical path"
owners = ["@security", "@cto"]

[[rule]]
pattern = "src/api/**"
kind = "blast_cap"
max_blast = 25

[[rule]]
pattern = "*.env"
kind = "approval"
owners = ["@security"]

[[rule]]
pattern = "src/experimental/"
kind = "protected"
"#;

    #[test]
    fn parses_all_well_formed_rules() {
        let rules = parse_policy(SAMPLE);
        assert_eq!(rules.len(), 4);
    }

    #[test]
    fn parses_frozen_rule_fields() {
        let rules = parse_policy(SAMPLE);
        let frozen = &rules[0];
        assert_eq!(frozen.pattern, "src/payments/**");
        assert_eq!(frozen.kind, PolicyKind::Frozen);
        assert_eq!(frozen.note.as_deref(), Some("PCI-critical path"));
        assert_eq!(frozen.owners, vec!["@security", "@cto"]);
        assert_eq!(frozen.max_blast, None);
    }

    #[test]
    fn parses_blast_cap_rule() {
        let rules = parse_policy(SAMPLE);
        let cap = &rules[1];
        assert_eq!(cap.kind, PolicyKind::BlastCap);
        assert_eq!(cap.max_blast, Some(25));
        assert!(cap.owners.is_empty());
    }

    #[test]
    fn parses_approval_rule() {
        let rules = parse_policy(SAMPLE);
        let approval = &rules[2];
        assert_eq!(approval.kind, PolicyKind::ApprovalRequired);
        assert_eq!(approval.owners, vec!["@security"]);
    }

    #[test]
    fn kind_defaults_to_protected_when_absent() {
        let toml = r#"
[[rule]]
pattern = "docs/**"
"#;
        let rules = parse_policy(toml);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].kind, PolicyKind::Protected);
    }

    #[test]
    fn unknown_kind_is_skipped() {
        let toml = r#"
[[rule]]
pattern = "src/a/**"
kind = "quarantine"

[[rule]]
pattern = "src/b/**"
kind = "frozen"
"#;
        let rules = parse_policy(toml);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "src/b/**");
    }

    #[test]
    fn missing_pattern_is_skipped() {
        let toml = r#"
[[rule]]
kind = "frozen"
note = "no pattern here"

[[rule]]
pattern = "src/ok/**"
kind = "frozen"
"#;
        let rules = parse_policy(toml);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "src/ok/**");
    }

    #[test]
    fn invalid_toml_yields_no_rules() {
        assert!(parse_policy("this is not = valid toml [[[").is_empty());
        assert!(parse_policy("").is_empty());
        // A document with no `[[rule]]` tables also yields nothing.
        assert!(parse_policy("[other]\nkey = 1").is_empty());
    }

    #[test]
    fn evaluate_matches_anchored_double_star() {
        let rules = parse_policy(SAMPLE);
        let hits = evaluate("src/payments/db.rs", &rules);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, PolicyKind::Frozen);

        // Anchored pattern does NOT match a same-named dir at another depth.
        let none = evaluate("vendor/src/payments/db.rs", &rules);
        assert!(none.is_empty());
    }

    #[test]
    fn evaluate_unanchored_pattern_matches_any_depth() {
        let rules = parse_policy(SAMPLE);
        // `*.env` is unanchored → matches at the root and nested.
        assert_eq!(evaluate(".env", &rules).len(), 1);
        assert_eq!(evaluate("config/prod.env", &rules).len(), 1);
        assert_eq!(evaluate("a/b/c/secrets.env", &rules).len(), 1);
        // But not a file that merely contains the text.
        assert!(evaluate("src/env.rs", &rules).is_empty());
    }

    #[test]
    fn trailing_slash_matches_directory_contents() {
        let rules = parse_policy(SAMPLE);
        // `src/experimental/` should govern everything inside.
        let hits = evaluate("src/experimental/foo/bar.rs", &rules);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, PolicyKind::Protected);
    }

    #[test]
    fn single_star_does_not_cross_slash() {
        let toml = r#"
[[rule]]
pattern = "src/*.rs"
kind = "frozen"
"#;
        let rules = parse_policy(toml);
        assert_eq!(evaluate("src/main.rs", &rules).len(), 1);
        // `*` must not span a directory separator.
        assert!(evaluate("src/nested/main.rs", &rules).is_empty());
    }

    #[test]
    fn question_mark_matches_one_non_slash_char() {
        let toml = r#"
[[rule]]
pattern = "src/v?/mod.rs"
kind = "protected"
"#;
        let rules = parse_policy(toml);
        assert_eq!(evaluate("src/v1/mod.rs", &rules).len(), 1);
        assert!(evaluate("src/v12/mod.rs", &rules).is_empty());
    }

    #[test]
    fn evaluate_returns_multiple_matching_rules() {
        let toml = r#"
[[rule]]
pattern = "src/payments/**"
kind = "frozen"
note = "PCI"

[[rule]]
pattern = "src/**"
kind = "blast_cap"
max_blast = 10

[[rule]]
pattern = "src/payments/**"
kind = "approval"
owners = ["@security"]
"#;
        let rules = parse_policy(toml);
        let hits = evaluate("src/payments/charge.rs", &rules);
        // All three rules match, in file order.
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].kind, PolicyKind::Frozen);
        assert_eq!(hits[1].kind, PolicyKind::BlastCap);
        assert_eq!(hits[2].kind, PolicyKind::ApprovalRequired);
    }

    #[test]
    fn summarize_frozen_with_approval() {
        let rules = parse_policy(SAMPLE);
        let s = summarize("src/payments/db.rs", &rules);
        assert_eq!(
            s,
            "src/payments/db.rs: FROZEN (PCI-critical path); approval required from @security, @cto"
        );
    }

    #[test]
    fn summarize_blast_cap_shows_limit() {
        let rules = parse_policy(SAMPLE);
        let s = summarize("src/api/routes.rs", &rules);
        assert!(s.contains("BLAST CAP"));
        assert!(s.contains("max 25 dependents"));
    }

    #[test]
    fn summarize_no_policy() {
        let rules = parse_policy(SAMPLE);
        assert_eq!(
            summarize("README.md", &rules),
            "no policy applies to README.md"
        );
    }

    #[test]
    fn summarize_empty_rules() {
        let rules: Vec<PolicyRule> = Vec::new();
        assert_eq!(
            summarize("src/anything.rs", &rules),
            "no policy applies to src/anything.rs"
        );
    }

    #[test]
    fn negative_max_blast_treated_as_absent() {
        let toml = r#"
[[rule]]
pattern = "src/**"
kind = "blast_cap"
max_blast = -5
"#;
        let rules = parse_policy(toml);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].max_blast, None);
    }

    #[test]
    fn normalize_strips_leading_prefixes() {
        let rules = parse_policy(SAMPLE);
        // Leading `./` and `/` should normalize away before matching.
        assert_eq!(evaluate("./src/payments/db.rs", &rules).len(), 1);
        assert_eq!(evaluate("/src/payments/db.rs", &rules).len(), 1);
    }
}
