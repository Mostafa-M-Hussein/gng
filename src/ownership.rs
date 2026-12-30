//! Ownership resolver — the "who owns this" graph layer (#18).
//!
//! Deterministic ownership from a repository's `CODEOWNERS` file: a path → the
//! team(s)/person(s) responsible for it. This is the raw material for policy
//! routing ("this change needs approval from an owner") and for joining the call
//! graph with human responsibility ("who owns the callers of X").
//!
//! We follow GitHub's CODEOWNERS semantics closely enough to be useful:
//!   - one rule per non-comment line: `<pattern> <owner> [<owner> …]`
//!   - `#` starts a comment; blank lines are ignored
//!   - patterns are gitignore-style globs; **the last matching rule wins**
//!   - owners are `@user`, `@org/team`, or an email address
//!
//! Computed on demand (the file is tiny and always-fresh beats a stale edge), so
//! this module is pure parsing + matching with no graph or I/O coupling; the MCP
//! handler supplies the file contents and an optional git-blame fallback.

/// One CODEOWNERS rule: a path glob and the owners responsible for matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerRule {
    /// The raw pattern as written (kept for display).
    pub pattern: String,
    /// Owners (`@user`, `@org/team`, or email), in file order.
    pub owners: Vec<String>,
}

/// The conventional locations of a CODEOWNERS file, in precedence order.
pub const CODEOWNERS_LOCATIONS: &[&str] = &[
    "CODEOWNERS",
    ".github/CODEOWNERS",
    "docs/CODEOWNERS",
    ".gitlab/CODEOWNERS",
];

/// Parse a CODEOWNERS file into ordered rules. Malformed lines (a pattern with no
/// owners) are skipped rather than guessed at.
pub fn parse_codeowners(content: &str) -> Vec<OwnerRule> {
    let mut rules = Vec::new();
    for raw in content.lines() {
        // Strip trailing comments and surrounding whitespace.
        let line = match raw.split_once('#') {
            Some((before, _)) => before,
            None => raw,
        }
        .trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let pattern = match parts.next() {
            Some(p) => p.to_string(),
            None => continue,
        };
        let owners: Vec<String> = parts
            .filter(|t| t.starts_with('@') || t.contains('@'))
            .map(|t| t.to_string())
            .collect();
        if owners.is_empty() {
            // A pattern with no owners in CODEOWNERS *unsets* ownership; we model
            // that by still recording the rule with empty owners so a later match
            // can clear a broader earlier one.
            rules.push(OwnerRule {
                pattern,
                owners: Vec::new(),
            });
            continue;
        }
        rules.push(OwnerRule { pattern, owners });
    }
    rules
}

/// The owners of `path` under `rules` (last matching rule wins). Returns an empty
/// vec when nothing matches or the matching rule explicitly clears ownership.
pub fn owners_for<'a>(path: &str, rules: &'a [OwnerRule]) -> &'a [String] {
    let norm = normalize(path);
    let mut winner: Option<&OwnerRule> = None;
    for rule in rules {
        if pattern_matches(&rule.pattern, &norm) {
            winner = Some(rule);
        }
    }
    winner.map(|r| r.owners.as_slice()).unwrap_or(&[])
}

/// Normalize a path to repo-relative, forward slashes, no leading `./` or `/`.
fn normalize(path: &str) -> String {
    let p = path.replace('\\', "/");
    let p = p.strip_prefix("./").unwrap_or(&p);
    p.strip_prefix('/').unwrap_or(p).to_string()
}

