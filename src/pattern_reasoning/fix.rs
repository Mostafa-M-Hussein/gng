//! Apply-half — propose a God-Object split (pure pieces).
//!
//! The MCP tool `code_pattern_fix` (handlers_patterns.rs) does the I/O; this
//! module holds the LLM-proposal parser, the diff renderer, and the prompt
//! builder so they can be unit-tested without the store or a provider.

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct SplitType {
    pub name: String,
    #[serde(default)]
    pub responsibility: String,
    #[serde(default)]
    pub methods: Vec<String>,
    #[serde(default)]
    pub fields: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProposedFile {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Proposal {
    #[serde(default)]
    pub types: Vec<SplitType>,
    #[serde(default)]
    pub files: Vec<ProposedFile>,
}

/// Extract + parse the first JSON object in `raw` into a `Proposal`. Lenient
/// (the LLM may wrap JSON in prose); errors if no parseable object or no files.
/// Slice of the first balanced top-level JSON object in `raw`, skipping braces
/// that occur inside string values (so `}` in file `content` or trailing prose
/// doesn't end the object early). Returns `None` if no balanced object is found.
fn json_object_slice(raw: &str) -> Option<&str> {
    let bytes = raw.as_bytes();
    let start = raw.find('{')?;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for i in start..raw.len() {
        let c = bytes[i];
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
        } else {
            match c {
                b'"' => in_str = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&raw[start..=i]);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

pub fn parse_proposal(raw: &str) -> anyhow::Result<Proposal> {
    let slice =
        json_object_slice(raw).ok_or_else(|| anyhow::anyhow!("no JSON object in proposal"))?;
    let proposal: Proposal = serde_json::from_str(slice)
        .map_err(|e| anyhow::anyhow!("proposal JSON parse failed: {e}"))?;
    if proposal.files.is_empty() {
        anyhow::bail!("proposal has no files to write");
    }
    Ok(proposal)
}

/// Minimal unified diff: trims the common prefix/suffix lines and emits the
/// changed middle as `-old`/`+new`. Good enough for a human preview.
pub fn unified_diff(path: &str, old: &str, new: &str) -> String {
    if old == new {
        return format!("(no change to {path})\n");
    }
    let o: Vec<&str> = old.lines().collect();
    let n: Vec<&str> = new.lines().collect();
    if o == n {
        return format!("(no line change to {path})\n");
    }
    let mut p = 0;
    while p < o.len() && p < n.len() && o[p] == n[p] {
        p += 1;
    }
    let mut s = 0;
    while s < o.len() - p && s < n.len() - p && o[o.len() - 1 - s] == n[n.len() - 1 - s] {
        s += 1;
    }
    let o_mid = &o[p..o.len() - s];
    let n_mid = &n[p..n.len() - s];
    let mut out = format!("--- a/{path}\n+++ b/{path}\n");
    out.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        p + 1,
        o_mid.len(),
        p + 1,
        n_mid.len()
    ));
    for l in o_mid {
        out.push_str(&format!("-{l}\n"));
    }
    for l in n_mid {
        out.push_str(&format!("+{l}\n"));
    }
    out
}

/// Build the (system, user) prompt asking for a God-Object split as JSON.
pub fn build_fix_prompt(type_name: &str, file_path: &str, file_content: &str) -> (String, String) {
    let system = "You refactor an over-large 'God Object' type into smaller, cohesive types. \
                  Propose a split that preserves behaviour. Reply with ONE JSON object only:\n\
                  {\"types\":[{\"name\":...,\"responsibility\":...,\"methods\":[...],\"fields\":[...]}],\
                  \"files\":[{\"path\":...,\"content\":...}]}\n\
                  `files` are the FULL proposed contents: one rewritten original file plus one new \
                  file per extracted type. Keep paths inside the repo. No prose outside the JSON."
        .to_string();
    let user = format!(
        "God Object: `{type_name}` in `{file_path}`.\n\nCurrent source:\n```\n{file_content}\n```\n\n\
         Propose the split as the JSON object described."
    );
    (system, user)
}

/// Dispatches on which pattern/opportunity kind `code_pattern_fix` is acting on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixKind {
    GodObject,
    ConsolidateSharedState,
}

impl FixKind {
    /// Parse from the `kind` tool argument string. Errors on unrecognised kinds.
    pub fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "GodObject" => Ok(Self::GodObject),
            "ConsolidateSharedState" => Ok(Self::ConsolidateSharedState),
            other => Err(format!(
                "unknown kind '{other}'; supported: GodObject, ConsolidateSharedState"
            )),
        }
    }

    /// Pattern name as stored in `cg_pattern_instance.pattern`.
    pub fn pattern_name(&self) -> &'static str {
        match self {
            Self::GodObject => "GodObject",
            Self::ConsolidateSharedState => "ConsolidateSharedState",
        }
    }

    /// Human-readable "not detected" error for this kind.
    pub fn not_found_error(&self, name: &str) -> String {
        match self {
            Self::GodObject => format!(
                "`{name}` is not a detected God-Object (run with GL_PATTERNS=1; see code_patterns_detected)"
            ),
            Self::ConsolidateSharedState => format!(
                "`{name}` is not a detected ConsolidateSharedState opportunity (run with GL_PATTERNS=1; see code_patterns_detected pattern=ConsolidateSharedState)"
            ),
        }
    }

    /// Preview section header.
    pub fn preview_header(&self, name: &str) -> String {
        match self {
            Self::GodObject => format!("Proposed split for God-Object `{name}`"),
            Self::ConsolidateSharedState => {
                format!(
                    "Proposed consolidation for `{name}` (N call sites \u{2192} 1 shared owner)"
                )
            }
        }
    }
}

