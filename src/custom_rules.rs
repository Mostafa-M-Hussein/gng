//! `.ganglia/rules.yml` parser and rule evaluator.
//!
//! Teams define lightweight conventions in a checked-in YAML file; this
//! module loads them and evaluates them against the set of symbols touched
//! by a PR. `evaluate` is a pure function with no IO so it can be unit
//! tested without a filesystem fixture.
//!
//! Wired into the PR analyzer via `analyze::compute_rule_violations`
//! (`src/analyze.rs`), which adapts each `TouchedSymbol` into a
//! `TouchedSymbolView` and runs the loaded rule set against it.

use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::Path;
use tracing::warn;

/// Top-level shape of `.ganglia/rules.yml`.
#[derive(Debug, Deserialize)]
pub struct RuleSet {
    // Deserialized from `.ganglia/rules.yml`; part of the accepted schema.
    #[allow(dead_code)]
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Debug, Deserialize)]
pub struct Rule {
    pub id: String,
    pub level: RuleLevel,
    pub when: RuleWhen,
    pub message: String,
}

/// Predicates available in v1. All set predicates AND together — a rule fires
/// only when every predicate it declares matches. An empty `when` block
/// matches every symbol (useful for project-wide reminders).
#[derive(Debug, Default, Deserialize)]
pub struct RuleWhen {
    /// Regex matched against the symbol name.
    #[serde(default)]
    pub symbol_matches: Option<String>,
    /// Regex matched against the file path (forward-slash form).
    #[serde(default)]
    pub file_matches: Option<String>,
    /// Symbol kind — function | class | type | const | enum | trait | interface | method | struct.
    #[serde(default)]
    pub kind: Option<String>,
    /// True ⇒ require the symbol to be newly added.
    /// False ⇒ require the symbol to NOT be newly added.
    #[serde(default)]
    pub is_new: Option<bool>,
    /// True ⇒ require the symbol to have no tests.
    /// False ⇒ require the symbol to have tests.
    #[serde(default)]
    pub missing_tests: Option<bool>,
    /// Graph-aware predicate over the symbol's caller count.
    ///
    /// `true`  ⇒ symbol must have ≥ 1 caller (block removal / signature change).
    /// `false` ⇒ symbol must have 0 callers (e.g. flag dead helpers).
    /// `{min: N}` ⇒ symbol must have ≥ N callers (load-bearing helpers).
    ///
    /// Populated by the analyzer from the code graph at evaluation time.
    /// When the rule sets this predicate but the analyzer didn't fill the
    /// view's `caller_count`, the field defaults to 0 and the predicate
    /// behaves as if the symbol has no callers — fail-open by construction
    /// so a missing graph index never produces a phantom block.
    #[serde(default)]
    pub has_callers: Option<HasCallersPred>,
    /// True ⇒ require the symbol's public shape to have changed in this PR
    /// (enum variants, type alias body, interface signature, struct/class
    /// fields). False ⇒ require the shape to be unchanged. Backed by the
    /// analyzer's `type-shape-change` risk tag; function-parameter diffing
    /// is a follow-up.
    #[serde(default)]
    pub signature_changed: Option<bool>,
    /// Threshold over `impact.direct` — number of direct downstream callers
    /// reached from this symbol. `{min: N}` matches symbols with ≥ N direct
    /// impacted neighbours. Plain integers (e.g. `impact_direct: 5`) also
    /// work and are treated as `{min: 5}`.
    #[serde(default)]
    pub impact_direct: Option<CountThreshold>,
    /// Threshold over `impact.transitive` — total number of downstream
    /// symbols (any depth) impacted by changes to this symbol. Same form
    /// as `impact_direct`.
    #[serde(default)]
    pub impact_transitive: Option<CountThreshold>,
    /// Threshold over `impact.files_affected` — number of distinct files
    /// reached transitively from this symbol. Same form as `impact_direct`.
    #[serde(default)]
    pub impact_files: Option<CountThreshold>,
    /// Match any symbol whose `risk_tags` list contains this exact string.
    /// Escape hatch for tags the dedicated predicates don't cover yet —
    /// e.g. `risk_tag: "hot-path"` to target the analyzer's hot-path
    /// classification.
    #[serde(default)]
    pub risk_tag: Option<String>,
}