/// GitHub-CODEOWNERS-style glob match. A pattern with a trailing `/` matches a
/// directory's contents; `**` spans directories, `*` and `?` do not cross `/`.
/// An unanchored pattern (no `/` except a trailing one) matches at any depth.
fn pattern_matches(pattern: &str, path: &str) -> bool {
    // `*` alone (or `**`) owns everything.
    if pattern == "*" || pattern == "**" {
        return true;
    }
    let mut pat = pattern.to_string();

    // Trailing slash → match everything inside that directory.
    let dir_only = pat.ends_with('/');
    if dir_only {
        pat.push_str("**");
    }

    // Anchored if it starts with `/` or contains an interior `/`.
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
/// everything else is escaped literally.
fn glob_to_regex(glob: &str) -> String {
    let bytes: Vec<char> = glob.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            '*' => {
                if i + 1 < bytes.len() && bytes[i + 1] == '*' {
                    // `**` (optionally followed by `/`) spans directories.
                    out.push_str(".*");
                    i += 1;
                    if i + 1 < bytes.len() && bytes[i + 1] == '/' {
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

// ── Indexer wiring: materialize ownership into graph nodes + edges ──────────

use crate::graph::{EdgeRelation, GraphBuilder, GraphEdge, GraphNode};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{OnceLock, RwLock};

/// CODEOWNERS rules cached per repo root (parsed once, reused across files).
/// The value is empty when no CODEOWNERS exists, so we don't re-scan disk.
fn rules_cache() -> &'static RwLock<HashMap<String, Vec<OwnerRule>>> {
    static CACHE: OnceLock<RwLock<HashMap<String, Vec<OwnerRule>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn rules_for_root(repo_root: &Path) -> Vec<OwnerRule> {
    let key = repo_root.to_string_lossy().to_string();
    if let Some(r) = rules_cache().read().ok().and_then(|c| c.get(&key).cloned()) {
        return r;
    }
    let rules = CODEOWNERS_LOCATIONS
        .iter()
        .find_map(|loc| std::fs::read_to_string(repo_root.join(loc)).ok())
        .map(|c| parse_codeowners(&c))
        .unwrap_or_default();
    if let Ok(mut c) = rules_cache().write() {
        c.insert(key, rules.clone());
    }
    rules
}

/// Materialize ownership of one file: `OWNED_BY` edges from the file node to each
/// `owner` node per the repo's CODEOWNERS. No CODEOWNERS → nothing emitted.
pub fn resolve(
    file_rel: &str,
    repo_root: &Path,
    builder: &GraphBuilder,
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let rules = rules_for_root(repo_root);
    if rules.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let owners = owners_for(file_rel, &rules);
    if owners.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let source_id = builder.file_node_id(file_rel);
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for owner in owners {
        let target_id = format!("owner:{}", owner);
        nodes.push(GraphNode {
            id: target_id.clone(),
            name: owner.clone(),
            kind: "owner".to_string(),
            file_path: file_rel.to_string(),
            ..Default::default()
        });
        edges.push(GraphEdge {
            source_id: source_id.clone(),
            target_id,
            relation: EdgeRelation::OwnedBy,
            target_name: Some(owner.clone()),
            call_line: 0,
        });
    }
    (nodes, edges)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
# comment line
*           @global-owner
/src/       @backend-team
*.js        @frontend @jane@example.com
/docs/**    @docs-team
src/mcp/mod.rs  @alice
generated/  \n";

    fn rules() -> Vec<OwnerRule> {
        parse_codeowners(SAMPLE)
    }

    #[test]
    fn parses_and_skips_comments() {
        let r = rules();
        assert!(
            r.iter()
                .any(|x| x.pattern == "*" && x.owners == ["@global-owner"])
        );
        assert!(!r.iter().any(|x| x.pattern.starts_with('#')));
    }

    #[test]
    fn last_match_wins() {
        // Both `*` and `/src/` and `src/mcp/mod.rs` match; the last one wins.
        let r = rules();
        assert_eq!(owners_for("src/mcp/mod.rs", &r), &["@alice".to_string()]);
    }

    #[test]
    fn directory_rule_matches_contents() {
        let r = rules();
        assert_eq!(
            owners_for("src/graph.rs", &r),
            &["@backend-team".to_string()]
        );
    }

    #[test]
    fn unanchored_extension_matches_any_depth() {
        // `*.js` is unanchored → matches nested files. (No later rule overrides.)
        let r = rules();
        let o = owners_for("web/app/util.js", &r);
        assert!(o.contains(&"@frontend".to_string()), "got {o:?}");
        assert!(
            o.contains(&"@jane@example.com".to_string()),
            "email owner {o:?}"
        );
    }

    #[test]
    fn double_star_spans_directories() {
        let r = rules();
        assert_eq!(
            owners_for("docs/api/v1/intro.md", &r),
            &["@docs-team".to_string()]
        );
    }

    #[test]
    fn empty_owner_rule_clears_ownership() {
        // `generated/` has no owners → files under it are unowned even though `*`
        // matched earlier.
        let r = rules();
        assert!(owners_for("generated/bundle.js", &r).is_empty());
    }

    #[test]
    fn falls_back_to_global_when_specific_absent() {
        let r = rules();
        assert_eq!(owners_for("README.md", &r), &["@global-owner".to_string()]);
    }

    #[test]
    fn no_rules_no_owner() {
        assert!(owners_for("anything.rs", &[]).is_empty());
    }
}
