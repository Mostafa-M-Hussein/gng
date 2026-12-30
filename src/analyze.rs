//! `gng analyze --pr` — structural impact report for a git diff.
//!
//! Wraps the graph store: given `base` and `head` git refs, identifies which
//! indexed symbols were touched, computes caller/impact information, and emits
//! a JSON or markdown report. Designed to be the engine behind both the
//! `ganglia-tools/ganglia-action` GitHub Action and the upcoming PR-bot
//! GitHub App. Stable JSON schema (`schema_version: 1`) so downstream
//! consumers can rely on the shape.

use anyhow::{Context, Result};
use regex::Regex;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use crate::backend::{self, Store};
use crate::config::Config;
use crate::custom_rules::{self, RuleViolation};
use crate::project;

const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Json,
    Markdown,
}

impl OutputFormat {
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_lowercase().as_str() {
            "json" => Ok(Self::Json),
            "md" | "markdown" => Ok(Self::Markdown),
            other => anyhow::bail!("unknown --format `{}` (expected json or markdown)", other),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AnalyzeReport {
    pub schema_version: u32,
    pub base: String,
    pub head: String,
    pub stats: Stats,
    pub touched_symbols: Vec<TouchedSymbol>,
    pub risk: Risk,
    pub test_gap: TestGap,
    pub breaking_changes: Vec<BreakingChange>,
    pub route_traces: Vec<RouteTrace>,
    pub rule_violations: Vec<RuleViolation>,
    pub summary: String,
}

#[derive(Debug, Serialize)]
pub struct RouteTrace {
    pub route: String,
    pub method: String,
    pub handler: String,
    pub handler_file: String,
    pub handler_line: u32,
    pub call_chain: Vec<TraceStep>,
}

#[derive(Debug, Serialize)]
pub struct TraceStep {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
}

#[derive(Debug, Serialize)]
pub struct Stats {
    pub files_changed: usize,
    pub symbols_changed: usize,
    pub symbols_added: usize,
    pub symbols_modified: usize,
}

#[derive(Debug, Serialize, Clone)]
pub struct TouchedSymbol {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    /// "added" if the symbol's start line falls in a hunk that contained no
    /// removals, "modified" otherwise. Best-effort — for v1 we trust the
    /// presence of the symbol in the post-image graph.
    pub status: String,
    pub callers: Vec<CallerRef>,
    pub caller_count: usize,
    pub impact: Impact,
    pub has_tests: bool,
    pub risk_tags: Vec<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct CallerRef {
    pub name: String,
    pub file: String,
    pub line: u32,
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct Impact {
    pub direct: usize,
    pub transitive: usize,
    pub files_affected: usize,
}

#[derive(Debug, Serialize)]
pub struct Risk {
    pub level: String,
    pub reasons: Vec<String>,
}

/// Top-level summary of which touched symbols lack tests. Surfaces the
/// per-symbol `has_tests=false` signal as a dedicated section so it
/// renders prominently in PR comments without forcing readers to scan
/// the full symbol table.
#[derive(Debug, Serialize, Default)]
pub struct TestGap {
    pub total_untested: usize,
    /// Subset of total_untested that were ADDED in this PR (not just
    /// modified). These are the highest-signal gaps — new code with no
    /// test coverage.
    pub new_untested: usize,
    /// Top entries (capped) for inline display in PR comments.
    pub items: Vec<UntestedItem>,
}

#[derive(Debug, Serialize)]
pub struct UntestedItem {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    /// "added" or "modified" — matches TouchedSymbol.status.
    pub status: String,
}

/// A public symbol that was removed in this PR's diff. Heuristic — we
/// scan removed lines for declaration patterns (Rust `pub`, TS `export`,
/// Python top-level non-underscore, Go uppercase identifier). False
/// positives possible on renames; reviewers can override via [skip-ganglia].
#[derive(Debug, Serialize)]
pub struct BreakingChange {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub lang: String,
    /// Original line text (trimmed) for context in the report.
    pub line: String,
    /// "removed" or "signature_changed" — a removed name that reappears
    /// in the same file changed its signature; still breaking for callers,
    /// but reported honestly.
    pub change: String,
}

/// Args parsed by clap and forwarded from main.
pub struct AnalyzeArgs {
    pub path: PathBuf,
    pub base: String,
    pub head: String,
    pub format: OutputFormat,
    pub max_callers: usize,
    pub impact_depth: u32,
    /// Skip the expensive per-symbol enrichment (caller lookup, transitive
    /// impact BFS, route traces). A release can touch hundreds of symbols and
    /// each depth-N impact traversal is costly; `gng narrate` sets this so a
    /// whole-range book stays fast. Stats, touched-symbol names/kinds/status,
    /// and breaking changes are still computed.
    pub lite: bool,
}

pub async fn run(args: AnalyzeArgs) -> Result<()> {
    if !args.path.exists() {
        anyhow::bail!("path does not exist: {}", args.path.display());
    }

    git_preflight(&args.path, &args.base, &args.head)?;

    let changed_lines = collect_changed_lines(&args.path, &args.base, &args.head)?;
    let added_lines = collect_added_lines(&args.path, &args.base, &args.head)?;

    let project_config = project::ProjectConfig::load_or_create(&args.path).await?;
    let config = Config {
        watch_path: args.path.clone(),
        redis_host: project_config.redis_host.clone(),
        redis_port: project_config.redis_port,
        graph_name: project_config.graph_name.clone(),
        flush_interval_ms: 100,
        exclude_patterns: project_config.exclude_paths.clone(),
    };
    let store = backend::open_store(&project_config.backend, &args.path, &config).await?;

    // A PR analysis runs against a freshly-cloned repo that was never
    // indexed, so the graph starts empty and query_all_nodes() below
    // returns nothing — every symbol diff would report "0 symbols".
    // Build the graph first with a one-shot index (a separate Store
    // handle to the same on-disk DB, mirroring the MCP auto-index path).
    let fresh = backend::open_store(&project_config.backend, &args.path, &config).await?;
    if let Err(e) = crate::watcher::quick_index(&config, fresh).await {
        eprintln!("Warning: project indexing failed: {e}");
    }

    let report = report(&args, &store, &changed_lines, &added_lines).await?;

    match args.format {
        OutputFormat::Json => {
            let s = serde_json::to_string_pretty(&report)?;
            println!("{}", s);
        }
        OutputFormat::Markdown => {
            println!("{}", render_markdown(&report));
        }
    }

    Ok(())
}

/// Assemble an [`AnalyzeReport`] for a single `base..head` range against an
/// already-open, already-indexed store. Pure (no stdout, no re-index) so
/// callers like `gng narrate` can invoke it once per release chapter over a
/// single shared index. `changed_lines` / `added_lines` come from
/// [`collect_changed_lines`] / [`collect_added_lines`] for the same range.
pub async fn report(
    args: &AnalyzeArgs,
    store: &Store,
    changed_lines: &[(String, Vec<u32>)],
    added_lines: &[(String, Vec<u32>)],
) -> Result<AnalyzeReport> {
    let nodes = store
        .query_all_nodes()
        .await
        .context("failed to query graph nodes — has the project been indexed?")?;

    let test_files: HashSet<String> = nodes
        .iter()
        .filter(|(_, _, _, file, _, _)| is_test_file(file))
        .map(|(_, _, _, file, _, _)| file.clone())
        .collect();

    let mut touched: Vec<TouchedSymbol> = Vec::new();
    let mut added_count = 0usize;
    let mut modified_count = 0usize;

    for (_id, name, kind, file_path, start_line, end_line) in &nodes {
        if !is_structural(kind) {
            continue;
        }
        // The graph stores 0-based tree-sitter rows; git-diff line numbers
        // are 1-based. Compare and report everything in 1-based space —
        // otherwise new symbols read as "modified" and lines are off by one.
        let start_1 = *start_line as u32 + 1;
        let end_1 = *end_line as u32 + 1;
        let Some(lines) = find_matching_diff_lines(changed_lines, file_path) else {
            continue;
        };
        let overlaps = lines.iter().any(|l| *l >= start_1 && *l <= end_1);
        if !overlaps {
            continue;
        }

        // A symbol is "added" when every line of its body is a diff
        // addition — i.e. the whole symbol is new. The old check only
        // required *some* added line plus "nothing else in the file
        // changed", which mislabels new symbols in any PR that also
        // touches another part of the same file.
        let added_lines_for_file = find_matching_diff_lines(added_lines, file_path);
        let fully_added = added_lines_for_file
            .map(|al| (start_1..=end_1).all(|line| al.contains(&line)))
            .unwrap_or(false);
        let status = if fully_added {
            added_count += 1;
            "added"
        } else {
            modified_count += 1;
            "modified"
        }
        .to_string();

        // Per-symbol enrichment (caller lookup + transitive impact BFS) is the
        // dominant cost — a single high-degree symbol can fan out across the
        // whole graph. `lite` callers (gng narrate) skip it: a release-sized
        // diff has hundreds of touched symbols and the book doesn't need
        // per-symbol impact.
        let callers_with_loc = if args.lite {
            Vec::new()
        } else {
            store
                .get_callers_with_locations(name)
                .await
                .unwrap_or_default()
        };
        let caller_count = callers_with_loc.len();
        let callers: Vec<CallerRef> = callers_with_loc
            .iter()
            .take(args.max_callers)
            .map(|(n, f, def_line, _call_line)| CallerRef {
                name: n.clone(),
                file: rel_path(f, &args.path),
                line: *def_line as u32 + 1,
            })
            .collect();

        let mut impact = Impact::default();
        if !args.lite
            && let Ok(ia) = store.get_impact_analysis(name, args.impact_depth).await
        {
            impact.direct = ia.affected.iter().filter(|a| a.distance == 1).count();
            impact.transitive = ia.affected.len();
            let files: HashSet<&str> = ia.affected.iter().map(|a| a.file_path.as_str()).collect();
            impact.files_affected = files.len();
        }

        let has_tests = symbol_has_tests(&test_files, name, &callers_with_loc);

        let mut risk_tags = Vec::new();
        if caller_count >= 10 {
            risk_tags.push("hot-path".to_string());
        }
        if !has_tests && status == "added" {
            risk_tags.push("new-untested".to_string());
        }
        if matches!(
            kind.as_str(),
            "ENUM" | "INTERFACE" | "TYPE" | "STRUCT" | "CLASS"
        ) {
            risk_tags.push("type-shape-change".to_string());
        }

        touched.push(TouchedSymbol {
            name: name.clone(),
            kind: kind.clone(),
            file: rel_path(file_path, &args.path),
            line: start_1,
            status,
            callers,
            caller_count,
            impact,
            has_tests,
            risk_tags,
        });
    }

    // Sort: highest caller_count first, then by name for stability.
    touched.sort_by(|a, b| {
        b.caller_count
            .cmp(&a.caller_count)
            .then_with(|| a.name.cmp(&b.name))
    });

    let files_changed = changed_lines.len();
    let stats = Stats {
        files_changed,
        symbols_changed: touched.len(),
        symbols_added: added_count,
        symbols_modified: modified_count,
    };
    let mut risk = score_risk(&touched);
    let test_gap = compute_test_gap(&touched);
    let breaking_changes =
        detect_breaking_changes(&args.path, &args.base, &args.head).unwrap_or_default();
    let route_traces = if args.lite {
        Vec::new()
    } else {
        compute_route_traces(&touched, store, &args.path).await
    };
    let rule_violations = compute_rule_violations(&touched, &args.path);

    // An error-level custom rule is treated like a breaking change — the
    // team explicitly declared this pattern unacceptable, so promote risk.
    if rule_violations
        .iter()
        .any(|v| v.level == custom_rules::RuleLevel::Error)
    {
        risk.level = "high".to_string();
        let n = rule_violations
            .iter()
            .filter(|v| v.level == custom_rules::RuleLevel::Error)
            .count();
        risk.reasons.insert(
            0,
            format!(
                "{} custom-rule error{} (.ganglia/rules.yml)",
                n,
                if n == 1 { "" } else { "s" },
            ),
        );
        risk.reasons.truncate(5);
    }

    // Breaking changes are the highest-signal finding — promote risk and
    // prepend a reason so the gate is visible at the top of the comment.
    if !breaking_changes.is_empty() {
        risk.level = "high".to_string();
        let names: Vec<String> = breaking_changes
            .iter()
            .take(3)
            .map(|b| b.name.clone())
            .collect();
        let extra = if breaking_changes.len() > 3 {
            format!(" (+{} more)", breaking_changes.len() - 3)
        } else {
            String::new()
        };
        risk.reasons.insert(
            0,
            format!(
                "{} breaking change{} to public symbols: {}{}",
                breaking_changes.len(),
                if breaking_changes.len() == 1 { "" } else { "s" },
                names.join(", "),
                extra,
            ),
        );
        risk.reasons.truncate(5);
    }

    let summary = format!(
        "{} symbol{} changed across {} file{}. Risk: {}.",
        stats.symbols_changed,
        if stats.symbols_changed == 1 { "" } else { "s" },
        stats.files_changed,
        if stats.files_changed == 1 { "" } else { "s" },
        risk.level,
    );

    let report = AnalyzeReport {
        schema_version: SCHEMA_VERSION,
        base: args.base.clone(),
        head: args.head.clone(),
        stats,
        touched_symbols: touched,
        risk,
        test_gap,
        breaking_changes,
        route_traces,
        rule_violations,
        summary,
    };

    Ok(report)
}

pub(crate) fn git_preflight(path: &Path, base: &str, head: &str) -> Result<()> {
    if !git_available() {
        anyhow::bail!("git is not installed; `gng analyze --pr` requires git");
    }
    if !is_git_repo(path) {
        anyhow::bail!("{} is not a git repository", path.display());
    }
    for r in [base, head] {
        let ok = Command::new("git")
            .args(["rev-parse", "--verify", r])
            .current_dir(path)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            anyhow::bail!(
                "unknown git ref `{}` — try `git fetch --unshallow` or pass an existing ref",
                r
            );
        }
    }
    Ok(())
}

pub(crate) fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub(crate) fn is_git_repo(path: &Path) -> bool {
    Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(path)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Returns map of file → list of post-image line numbers that appear in the diff.
pub(crate) fn collect_changed_lines(
    path: &Path,
    base: &str,
    head: &str,
) -> Result<Vec<(String, Vec<u32>)>> {
    let range = format!("{}..{}", base, head);
    let out = Command::new("git")
        .args(["diff", "-U0", &range])
        .current_dir(path)
        .output()
        .context("git diff failed")?;
    if !out.status.success() {
        anyhow::bail!(
            "git diff {}..{} failed: {}",
            base,
            head,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(parse_diff_lines(
        &String::from_utf8_lossy(&out.stdout),
        false,
    ))
}

/// Only the hunks that are pure-additions (no `-` lines in the hunk).
pub(crate) fn collect_added_lines(
    path: &Path,
    base: &str,
    head: &str,
) -> Result<Vec<(String, Vec<u32>)>> {
    let range = format!("{}..{}", base, head);
    let out = Command::new("git")
        .args(["diff", "-U0", &range])
        .current_dir(path)
        .output()
        .context("git diff failed")?;
    if !out.status.success() {
        anyhow::bail!(
            "git diff {}..{} failed: {}",
            base,
            head,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(parse_diff_lines(
        &String::from_utf8_lossy(&out.stdout),
        true,
    ))
}

fn parse_diff_lines(diff: &str, additions_only: bool) -> Vec<(String, Vec<u32>)> {
    let mut by_file: HashMap<String, Vec<u32>> = HashMap::new();
    let mut current_file = String::new();
    let mut current_hunk_count: u32 = 0;
    let mut hunk_has_removal = false;
    let mut hunk_buffer: Vec<u32> = Vec::new();
    let mut cursor: u32 = 0;

    let flush = |hunk_buffer: &mut Vec<u32>,
                 hunk_has_removal: &mut bool,
                 by_file: &mut HashMap<String, Vec<u32>>,
                 current_file: &str,
                 additions_only: bool| {
        if !hunk_buffer.is_empty() && (!additions_only || !*hunk_has_removal) {
            by_file
                .entry(current_file.to_string())
                .or_default()
                .extend(hunk_buffer.iter().copied());
        }
        hunk_buffer.clear();
        *hunk_has_removal = false;
    };

    for line in diff.lines() {
        if let Some(stripped) = line.strip_prefix("+++ b/") {
            flush(
                &mut hunk_buffer,
                &mut hunk_has_removal,
                &mut by_file,
                &current_file,
                additions_only,
            );
            current_file = stripped.to_string();
        } else if line.starts_with("@@ ") {
            flush(
                &mut hunk_buffer,
                &mut hunk_has_removal,
                &mut by_file,
                &current_file,
                additions_only,
            );
            // Parse +start,count
            if let Some(plus_idx) = line.find('+') {
                let rest = &line[plus_idx + 1..];
                let end = rest.find([' ', '@']).unwrap_or(rest.len());
                let header = &rest[..end];
                let (start_str, count_str) = match header.find(',') {
                    Some(c) => (&header[..c], &header[c + 1..]),
                    None => (header, "1"),
                };
                current_hunk_count = count_str.parse().unwrap_or(1);
                cursor = start_str.parse().unwrap_or(0);
                // If the hunk has zero added lines (pure deletion), nothing to record.
                if current_hunk_count == 0 {
                    cursor = 0;
                }
            }
        } else if line.starts_with('+') && !line.starts_with("+++") {
            if cursor > 0 {
                hunk_buffer.push(cursor);
                cursor += 1;
            }
        } else if line.starts_with('-') && !line.starts_with("---") {
            hunk_has_removal = true;
        }
    }
    // Final hunk
    flush(
        &mut hunk_buffer,
        &mut hunk_has_removal,
        &mut by_file,
        &current_file,
        additions_only,
    );
    let _ = current_hunk_count; // hush unused on some compiler paths

    by_file.into_iter().collect()
}

fn find_matching_diff_lines<'a>(
    map: &'a [(String, Vec<u32>)],
    file_path: &str,
) -> Option<&'a Vec<u32>> {
    map.iter()
        .find(|(f, _)| file_path.ends_with(f.as_str()) || f.ends_with(file_path))
        .map(|(_, v)| v)
}

/// Graph file paths are stored as `<--path arg>/<repo-relative>`. When
/// analysis runs on a worker's temp clone (e.g. /tmp/gh-jobs/1) that
/// prefix would leak into the report — strip the project root so every
/// reported path is repo-relative.
fn rel_path(file: &str, root: &Path) -> String {
    let p = Path::new(file);
    p.strip_prefix(root)
        .or_else(|_| p.strip_prefix("."))
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
}

fn is_structural(kind: &str) -> bool {
    matches!(
        kind,
        "FUNCTION" | "METHOD" | "CLASS" | "STRUCT" | "ENUM" | "INTERFACE" | "TYPE" | "TRAIT"
    )
}

fn is_test_file(file: &str) -> bool {
    let lower = file.to_lowercase();
    lower.contains("/tests/")
        || lower.contains("/test/")
        || lower.contains("__tests__")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".test.tsx")
        || lower.ends_with(".test.js")
        || lower.ends_with(".spec.ts")
        || lower.ends_with(".spec.tsx")
        || lower.ends_with(".spec.js")
        || lower.ends_with("_test.go")
        || lower.ends_with("_test.py")
        || lower.contains("test_")
}

fn symbol_has_tests(
    test_files: &HashSet<String>,
    name: &str,
    callers: &[(String, String, i64, i64)],
) -> bool {
    // Heuristic: any caller of the symbol lives in a test file.
    callers
        .iter()
        .any(|(_, file, _, _)| test_files.contains(file))
        || test_files.iter().any(|tf| tf.contains(name))
}

/// Build the TestGap summary from already-scored TouchedSymbol entries.
/// Order: new-untested first (highest signal), then modified-untested.
/// Capped at 10 items to keep PR comments scannable; the full list is
/// always available in the touched_symbols table.
fn compute_test_gap(touched: &[TouchedSymbol]) -> TestGap {
    let mut new_items: Vec<&TouchedSymbol> = touched
        .iter()
        .filter(|s| !s.has_tests && s.status == "added" && is_structural(&s.kind))
        .collect();
    let mut mod_items: Vec<&TouchedSymbol> = touched
        .iter()
        .filter(|s| !s.has_tests && s.status != "added" && is_structural(&s.kind))
        .collect();
    new_items.sort_by(|a, b| b.caller_count.cmp(&a.caller_count));
    mod_items.sort_by(|a, b| b.caller_count.cmp(&a.caller_count));

    let new_untested = new_items.len();
    let total_untested = new_items.len() + mod_items.len();

    let mut items = Vec::with_capacity(10);
    for s in new_items.into_iter().chain(mod_items.into_iter()).take(10) {
        items.push(UntestedItem {
            name: s.name.clone(),
            kind: s.kind.clone(),
            file: s.file.clone(),
            line: s.line,
            status: s.status.clone(),
        });
    }
    TestGap {
        total_untested,
        new_untested,
        items,
    }
}

/// Loads `.ganglia/rules.yml` from the project root and evaluates it
/// against the touched symbols. A malformed rules file is reported as a
/// single synthetic violation rather than aborting the whole analysis —
/// a config typo should not block the PR report.
fn compute_rule_violations(touched: &[TouchedSymbol], project_root: &Path) -> Vec<RuleViolation> {
    let rules = match custom_rules::load(project_root) {
        Ok(Some(r)) => r,
        Ok(None) => return Vec::new(),
        Err(e) => {
            return vec![RuleViolation {
                rule_id: "gng:rules-parse-error".to_string(),
                level: custom_rules::RuleLevel::Warning,
                message: format!(".ganglia/rules.yml could not be parsed: {}", e),
                symbol: String::new(),
                file: ".ganglia/rules.yml".to_string(),
                line: 0,
            }];
        }
    };
    let views: Vec<custom_rules::TouchedSymbolView<'_>> = touched
        .iter()
        .map(|s| custom_rules::TouchedSymbolView {
            name: &s.name,
            kind: &s.kind,
            file: &s.file,
            line: s.line,
            is_added: s.status == "added",
            has_tests: s.has_tests,
            caller_count: s.caller_count,
            signature_changed: s.risk_tags.iter().any(|t| t == "type-shape-change"),
            impact_direct: s.impact.direct,
            impact_transitive: s.impact.transitive,
            impact_files: s.impact.files_affected,
            risk_tags: &s.risk_tags,
        })
        .collect();
    custom_rules::evaluate(&rules, &views)
}

/// Detects HTTP route registrations among the touched symbols and builds a
/// call chain (up to depth 4) for each handler using the graph store.
/// Capped at 5 traces total (most-touched-by-callers first) to keep PR
/// comments scannable.
async fn compute_route_traces(
    touched: &[TouchedSymbol],
    store: &Store,
    project_root: &Path,
) -> Vec<RouteTrace> {
    // Hono / Express / Fastify: .get("/path", ...) etc.
    let hono_re = Regex::new(r#"\.(get|post|put|patch|delete)\s*\(\s*['"]([^'"]+)['"]"#)
        .expect("static regex");
    // Flask / FastAPI: @app.route("/path", methods=[...])
    let flask_re = Regex::new(r#"@\w+\.route\s*\(\s*['"]([^'"]+)['"]"#).expect("static regex");
    // Go net/http: http.HandleFunc("/path", ...)
    let go_re = Regex::new(r#"HandleFunc\s*\(\s*"([^"]+)""#).expect("static regex");

    let is_route_file = |f: &str| -> bool {
        let lower = f.to_lowercase();
        lower.contains("/routes/")
            || lower.contains("/handlers/")
            || lower.ends_with(".routes.ts")
            || lower.ends_with(".routes.rs")
            || lower.ends_with(".routes.go")
            || lower.ends_with(".routes.py")
    };

    let mut candidates: Vec<(&TouchedSymbol, String, String)> = Vec::new();

    for sym in touched {
        if !is_route_file(&sym.file) {
            continue;
        }
        // Read the source file to find the route registration line.
        let abs = project_root.join(&sym.file);
        let src = match std::fs::read_to_string(&abs) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let lines: Vec<&str> = src.lines().collect();
        // Search within 10 lines before the symbol start (handler declaration
        // line) to find the route registration — common pattern is:
        //   app.get('/path', handlerFn)
        // where handler is on the same line or declared just below.
        let sym_line = sym.line.saturating_sub(1) as usize; // 0-indexed
        let search_start = sym_line.saturating_sub(10);
        let search_end = (sym_line + 5).min(lines.len());
        let window = &lines[search_start..search_end];

        let mut found = false;
        for line in window {
            if let Some(caps) = hono_re.captures(line) {
                let method = caps
                    .get(1)
                    .map(|m| m.as_str().to_uppercase())
                    .unwrap_or_default();
                let route = caps
                    .get(2)
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default();
                candidates.push((sym, method, route));
                found = true;
                break;
            }
            if let Some(caps) = flask_re.captures(line) {
                let route = caps
                    .get(1)
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default();
                // Flask routes default to GET when methods not specified.
                candidates.push((sym, "GET".to_string(), route));
                found = true;
                break;
            }
            if let Some(caps) = go_re.captures(line) {
                let route = caps
                    .get(1)
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default();
                candidates.push((sym, "GET".to_string(), route));
                found = true;
                break;
            }
        }
        // If no explicit route pattern found but the file is a routes file,
        // try scanning the full file for any registration that names this symbol.
        if !found {
            for line in &lines {
                if !line.contains(&sym.name) {
                    continue;
                }
                if let Some(caps) = hono_re.captures(line) {
                    let method = caps
                        .get(1)
                        .map(|m| m.as_str().to_uppercase())
                        .unwrap_or_default();
                    let route = caps
                        .get(2)
                        .map(|m| m.as_str().to_string())
                        .unwrap_or_default();
                    candidates.push((sym, method, route));
                    break;
                }
            }
        }
    }

    // Deduplicate by (handler_name, method, route), most-callers first.
    let mut seen: HashSet<String> = HashSet::new();
    let mut traces: Vec<RouteTrace> = Vec::new();

    for (sym, method, route) in candidates {
        let key = format!("{}:{}:{}", sym.name, method, route);
        if !seen.insert(key) {
            continue;
        }

        let call_chain = build_call_chain(store, &sym.name, 4).await;

        traces.push(RouteTrace {
            route,
            method,
            handler: sym.name.clone(),
            handler_file: short_file(&sym.file),
            handler_line: sym.line,
            call_chain,
        });

        if traces.len() >= 5 {
            break;
        }
    }

    traces
}

/// Recursively follows callees up to `max_depth`, returning a flat chain.
/// Best-effort: stops if the store lookup fails for any link.
async fn build_call_chain(store: &Store, name: &str, max_depth: u32) -> Vec<TraceStep> {
    let mut chain: Vec<TraceStep> = Vec::new();
    let mut current = name.to_string();
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(current.clone());

    for _ in 0..max_depth {
        let callees = match store.get_callees_with_locations(&current).await {
            Ok(v) => v,
            Err(_) => break,
        };
        // Pick the first callee that isn't a cycle.
        let next = callees
            .into_iter()
            .find(|(n, _, _, _)| !visited.contains(n));
        let Some((next_name, next_file, next_line, _)) = next else {
            break;
        };
        visited.insert(next_name.clone());
        chain.push(TraceStep {
            name: next_name.clone(),
            kind: "function".to_string(),
            file: short_file(&next_file),
            line: next_line as u32,
        });
        current = next_name;
    }

    chain
}

fn score_risk(touched: &[TouchedSymbol]) -> Risk {
    let mut reasons = Vec::new();
    let mut score: u32 = 0;

    for s in touched {
        if s.risk_tags.iter().any(|t| t == "hot-path") {
            score += 3;
            reasons.push(format!(
                "{} has {} callers (hot path)",
                s.name, s.caller_count
            ));
        }
        if s.risk_tags.iter().any(|t| t == "new-untested") {
            // A new symbol nobody calls yet cannot have impact — the test-gap
            // section still reports it, but it must not escalate risk.
            if s.caller_count > 0 || s.impact.transitive > 0 {
                score += 2;
                reasons.push(format!("{} is new and has no tests", s.name));
            }
        }
        if s.risk_tags.iter().any(|t| t == "type-shape-change") {
            score += 2;
            reasons.push(format!("{} ({}) is a type-shape change", s.name, s.kind));
        }
        if s.impact.transitive >= 20 {
            score += 1;
            reasons.push(format!(
                "{} affects {} transitive callers",
                s.name, s.impact.transitive
            ));
        }
    }

    let level = match score {
        0..=1 => "low",
        2..=4 => "medium",
        _ => "high",
    }
    .to_string();

    // Cap reason list at 5 to keep PR comments tight.
    reasons.truncate(5);

    Risk { level, reasons }
}

fn render_markdown(r: &AnalyzeReport) -> String {
    let mut out = String::new();
    out.push_str("## Ganglia impact report\n\n");
    out.push_str(&format!("{}\n\n", r.summary));

    if !r.breaking_changes.is_empty() {
        out.push_str(&format!(
            "**Breaking changes ({}):**\n",
            r.breaking_changes.len()
        ));
        for b in r.breaking_changes.iter().take(5) {
            let verb = if b.change == "signature_changed" {
                "signature changed in"
            } else {
                "removed from"
            };
            out.push_str(&format!(
                "- `{}` ({}, {} {})\n",
                b.name,
                b.kind,
                verb,
                short_file(&b.file),
            ));
        }
        if r.breaking_changes.len() > 5 {
            out.push_str(&format!(
                "- _… and {} more_\n",
                r.breaking_changes.len() - 5
            ));
        }
        out.push('\n');
    }

    if r.touched_symbols.is_empty() {
        out.push_str("_No tracked symbols changed in this diff._\n");
        return out;
    }

    out.push_str(&format!(
        "**Touched symbols ({}):**\n",
        r.touched_symbols.len()
    ));
    for s in r.touched_symbols.iter().take(10) {
        let mut tags = String::new();
        if !s.risk_tags.is_empty() {
            tags = format!(" — _{}_", s.risk_tags.join(", "));
        }
        out.push_str(&format!(
            "- `{}` ({}, {} caller{}{}){}\n",
            s.name,
            short_file(&s.file),
            s.caller_count,
            if s.caller_count == 1 { "" } else { "s" },
            if s.has_tests {
                ", tested"
            } else {
                ", **no tests**"
            },
            tags,
        ));
    }
    if r.touched_symbols.len() > 10 {
        out.push_str(&format!(
            "- _… and {} more_\n",
            r.touched_symbols.len() - 10
        ));
    }

    if r.test_gap.total_untested > 0 {
        let new_part = if r.test_gap.new_untested > 0 {
            format!(" ({} new)", r.test_gap.new_untested)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "\n**Test gap:** {} changed symbol{} lack tests{}\n",
            r.test_gap.total_untested,
            if r.test_gap.total_untested == 1 {
                ""
            } else {
                "s"
            },
            new_part,
        ));
        for item in r.test_gap.items.iter().take(5) {
            let marker = if item.status == "added" { " (new)" } else { "" };
            out.push_str(&format!(
                "- `{}` ({}, {}:{}){}\n",
                item.name,
                item.kind,
                short_file(&item.file),
                item.line,
                marker,
            ));
        }
    }

    if !r.route_traces.is_empty() {
        out.push_str(&format!(
            "\n**Routes touched ({}):**\n",
            r.route_traces.len()
        ));
        for rt in r.route_traces.iter().take(5) {
            out.push_str(&format!(
                "- `{} {}` — `{}` ({}:{})\n",
                rt.method, rt.route, rt.handler, rt.handler_file, rt.handler_line,
            ));
            if !rt.call_chain.is_empty() {
                let chain: Vec<String> = rt
                    .call_chain
                    .iter()
                    .take(4)
                    .map(|s| format!("`{}`", s.name))
                    .collect();
                out.push_str(&format!("  → {}\n", chain.join(" → ")));
            }
        }
        if r.route_traces.len() > 5 {
            out.push_str(&format!("- _… and {} more_\n", r.route_traces.len() - 5));
        }
    }

    if !r.rule_violations.is_empty() {
        out.push_str(&format!(
            "\n**Custom rule violations ({}):**\n",
            r.rule_violations.len()
        ));
        for v in r.rule_violations.iter().take(8) {
            let loc = if v.line > 0 {
                format!(" ({}:{})", v.file, v.line)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "- `{:?}` [{}] {}{}\n",
                v.level, v.rule_id, v.message, loc,
            ));
        }
        if r.rule_violations.len() > 8 {
            out.push_str(&format!("- _… and {} more_\n", r.rule_violations.len() - 8));
        }
    }

    out.push_str(&format!("\n**Risk: {}**\n", r.risk.level));
    if !r.risk.reasons.is_empty() {
        for reason in &r.risk.reasons {
            out.push_str(&format!("- {}\n", reason));
        }
    }
    out
}

fn short_file(p: &str) -> String {
    p.rsplit('/').next().unwrap_or(p).to_string()
}

/// Per-language regex pack for matching removed public declarations.
/// Captures: (kind, name). Heuristic — designed to be high-precision
/// (few false positives) at the cost of recall (won't catch every
/// breaking change, e.g. signature changes without removal).
struct BcPatterns {
    rust: Vec<Regex>,
    ts: Vec<Regex>,
    python: Vec<Regex>,
    go: Vec<Regex>,
}

fn bc_patterns() -> &'static BcPatterns {
    static P: OnceLock<BcPatterns> = OnceLock::new();
    P.get_or_init(|| BcPatterns {
        rust: vec![
            // pub fn / pub async fn / pub(crate) fn ...
            Regex::new(r"^\s*pub(?:\([^)]+\))?\s+(?:async\s+|const\s+|unsafe\s+|extern\s+(?:\x22[^\x22]+\x22\s+)?)?(fn|struct|enum|trait|type|const|static|mod)\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
        ],
        ts: vec![
            // export function / class / interface / type / const / let / var / enum
            Regex::new(r"^\s*export\s+(?:default\s+)?(?:async\s+)?(function|class|interface|type|const|let|var|enum)\s+([A-Za-z_$][A-Za-z0-9_$]*)").unwrap(),
        ],
        python: vec![
            // Top-level def / class (no leading whitespace) with non-underscore name.
            Regex::new(r"^(def|class)\s+([A-Za-z][A-Za-z0-9_]*)\s*[\(:]").unwrap(),
        ],
        go: vec![
            // func Foo(...) or func (r *Recv) Foo(...) — exported = leading uppercase.
            Regex::new(r"^func\s+(?:\([^)]+\)\s+)?([A-Z][A-Za-z0-9_]*)\s*\(").unwrap(),
        ],
    })
}

fn detect_lang(file: &str) -> Option<&'static str> {
    let ext = file.rsplit('.').next()?;
    match ext {
        "rs" => Some("rust"),
        "ts" | "tsx" | "mts" | "cts" => Some("ts"),
        "js" | "jsx" | "mjs" | "cjs" => Some("ts"),
        "py" => Some("python"),
        "go" => Some("go"),
        _ => None,
    }
}

/// Scan `git diff base..head` for removed public declarations. Returns
/// at most 25 items — branch protection only needs to know whether the
/// gate fires, not enumerate every removal.
pub(crate) fn detect_breaking_changes(
    path: &Path,
    base: &str,
    head: &str,
) -> Result<Vec<BreakingChange>> {
    let range = format!("{}..{}", base, head);
    let out = Command::new("git")
        .args(["diff", "-U0", &range])
        .current_dir(path)
        .output()
        .context("git diff failed")?;
    if !out.status.success() {
        anyhow::bail!(
            "git diff {}..{} failed: {}",
            base,
            head,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let diff = String::from_utf8_lossy(&out.stdout);
    Ok(scan_diff_for_breaking(&diff))
}

/// Pure-function diff scanner — extracted so tests can feed it a
/// constructed diff string without invoking git.
pub(crate) fn scan_diff_for_breaking(diff: &str) -> Vec<BreakingChange> {
    let patterns = bc_patterns();
    let mut removed: Vec<BreakingChange> = Vec::new();
    // (file, name) pairs added in this diff — a removed name that is
    // re-added in the same file is a signature change, not a removal.
    let mut added: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut current_file = String::new();
    let mut current_lang: Option<&'static str> = None;
    for raw in diff.lines() {
        if let Some(stripped) = raw.strip_prefix("--- a/") {
            current_file = stripped.to_string();
            current_lang = detect_lang(&current_file);
            continue;
        }
        if let Some(stripped) = raw.strip_prefix("+++ b/") {
            // Post-image path — covers new files (--- /dev/null) and keeps
            // additions attributed to the right file.
            current_file = stripped.to_string();
            current_lang = detect_lang(&current_file);
            continue;
        }
        if raw.starts_with("---") || raw.starts_with("+++") || raw.starts_with("@@") {
            continue;
        }
        let (is_removal, content) = if let Some(c) = raw.strip_prefix('-') {
            (true, c)
        } else if let Some(c) = raw.strip_prefix('+') {
            (false, c)
        } else {
            continue;
        };
        let Some(lang) = current_lang else { continue };
        let regexes = match lang {
            "rust" => &patterns.rust,
            "ts" => &patterns.ts,
            "python" => &patterns.python,
            "go" => &patterns.go,
            _ => continue,
        };
        for re in regexes {
            if let Some(caps) = re.captures(content) {
                // Rust/TS regexes capture (kind, name); python/go differ.
                let (kind, name) = match lang {
                    "rust" | "ts" => {
                        let k = caps
                            .get(1)
                            .map(|m| m.as_str().to_string())
                            .unwrap_or_default();
                        let n = caps
                            .get(2)
                            .map(|m| m.as_str().to_string())
                            .unwrap_or_default();
                        (k, n)
                    }
                    "python" => {
                        let k = caps
                            .get(1)
                            .map(|m| m.as_str().to_string())
                            .unwrap_or_default();
                        let n = caps
                            .get(2)
                            .map(|m| m.as_str().to_string())
                            .unwrap_or_default();
                        // Python: skip _underscore_ names (convention = private).
                        if n.starts_with('_') {
                            continue;
                        }
                        (k, n)
                    }
                    "go" => {
                        let n = caps
                            .get(1)
                            .map(|m| m.as_str().to_string())
                            .unwrap_or_default();
                        ("func".to_string(), n)
                    }
                    _ => continue,
                };
                if name.is_empty() {
                    continue;
                }
                if is_removal {
                    removed.push(BreakingChange {
                        name,
                        kind,
                        file: current_file.clone(),
                        lang: lang.to_string(),
                        line: content.trim().to_string(),
                        change: String::new(),
                    });
                } else {
                    added.insert((current_file.clone(), name));
                }
                break; // matched one pattern, move on
            }
        }
    }
    let mut out = removed;
    for b in &mut out {
        b.change = if added.contains(&(b.file.clone(), b.name.clone())) {
            "signature_changed".to_string()
        } else {
            "removed".to_string()
        };
    }
    out.truncate(25);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Helpers for route-trace heuristic unit tests (no Store needed — we test
    // the file-classification and regex layers in isolation).

    fn make_sym(name: &str, file: &str, line: u32) -> TouchedSymbol {
        TouchedSymbol {
            name: name.to_string(),
            kind: "FUNCTION".to_string(),
            file: file.to_string(),
            line,
            status: "modified".to_string(),
            callers: vec![],
            caller_count: 0,
            impact: Impact::default(),
            has_tests: false,
            risk_tags: vec![],
        }
    }

    #[test]
    fn route_file_heuristic_matches_routes_dir() {
        // Files under */routes/* should be treated as candidate route files.
        let sym = make_sym("createOrder", "src/routes/orders.ts", 42);
        let lower = sym.file.to_lowercase();
        assert!(
            lower.contains("/routes/") || lower.contains("/handlers/"),
            "heuristic should match routes dir"
        );
    }

    #[test]
    fn route_file_heuristic_ignores_unrelated_files() {
        // Service files should not be flagged as route files.
        let sym = make_sym("saveOrder", "src/services/order-service.ts", 10);
        let lower = sym.file.to_lowercase();
        assert!(
            !lower.contains("/routes/") && !lower.contains("/handlers/"),
            "service file should not match route heuristic"
        );
    }

    #[test]
    fn hono_route_regex_captures_method_and_path() {
        let re =
            regex::Regex::new(r#"\.(get|post|put|patch|delete)\s*\(\s*['"]([^'"]+)['"]"#).unwrap();
        let line = r#"  app.post('/api/v1/orders', createOrder)"#;
        let caps = re.captures(line).expect("should match");
        assert_eq!(caps.get(1).unwrap().as_str(), "post");
        assert_eq!(caps.get(2).unwrap().as_str(), "/api/v1/orders");
    }

    #[test]
    fn hono_route_regex_no_match_on_non_route_line() {
        let re =
            regex::Regex::new(r#"\.(get|post|put|patch|delete)\s*\(\s*['"]([^'"]+)['"]"#).unwrap();
        let line = "const order = await db.findOne({ id })";
        assert!(re.captures(line).is_none());
    }

    fn diff(file: &str, removed: &[&str], added: &[&str]) -> String {
        let mut s = format!(
            "--- a/{f}\n+++ b/{f}\n@@ -1,{r} +1,{a} @@\n",
            f = file,
            r = removed.len(),
            a = added.len()
        );
        for line in removed {
            s.push('-');
            s.push_str(line);
            s.push('\n');
        }
        for line in added {
            s.push('+');
            s.push_str(line);
            s.push('\n');
        }
        s
    }

    #[test]
    fn detects_removed_pub_fn_rust() {
        let d = diff(
            "src/api.rs",
            &["pub fn login(user: &str) -> Result<()> {"],
            &[],
        );
        let bcs = scan_diff_for_breaking(&d);
        assert_eq!(bcs.len(), 1);
        assert_eq!(bcs[0].name, "login");
        assert_eq!(bcs[0].kind, "fn");
        assert_eq!(bcs[0].lang, "rust");
    }

    #[test]
    fn ignores_removed_private_fn_rust() {
        let d = diff("src/api.rs", &["fn helper() {"], &[]);
        assert!(scan_diff_for_breaking(&d).is_empty());
    }

    #[test]
    fn detects_export_in_ts() {
        let d = diff(
            "src/lib.ts",
            &[
                "export function processOrder(o: Order) {",
                "export interface Order {",
            ],
            &[],
        );
        let bcs = scan_diff_for_breaking(&d);
        assert_eq!(bcs.len(), 2);
        assert_eq!(bcs[0].name, "processOrder");
        assert_eq!(bcs[1].name, "Order");
    }

    #[test]
    fn ignores_non_exported_ts() {
        let d = diff("src/lib.ts", &["function helper() {", "const x = 1;"], &[]);
        assert!(scan_diff_for_breaking(&d).is_empty());
    }

    #[test]
    fn python_top_level_only_non_underscore() {
        let d = diff(
            "api.py",
            &[
                "def public_api():",
                "def _private():",
                "    def nested():",
                "class Order:",
            ],
            &[],
        );
        let bcs = scan_diff_for_breaking(&d);
        // public_api + Order (the leading-space nested one fails the ^ anchor; _private is skipped)
        let names: Vec<&str> = bcs.iter().map(|b| b.name.as_str()).collect();
        assert!(names.contains(&"public_api"));
        assert!(names.contains(&"Order"));
        assert!(!names.contains(&"_private"));
        assert!(!names.contains(&"nested"));
    }

    #[test]
    fn go_uppercase_only() {
        let d = diff(
            "h.go",
            &["func Login() error {", "func helper() error {"],
            &[],
        );
        let bcs = scan_diff_for_breaking(&d);
        assert_eq!(bcs.len(), 1);
        assert_eq!(bcs[0].name, "Login");
    }

    #[test]
    fn ignores_unknown_lang() {
        let d = diff("notes.md", &["pub fn foo() {"], &[]);
        assert!(scan_diff_for_breaking(&d).is_empty());
    }

    #[test]
    fn removed_and_readded_is_signature_change() {
        let d = diff(
            "src/utils/url.ts",
            &["export const mergePath = (...paths: string[]): string => {"],
            &["export const mergePath = (base: string, ...paths: string[]): string => {"],
        );
        let bcs = scan_diff_for_breaking(&d);
        assert_eq!(bcs.len(), 1);
        assert_eq!(bcs[0].name, "mergePath");
        assert_eq!(bcs[0].change, "signature_changed");
    }

    #[test]
    fn plain_removal_stays_removed() {
        let d = diff("src/x.rs", &["pub fn gone() {"], &[]);
        let bcs = scan_diff_for_breaking(&d);
        assert_eq!(bcs.len(), 1);
        assert_eq!(bcs[0].change, "removed");
    }

    #[test]
    fn caps_at_25_items() {
        let mut removed: Vec<String> = (0..40).map(|i| format!("pub fn fn_{}() {{", i)).collect();
        let removed_refs: Vec<&str> = removed.iter_mut().map(|s| s.as_str()).collect();
        let d = diff("src/x.rs", &removed_refs, &[]);
        assert_eq!(scan_diff_for_breaking(&d).len(), 25);
    }
}