/// Build the (system, user) prompt asking the LLM to consolidate a shared
/// resource type that is constructed at multiple independent call sites.
/// `caller_files` is a slice of (path, content) pairs (capped at 5 by the caller).
pub fn build_consolidate_prompt(
    type_name: &str,
    file_path: &str,
    file_content: &str,
    instantiation_count: usize,
    caller_files: &[(String, String)],
) -> (String, String) {
    let system = format!(
        "You consolidate a shared resource type (`{type_name}`) that is constructed \
         at {instantiation_count} independent call sites into ONE canonical shared owner \
         (e.g., a `lazy_static!`, `std::sync::OnceLock`, or dependency-injection entry \
         point). Propose the minimal change that gives all callers access to a single \
         instance. Reply with ONE JSON object only:\n\
         {{\"files\":[{{\"path\":...,\"content\":...}}]}}\n\
         Include the rewritten source file plus any caller files that need updating. \
         Keep all paths repo-relative. No prose outside the JSON."
    );
    let mut user = format!(
        "Shared resource: `{type_name}` in `{file_path}` ({instantiation_count} construction sites).\n\n\
         Source:\n```\n{file_content}\n```\n"
    );
    for (cpath, ccontent) in caller_files {
        user.push_str(&format!("\nCaller `{cpath}`:\n```\n{ccontent}\n```\n"));
    }
    if caller_files.is_empty() {
        user.push_str(
            "\n(No caller files provided \u{2014} fix callers manually or re-run after re-indexing.)\n",
        );
    }
    user.push_str("\nPropose the consolidation as the JSON object described.");
    (system, user)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proposal_json() {
        let raw = r#"Here is the split:
        {"types":[{"name":"UserReader","responsibility":"reads","methods":["get"],"fields":["db"]}],
         "files":[{"path":"src/user_reader.rs","content":"pub struct UserReader {}"}]}
        Done."#;
        let p = parse_proposal(raw).unwrap();
        assert_eq!(p.types.len(), 1);
        assert_eq!(p.types[0].name, "UserReader");
        assert_eq!(p.files.len(), 1);
        assert_eq!(p.files[0].path, "src/user_reader.rs");
    }

    #[test]
    fn proposal_without_files_errors() {
        assert!(parse_proposal(r#"{"types":[]}"#).is_err());
    }

    #[test]
    fn non_json_errors() {
        assert!(parse_proposal("no json here").is_err());
    }

    #[test]
    fn unified_diff_new_file_is_all_additions() {
        let d = unified_diff("a.rs", "", "line1\nline2");
        assert!(d.contains("+line1"));
        assert!(d.contains("+line2"));
        assert!(!d.contains("-line1"));
    }

    #[test]
    fn unified_diff_trims_common_context() {
        let d = unified_diff("a.rs", "a\nb\nc", "a\nX\nc");
        assert!(d.contains("-b"));
        assert!(d.contains("+X"));
        assert!(!d.contains("-a"));
    }

    #[test]
    fn parse_proposal_ignores_trailing_prose_with_braces() {
        let raw = r#"{"files":[{"path":"a.rs","content":"fn f() {}"}]}
        Also note: struct Bar { x: i32 }"#;
        let p = parse_proposal(raw).unwrap();
        assert_eq!(p.files.len(), 1);
        assert_eq!(p.files[0].content, "fn f() {}");
    }

    #[test]
    fn parse_proposal_close_before_open_errors() {
        assert!(parse_proposal("} stuff {").is_err());
    }

    #[test]
    fn parse_proposal_braces_but_invalid_json_errors() {
        assert!(parse_proposal("{not valid json}").is_err());
    }

    #[test]
    fn unified_diff_all_deletions() {
        let d = unified_diff("a.rs", "x\ny", "");
        assert!(d.contains("-x"));
        assert!(d.contains("-y"));
        assert!(!d.contains("+x"));
    }

    #[test]
    fn unified_diff_trailing_newline_is_no_line_change() {
        let d = unified_diff("a.rs", "a\n", "a");
        assert!(d.contains("no line change"));
    }

    #[test]
    fn build_fix_prompt_includes_type_and_source() {
        let (sys, user) = build_fix_prompt("Big", "src/big.rs", "struct Big { a: i32 }");
        assert!(sys.to_lowercase().contains("split"));
        assert!(user.contains("Big"));
        assert!(user.contains("struct Big"));
        assert!(sys.contains("\"files\""));
    }

    #[test]
    fn fixkind_from_str_valid() {
        assert!(matches!(
            FixKind::from_str("GodObject").unwrap(),
            FixKind::GodObject
        ));
        assert!(matches!(
            FixKind::from_str("ConsolidateSharedState").unwrap(),
            FixKind::ConsolidateSharedState
        ));
    }

    #[test]
    fn fixkind_from_str_unknown_errors() {
        assert!(FixKind::from_str("Bogus").is_err());
    }

    #[test]
    fn fixkind_pattern_names() {
        assert_eq!(FixKind::GodObject.pattern_name(), "GodObject");
        assert_eq!(
            FixKind::ConsolidateSharedState.pattern_name(),
            "ConsolidateSharedState"
        );
    }

    #[test]
    fn fixkind_not_found_error_mentions_name() {
        let e = FixKind::GodObject.not_found_error("Foo");
        assert!(e.contains("Foo") && e.contains("God-Object"));
        let e2 = FixKind::ConsolidateSharedState.not_found_error("Bar");
        assert!(e2.contains("Bar") && e2.contains("ConsolidateSharedState"));
    }

    #[test]
    fn build_consolidate_prompt_contains_owner_instruction() {
        let (sys, user) = build_consolidate_prompt(
            "AppConfig",
            "src/app_config.rs",
            "pub struct AppConfig { db: String }",
            4,
            &[(
                "src/main.rs".to_string(),
                "let cfg = AppConfig::new();".to_string(),
            )],
        );
        assert!(sys.to_lowercase().contains("shared"));
        assert!(sys.contains("\"files\""));
        assert!(user.contains("AppConfig"));
        assert!(user.contains("src/main.rs"));
        assert!(user.contains("AppConfig::new()"));
    }

    #[test]
    fn build_consolidate_prompt_no_callers_still_valid() {
        let (sys, user) =
            build_consolidate_prompt("Cfg", "src/cfg.rs", "pub struct Cfg {}", 0, &[]);
        assert!(sys.contains("\"files\""));
        assert!(user.contains("Cfg"));
    }
}