/// Numeric threshold predicate. Accepts both `5` and `{min: 5}` in YAML.
/// The bare-integer form is convenient; the explicit `{min: N}` form keeps
/// rules unambiguous and lets us extend with `max:` or ranges later
/// without breaking existing configs.
#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
pub enum CountThreshold {
    Number(usize),
    Detailed { min: usize },
}

impl CountThreshold {
    pub fn min(&self) -> usize {
        match self {
            CountThreshold::Number(n) => *n,
            CountThreshold::Detailed { min } => *min,
        }
    }
}

/// User-facing shape of the `has_callers` predicate.
///
/// Accepted YAML forms:
/// ```yaml
/// has_callers: true            # any caller
/// has_callers: false           # zero callers
/// has_callers: { min: 5 }      # at least N callers
/// ```
#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
pub enum HasCallersPred {
    /// `true` matches symbols with ≥ 1 caller; `false` matches with 0.
    Bool(bool),
    /// `{min: N}` matches symbols with ≥ N callers.
    MinCount { min: usize },
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum RuleLevel {
    Info,
    Warning,
    Error,
}

impl RuleLevel {
    fn rank(self) -> u8 {
        match self {
            RuleLevel::Info => 0,
            RuleLevel::Warning => 1,
            RuleLevel::Error => 2,
        }
    }
}

/// A single rule firing against a specific symbol.
#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct RuleViolation {
    pub rule_id: String,
    pub level: RuleLevel,
    pub message: String,
    pub symbol: String,
    pub file: String,
    pub line: u32,
}

/// Lightweight view over the analyzer's `TouchedSymbol` so this module
/// doesn't depend on `analyze.rs`. The caller adapts its own structs to
/// this borrow-only shape at the evaluation boundary.
#[derive(Debug, Clone, Copy)]
pub struct TouchedSymbolView<'a> {
    pub name: &'a str,
    pub kind: &'a str,
    pub file: &'a str,
    pub line: u32,
    pub is_added: bool,
    pub has_tests: bool,
    /// Number of distinct callers of this symbol in the code graph.
    /// The analyzer populates this from `Store::get_callers` (already
    /// computed once per touched symbol upstream — no extra graph query
    /// happens during rule evaluation). Defaults to 0 when the graph
    /// index is unavailable; rule authors should treat 0 as "unknown
    /// or none" and write predicates that fail open in that case.
    pub caller_count: usize,
    /// True when the analyzer detected a shape change for this symbol —
    /// mirrors the `type-shape-change` risk tag (ENUM, INTERFACE, TYPE,
    /// STRUCT, CLASS). False for unchanged symbols and function bodies.
    /// A future version of the analyzer will extend this to function
    /// signatures by comparing `extract_signatures` results across the diff.
    pub signature_changed: bool,
    /// Number of direct downstream callers reached from this symbol.
    /// Mirrors `impact.direct` on the analyzer's `TouchedSymbol`.
    pub impact_direct: usize,
    /// Total number of downstream symbols (any depth) impacted by changes
    /// to this symbol. Mirrors `impact.transitive`.
    pub impact_transitive: usize,
    /// Number of distinct files reached transitively from this symbol.
    /// Mirrors `impact.files_affected`.
    pub impact_files: usize,
    /// Full risk tag list as computed by the analyzer (e.g. `hot-path`,
    /// `new-untested`, `type-shape-change`). Borrowed so this view stays
    /// `Copy`; the analyzer's `TouchedSymbol` owns the underlying `Vec`.
    pub risk_tags: &'a [String],
}

/// Load a rule set from `<project_root>/.ganglia/rules.yml`.
///
/// Returns `Ok(None)` when the file is absent — custom rules are opt-in and
/// the common case is no file. Parse errors are surfaced as `Err` so that
/// a typo in user config produces a clear message instead of being silently
/// dropped.
pub fn load(project_root: &Path) -> Result<Option<RuleSet>> {
    let path = project_root.join(".ganglia").join("rules.yml");
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let set: RuleSet =
        serde_yaml::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    // Warn (don't fail) on rule ids that collide with the reserved `gng:`
    // namespace — a future built-in could shadow them silently, and that's
    // exactly the kind of mismatch we want to surface at parse time, not
    // months later when a rule mysteriously stops firing.
    for r in &set.rules {
        if is_reserved_id(&r.id) {
            warn!(
                rule = %r.id,
                "rule id uses the reserved `{}` prefix — pick your own prefix to avoid future collisions with built-in rules",
                RESERVED_ID_PREFIX
            );
        }
    }
    Ok(Some(set))
}

/// Evaluate a rule set against a list of touched symbols.
///
/// Pure function — no IO. Rules with invalid regex are logged via `tracing`
/// and skipped so one bad rule can't fail the whole report. The returned
/// vector is sorted by `(level desc, rule_id asc, file asc, line asc)`.
pub fn evaluate(rules: &RuleSet, symbols: &[TouchedSymbolView<'_>]) -> Vec<RuleViolation> {
    let mut out: Vec<RuleViolation> = Vec::new();

    for rule in &rules.rules {
        let symbol_re = match compile_opt(rule.when.symbol_matches.as_deref()) {
            Ok(re) => re,
            Err(e) => {
                warn!(rule = %rule.id, error = %e, "skipping rule: invalid symbol_matches regex");
                continue;
            }
        };
        let file_re = match compile_opt(rule.when.file_matches.as_deref()) {
            Ok(re) => re,
            Err(e) => {
                warn!(rule = %rule.id, error = %e, "skipping rule: invalid file_matches regex");
                continue;
            }
        };

        for sym in symbols {
            if !matches_rule(&rule.when, symbol_re.as_ref(), file_re.as_ref(), sym) {
                continue;
            }
            out.push(RuleViolation {
                rule_id: rule.id.clone(),
                level: rule.level,
                message: rule.message.clone(),
                symbol: sym.name.to_string(),
                file: sym.file.to_string(),
                line: sym.line,
            });
        }
    }

    out.sort_by(|a, b| {
        b.level
            .rank()
            .cmp(&a.level.rank())
            .then_with(|| a.rule_id.cmp(&b.rule_id))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
    });
    out
}

fn compile_opt(pattern: Option<&str>) -> Result<Option<Regex>, regex::Error> {
    match pattern {
        Some(p) => Regex::new(p).map(Some),
        None => Ok(None),
    }
}

fn matches_rule(
    when: &RuleWhen,
    symbol_re: Option<&Regex>,
    file_re: Option<&Regex>,
    sym: &TouchedSymbolView<'_>,
) -> bool {
    if let Some(re) = symbol_re
        && !re.is_match(sym.name)
    {
        return false;
    }
    if let Some(re) = file_re
        && !re.is_match(sym.file)
    {
        return false;
    }
    if let Some(kind) = &when.kind
        && !kind.eq_ignore_ascii_case(sym.kind)
    {
        return false;
    }
    if let Some(want_new) = when.is_new
        && want_new != sym.is_added
    {
        return false;
    }
    if let Some(want_missing_tests) = when.missing_tests {
        let actually_missing = !sym.has_tests;
        if want_missing_tests != actually_missing {
            return false;
        }
    }
    if let Some(pred) = &when.has_callers {
        let has_any = sym.caller_count > 0;
        let ok = match pred {
            HasCallersPred::Bool(want) => *want == has_any,
            HasCallersPred::MinCount { min } => sym.caller_count >= *min,
        };
        if !ok {
            return false;
        }
    }
    if let Some(want_sig_changed) = when.signature_changed
        && want_sig_changed != sym.signature_changed
    {
        return false;
    }
    if let Some(th) = &when.impact_direct
        && sym.impact_direct < th.min()
    {
        return false;
    }
    if let Some(th) = &when.impact_transitive
        && sym.impact_transitive < th.min()
    {
        return false;
    }
    if let Some(th) = &when.impact_files
        && sym.impact_files < th.min()
    {
        return false;
    }
    if let Some(tag) = &when.risk_tag
        && !sym.risk_tags.iter().any(|t| t == tag)
    {
        return false;
    }
    true
}

/// Rule IDs starting with this prefix are reserved for rules shipped by
/// Ganglia itself. User-defined rules in `.ganglia/rules.yml` should pick
/// their own prefix (the repo's own config uses `gang:`) to stay clear of
/// future built-in rule ids.
pub const RESERVED_ID_PREFIX: &str = "gng:";

/// True if the id is in the reserved namespace. Exposed so future callers
/// (e.g. a `gng rules check` subcommand) can flag user configs that collide
/// with built-in rule ids. The guardrail test on the repo's own rules.yml
/// also uses this to enforce the project's prefix convention.
pub fn is_reserved_id(id: &str) -> bool {
    id.starts_with(RESERVED_ID_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const NO_TAGS: &[String] = &[];

    fn sym<'a>(
        name: &'a str,
        kind: &'a str,
        file: &'a str,
        line: u32,
        is_added: bool,
        has_tests: bool,
    ) -> TouchedSymbolView<'a> {
        TouchedSymbolView {
            name,
            kind,
            file,
            line,
            is_added,
            has_tests,
            caller_count: 0,
            signature_changed: false,
            impact_direct: 0,
            impact_transitive: 0,
            impact_files: 0,
            risk_tags: NO_TAGS,
        }
    }

    /// Same as `sym` but with an explicit caller count for graph predicates.
    fn sym_callers<'a>(
        name: &'a str,
        kind: &'a str,
        file: &'a str,
        line: u32,
        is_added: bool,
        has_tests: bool,
        caller_count: usize,
    ) -> TouchedSymbolView<'a> {
        TouchedSymbolView {
            name,
            kind,
            file,
            line,
            is_added,
            has_tests,
            caller_count,
            signature_changed: false,
            impact_direct: 0,
            impact_transitive: 0,
            impact_files: 0,
            risk_tags: NO_TAGS,
        }
    }

    #[test]
    fn parse_minimal_yaml() {
        let yaml = r#"
version: 1
rules:
  - id: team:no-foo
    level: warning
    when:
      symbol_matches: "^foo_"
    message: "Avoid foo_ prefix"
"#;
        let set: RuleSet = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(set.version, 1);
        assert_eq!(set.rules.len(), 1);
        let r = &set.rules[0];
        assert_eq!(r.id, "team:no-foo");
        assert_eq!(r.level, RuleLevel::Warning);
        assert_eq!(r.when.symbol_matches.as_deref(), Some("^foo_"));
        assert_eq!(r.message, "Avoid foo_ prefix");
    }

    #[test]
    fn parse_missing_file_returns_none() {
        let dir = tempdir().unwrap();
        let result = load(dir.path()).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn parse_invalid_yaml_returns_err() {
        let dir = tempdir().unwrap();
        let cfg_dir = dir.path().join(".ganglia");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        // `level` is required on every rule — leaving it out must fail.
        std::fs::write(
            cfg_dir.join("rules.yml"),
            "rules:\n  - id: bad\n    when: {}\n    message: x\n",
        )
        .unwrap();
        let err = load(dir.path()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("parsing"),
            "expected parsing error, got: {msg}"
        );
    }

    #[test]
    fn parse_round_trip_via_file() {
        let dir = tempdir().unwrap();
        let cfg_dir = dir.path().join(".ganglia");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("rules.yml"),
            "version: 1\nrules:\n  - id: t:1\n    level: info\n    when: {}\n    message: hi\n",
        )
        .unwrap();
        let set = load(dir.path()).unwrap().expect("rules.yml present");
        assert_eq!(set.rules.len(), 1);
        assert_eq!(set.rules[0].level, RuleLevel::Info);
    }

    #[test]
    fn evaluate_symbol_name_regex_match() {
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:names
    level: warning
    when:
      symbol_matches: "^legacy_"
    message: "no new legacy_ symbols"
"#,
        )
        .unwrap();
        let syms = [
            sym("legacy_helper", "function", "src/a.rs", 10, true, false),
            sym("modern_helper", "function", "src/b.rs", 20, true, false),
        ];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].symbol, "legacy_helper");
        assert_eq!(v[0].rule_id, "t:names");
    }

    #[test]
    fn evaluate_file_glob_match() {
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:files
    level: error
    when:
      file_matches: "^legacy/"
    message: "do not modify legacy/"
"#,
        )
        .unwrap();
        let syms = [
            sym("a", "function", "legacy/old.rs", 1, false, true),
            sym("b", "function", "src/new.rs", 1, false, true),
        ];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].file, "legacy/old.rs");
        assert_eq!(v[0].level, RuleLevel::Error);
    }

    #[test]
    fn evaluate_combined_predicates_and() {
        // Rule must fire only when ALL predicates hold (logical AND).
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:and
    level: warning
    when:
      kind: function
      is_new: true
      missing_tests: true
      file_matches: "^src/"
    message: "new public function added without tests"
"#,
        )
        .unwrap();
        let syms = [
            // matches everything
            sym("new_fn", "function", "src/a.rs", 1, true, false),
            // wrong kind
            sym("NewType", "type", "src/a.rs", 1, true, false),
            // not new
            sym("old_fn", "function", "src/a.rs", 1, false, false),
            // has tests
            sym("tested_fn", "function", "src/a.rs", 1, true, true),
            // wrong file
            sym("other_fn", "function", "tests/a.rs", 1, true, false),
        ];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 1, "got: {v:?}");
        assert_eq!(v[0].symbol, "new_fn");
    }

    #[test]
    fn evaluate_skips_rule_with_invalid_regex() {
        // Invalid regex must NOT crash the evaluator. Good rules still fire.
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:broken
    level: error
    when:
      symbol_matches: "([unclosed"
    message: bad
  - id: t:ok
    level: warning
    when:
      symbol_matches: "^ok_"
    message: ok rule
"#,
        )
        .unwrap();
        let syms = [sym("ok_fn", "function", "src/a.rs", 1, true, false)];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].rule_id, "t:ok");
    }

    #[test]
    fn evaluate_orders_by_level_desc() {
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:info
    level: info
    when: {}
    message: i
  - id: t:warn
    level: warning
    when: {}
    message: w
  - id: t:error
    level: error
    when: {}
    message: e
"#,
        )
        .unwrap();
        let syms = [sym("s", "function", "src/a.rs", 1, true, false)];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].level, RuleLevel::Error);
        assert_eq!(v[1].level, RuleLevel::Warning);
        assert_eq!(v[2].level, RuleLevel::Info);
    }

    #[test]
    fn evaluate_empty_when_matches_all_symbols() {
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:all
    level: info
    when: {}
    message: reminder
"#,
        )
        .unwrap();
        let syms = [
            sym("a", "function", "src/a.rs", 1, true, false),
            sym("b", "type", "src/b.rs", 2, false, true),
        ];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn evaluate_ties_break_by_rule_id_then_location() {
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:b
    level: warning
    when: {}
    message: m
  - id: t:a
    level: warning
    when: {}
    message: m
"#,
        )
        .unwrap();
        let syms = [
            sym("s1", "function", "src/z.rs", 5, true, false),
            sym("s2", "function", "src/a.rs", 1, true, false),
        ];
        let v = evaluate(&set, &syms);
        // t:a before t:b at same level, then by file/line within each rule.
        assert_eq!(v[0].rule_id, "t:a");
        assert_eq!(v[0].file, "src/a.rs");
        assert_eq!(v[1].rule_id, "t:a");
        assert_eq!(v[2].rule_id, "t:b");
        assert_eq!(v[2].file, "src/a.rs");
    }

    #[test]
    fn reserved_id_prefix_helper() {
        assert!(is_reserved_id("gng:test-coverage"));
        assert!(!is_reserved_id("team:foo"));
    }

    #[test]
    fn ganglia_own_rules_yml_is_valid() {
        // Guardrail: the live `.ganglia/rules.yml` checked into this repo
        // must always parse cleanly. Catches any engine change that would
        // silently break the dogfood config — without this test, breakage
        // only surfaces when the GitHub App runs and produces no output.
        let project_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let set = load(project_root)
            .expect("load must succeed")
            .expect("repo's own .ganglia/rules.yml must exist — see commit 45d7b9c");
        assert!(
            !set.rules.is_empty(),
            "the repo's rules.yml must define at least one rule"
        );
        let mut ids = std::collections::HashSet::new();
        for r in &set.rules {
            assert!(
                ids.insert(r.id.clone()),
                "duplicate rule id `{}` in .ganglia/rules.yml",
                r.id
            );
            assert!(
                r.id.starts_with("gang:"),
                "project convention: rule ids in this repo start with `gang:`, got `{}`",
                r.id
            );
            assert!(
                !is_reserved_id(&r.id),
                "rule id `{}` collides with the reserved `gng:` namespace",
                r.id
            );
            assert!(
                !r.message.trim().is_empty(),
                "rule `{}` must have a non-empty message — that text shows up in PR comments",
                r.id
            );
        }
    }

    #[test]
    fn evaluate_has_callers_bool_true_fires_only_when_callers_exist() {
        // `has_callers: true` should only match symbols whose caller_count > 0.
        // This is the graph-aware predicate — proves the engine can act on
        // facts derived from the code graph, not just regex over names.
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:no-orphan-removal
    level: error
    when:
      has_callers: true
    message: "function still has callers — block removal"
"#,
        )
        .unwrap();
        let syms = [
            sym_callers("popular_fn", "function", "src/a.rs", 1, false, true, 7),
            sym_callers("orphan_fn", "function", "src/b.rs", 2, false, true, 0),
        ];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 1, "got: {v:?}");
        assert_eq!(v[0].symbol, "popular_fn");
        assert_eq!(v[0].rule_id, "t:no-orphan-removal");
    }

    #[test]
    fn evaluate_has_callers_bool_false_matches_dead_symbols() {
        // `has_callers: false` fires on symbols with zero callers — useful
        // for "flag newly added dead code" style rules.
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:no-dead-code
    level: warning
    when:
      is_new: true
      has_callers: false
    message: "new function added but nothing calls it"
"#,
        )
        .unwrap();
        let syms = [
            sym_callers("new_used", "function", "src/a.rs", 1, true, false, 3),
            sym_callers("new_dead", "function", "src/b.rs", 2, true, false, 0),
        ];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 1, "got: {v:?}");
        assert_eq!(v[0].symbol, "new_dead");
    }

    #[test]
    fn evaluate_has_callers_min_count_threshold() {
        // `has_callers: {min: N}` fires only when caller_count >= N.
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:load-bearing
    level: warning
    when:
      has_callers: { min: 5 }
    message: "load-bearing helper — review carefully"
"#,
        )
        .unwrap();
        let syms = [
            sym_callers("one_caller", "function", "src/a.rs", 1, false, true, 1),
            sym_callers("five_callers", "function", "src/b.rs", 2, false, true, 5),
            sym_callers("many_callers", "function", "src/c.rs", 3, false, true, 42),
        ];
        let v = evaluate(&set, &syms);
        // Both five_callers and many_callers fire; one_caller does not.
        assert_eq!(v.len(), 2, "got: {v:?}");
        let names: Vec<&str> = v.iter().map(|x| x.symbol.as_str()).collect();
        assert!(names.contains(&"five_callers"));
        assert!(names.contains(&"many_callers"));
        assert!(!names.contains(&"one_caller"));
    }

    #[test]
    fn evaluate_signature_changed_true_matches_shape_changes() {
        // `signature_changed: true` should match symbols flagged by the
        // analyzer (mirrors the existing `type-shape-change` risk tag).
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:public-shape-change
    level: error
    when:
      signature_changed: true
    message: "public shape changed — bump major or add migration"
"#,
        )
        .unwrap();
        let mut changed = sym("MyEnum", "enum", "src/a.rs", 1, false, true);
        changed.signature_changed = true;
        let unchanged = sym("OtherEnum", "enum", "src/b.rs", 2, false, true);
        let syms = [changed, unchanged];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 1, "got: {v:?}");
        assert_eq!(v[0].symbol, "MyEnum");
        assert_eq!(v[0].rule_id, "t:public-shape-change");
    }

    #[test]
    fn evaluate_signature_changed_false_matches_unchanged() {
        // `signature_changed: false` should match only unchanged symbols —
        // useful for rules that want to assert "this kind of symbol must
        // not change without an explicit override elsewhere".
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:no-silent-changes
    level: info
    when:
      signature_changed: false
    message: "symbol present in diff but no shape change detected"
"#,
        )
        .unwrap();
        let mut changed = sym("Touched", "type", "src/a.rs", 1, false, true);
        changed.signature_changed = true;
        let unchanged = sym("Steady", "type", "src/b.rs", 2, false, true);
        let syms = [changed, unchanged];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 1, "got: {v:?}");
        assert_eq!(v[0].symbol, "Steady");
    }

    #[test]
    fn evaluate_signature_changed_unset_does_not_filter() {
        // Regression guard: rules without the predicate must ignore the
        // signature_changed field on the view.
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:any-touch
    level: info
    when:
      kind: enum
    message: "touched an enum"
"#,
        )
        .unwrap();
        let mut a = sym("A", "enum", "src/a.rs", 1, false, true);
        a.signature_changed = true;
        let b = sym("B", "enum", "src/b.rs", 2, false, true);
        let syms = [a, b];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 2, "got: {v:?}");
    }

    #[test]
    fn evaluate_impact_transitive_threshold() {
        // `impact_transitive: { min: N }` fires only when impact.transitive >= N.
        // Verifies the number form too — `impact_transitive: 5` should be
        // equivalent to `{ min: 5 }`.
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:wide-blast-radius
    level: warning
    when:
      impact_transitive: { min: 10 }
    message: "10+ downstream symbols affected"
  - id: t:wide-blast-radius-shorthand
    level: warning
    when:
      impact_transitive: 10
    message: "shorthand form, same threshold"
"#,
        )
        .unwrap();
        let mut small = sym("small_fn", "function", "src/a.rs", 1, false, true);
        small.impact_transitive = 3;
        let mut big = sym("big_fn", "function", "src/b.rs", 2, false, true);
        big.impact_transitive = 42;
        let syms = [small, big];
        let v = evaluate(&set, &syms);
        // Both rules should fire on big_fn only — 2 violations total.
        assert_eq!(v.len(), 2, "got: {v:?}");
        assert!(v.iter().all(|x| x.symbol == "big_fn"));
        assert_eq!(
            v.iter()
                .filter(|x| x.rule_id == "t:wide-blast-radius")
                .count(),
            1
        );
        assert_eq!(
            v.iter()
                .filter(|x| x.rule_id == "t:wide-blast-radius-shorthand")
                .count(),
            1
        );
    }

    #[test]
    fn evaluate_impact_direct_and_files_thresholds() {
        // impact_direct and impact_files share the CountThreshold type.
        // Single test covers both to keep the suite tight.
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:many-direct
    level: info
    when:
      impact_direct: 5
    message: "≥5 direct callers"
  - id: t:cross-file
    level: warning
    when:
      impact_files: { min: 3 }
    message: "≥3 files affected"
"#,
        )
        .unwrap();
        let mut a = sym("only_local", "function", "src/a.rs", 1, false, true);
        a.impact_direct = 1;
        a.impact_files = 1;
        let mut b = sym("widely_used", "function", "src/b.rs", 2, false, true);
        b.impact_direct = 7;
        b.impact_files = 4;
        let mut c = sym("only_one_file", "function", "src/c.rs", 3, false, true);
        c.impact_direct = 10;
        c.impact_files = 1;
        let syms = [a, b, c];
        let v = evaluate(&set, &syms);
        // many-direct fires on b (7) and c (10); cross-file fires on b only.
        let by_rule: std::collections::HashMap<_, Vec<_>> = {
            let mut m = std::collections::HashMap::new();
            for x in &v {
                m.entry(x.rule_id.as_str())
                    .or_insert_with(Vec::new)
                    .push(x.symbol.as_str());
            }
            m
        };
        let many = by_rule.get("t:many-direct").cloned().unwrap_or_default();
        let cross = by_rule.get("t:cross-file").cloned().unwrap_or_default();
        assert_eq!(many.len(), 2, "many-direct: {many:?}");
        assert!(many.contains(&"widely_used"));
        assert!(many.contains(&"only_one_file"));
        assert_eq!(cross, vec!["widely_used"]);
    }

    #[test]
    fn evaluate_risk_tag_string_match() {
        // `risk_tag: "hot-path"` matches symbols whose risk_tags list
        // contains exactly that string. Lets users target tags before
        // they get a dedicated predicate.
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:hot-path-touched
    level: warning
    when:
      risk_tag: "hot-path"
    message: "hot path symbol changed"
"#,
        )
        .unwrap();
        let hot_tags = vec!["hot-path".to_string(), "new-untested".to_string()];
        let cold_tags = vec!["new-untested".to_string()];
        let mut hot = sym("hot_fn", "function", "src/a.rs", 1, false, true);
        hot.risk_tags = &hot_tags;
        let mut cold = sym("cold_fn", "function", "src/b.rs", 2, false, true);
        cold.risk_tags = &cold_tags;
        let plain = sym("plain_fn", "function", "src/c.rs", 3, false, true);
        let syms = [hot, cold, plain];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 1, "got: {v:?}");
        assert_eq!(v[0].symbol, "hot_fn");
    }

    #[test]
    fn evaluate_count_threshold_zero_min_matches_everything() {
        // `{min: 0}` is degenerate but legal — should fire on every symbol
        // since every count is >= 0. Guards against off-by-one in the
        // comparison.
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:any-impact
    level: info
    when:
      impact_transitive: 0
    message: "any symbol"
"#,
        )
        .unwrap();
        let syms = [
            sym("a", "function", "src/a.rs", 1, false, true),
            sym("b", "function", "src/b.rs", 2, false, true),
        ];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn evaluate_signature_changed_combines_with_has_callers() {
        // Composite rule: "an enum's shape changed AND it has callers —
        // every consumer needs review". Verifies the new predicate AND's
        // correctly with has_callers, not just with the legacy fields.
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:shape-change-with-callers
    level: error
    when:
      signature_changed: true
      has_callers: true
    message: "shape changed and has callers — review every consumer"
"#,
        )
        .unwrap();
        let mut hot_changed = sym_callers("HotEnum", "enum", "src/a.rs", 1, false, true, 3);
        hot_changed.signature_changed = true;
        let mut cold_changed = sym_callers("ColdEnum", "enum", "src/b.rs", 2, false, true, 0);
        cold_changed.signature_changed = true;
        let mut hot_unchanged = sym_callers("HotEnum2", "enum", "src/c.rs", 3, false, true, 5);
        hot_unchanged.signature_changed = false;
        let syms = [hot_changed, cold_changed, hot_unchanged];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 1, "got: {v:?}");
        assert_eq!(v[0].symbol, "HotEnum");
    }

    #[test]
    fn evaluate_has_callers_unset_does_not_filter() {
        // Rules without the predicate must behave exactly as before: caller_count
        // is ignored. Regression guard against accidentally tightening existing rules.
        let set: RuleSet = serde_yaml::from_str(
            r#"
rules:
  - id: t:nothing-about-callers
    level: info
    when:
      symbol_matches: "^hot_"
    message: "hot path"
"#,
        )
        .unwrap();
        let syms = [
            sym_callers("hot_a", "function", "src/a.rs", 1, false, true, 0),
            sym_callers("hot_b", "function", "src/b.rs", 2, false, true, 99),
        ];
        let v = evaluate(&set, &syms);
        assert_eq!(v.len(), 2, "got: {v:?}");
    }
}
