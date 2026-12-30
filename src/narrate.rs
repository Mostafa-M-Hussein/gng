//! `gng narrate` — turn a git version range into a readable, book-style
//! changelog (`BOOK.md`).
//!
//! Splits the range into release chapters (one per tag, or per commit when the
//! range has no tags), reuses [`crate::analyze::report`] for the structural
//! delta of each chapter, and feeds those facts + commit subjects through the
//! shared [`crate::llm`] text provider to produce plain-prose release notes.
//! Prose is cached per chapter in `.gng/narrate_cache.json` so re-runs are
//! cheap and deterministic, and the whole thing degrades to a deterministic
//! template when no LLM provider is configured.

use crate::analyze::{self, AnalyzeArgs, AnalyzeReport, OutputFormat};
use crate::backend;
use crate::config::Config;
use crate::llm;
use crate::project;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct NarrateArgs {
    pub path: PathBuf,
    /// Lower bound of the range. `None` → earliest tag reachable from `to`,
    /// or the root commit when the repo has no tags.
    pub from: Option<String>,
    /// Upper bound of the range (default `HEAD`).
    pub to: String,
    /// Where to write the book.
    pub output: PathBuf,
    /// `release` (chapter per tag) or `commit` (chapter per commit).
    pub per: String,
    /// Skip the LLM and render the deterministic template only.
    pub offline: bool,
    /// Hard cap on chapters (commit mode can otherwise explode).
    pub max_chapters: usize,
    pub max_callers: usize,
    pub impact_depth: u32,
}

/// One book chapter — a contiguous sub-range narrated as a unit.
struct Chapter {
    /// Display label, e.g. a tag name, `Unreleased`, or `<short-sha> subject`.
    title: String,
    /// ISO date of the chapter head (for the heading).
    date: String,
    base: String,
    head: String,
}

pub async fn run(args: NarrateArgs) -> Result<()> {
    if !args.path.exists() {
        anyhow::bail!("path does not exist: {}", args.path.display());
    }
    if !analyze::git_available() {
        anyhow::bail!("git is not installed — gng narrate needs git to walk the range");
    }
    if !analyze::is_git_repo(&args.path) {
        anyhow::bail!("{} is not a git repository", args.path.display());
    }

    let to = args.to.clone();
    let from = match &args.from {
        Some(f) => f.clone(),
        None => resolve_default_from(&args.path, &to)?,
    };
    analyze::git_preflight(&args.path, &from, &to)?;

    // Open the existing index read-only (the running daemon keeps it fresh);
    // narrate never re-indexes — it reuses one graph across all chapters.
    let project_config = project::ProjectConfig::load_or_create(&args.path).await?;
    let config = Config {
        watch_path: args.path.clone(),
        redis_host: project_config.redis_host.clone(),
        redis_port: project_config.redis_port,
        graph_name: project_config.graph_name.clone(),
        flush_interval_ms: 100,
        exclude_patterns: project_config.exclude_paths.clone(),
    };
    let store = backend::open_store_read_only(&project_config.backend, &args.path, &config).await?;

    let chapters = build_chapters(&args, &from, &to)?;
    if chapters.is_empty() {
        anyhow::bail!("no changes found in range {}..{}", from, to);
    }
    eprintln!(
        "narrate: {} chapter(s) across {}..{}",
        chapters.len(),
        from,
        to
    );

    // Prose cache keyed by (base_sha, head_sha, model).
    let provider = if args.offline {
        None
    } else {
        llm::create_provider().unwrap_or(None)
    };
    // The default provider (ollama) is constructed without a connection check,
    // so probe it once: a configured-but-unreachable provider must degrade to
    // the deterministic template NOW — one failed call, not one per chapter —
    // and the book header must say so honestly rather than claim LLM prose.
    let provider = match provider {
        Some(p) => match p.generate("You are a health check.", "Reply with the word: ok", 5) {
            Ok(_) => Some(p),
            Err(e) => {
                eprintln!("narrate: text provider unreachable ({e}); using deterministic template");
                None
            }
        },
        None => None,
    };
    let model = provider.as_ref().map(|p| p.model_id().to_string());
    let model_tag = model.clone().unwrap_or_else(|| "offline".to_string());

    let cache_path = args.path.join(".gng").join("narrate_cache.json");
    let mut cache: HashMap<String, String> = load_cache(&cache_path);
    let mut cache_dirty = false;

    let mut rendered: Vec<String> = Vec::new();
    let mut toc: Vec<String> = Vec::new();

    for ch in &chapters {
        let base_sha = rev_parse(&args.path, &ch.base).unwrap_or_else(|| ch.base.clone());
        let head_sha = rev_parse(&args.path, &ch.head).unwrap_or_else(|| ch.head.clone());
        let key = chapter_key(&base_sha, &head_sha, &model_tag);

        let changed = analyze::collect_changed_lines(&args.path, &ch.base, &ch.head)?;
        let added = analyze::collect_added_lines(&args.path, &ch.base, &ch.head)?;
        let report_args = AnalyzeArgs {
            path: args.path.clone(),
            base: ch.base.clone(),
            head: ch.head.clone(),
            format: OutputFormat::Json,
            max_callers: args.max_callers,
            impact_depth: args.impact_depth,
            lite: true,
        };
        let report = analyze::report(&report_args, &store, &changed, &added).await?;
        let subjects = commit_subjects(&args.path, &ch.base, &ch.head);

        let prose = if let Some(cached) = cache.get(&key) {
            cached.clone()
        } else {
            let p = match &provider {
                Some(provider) => narrate_chapter(provider.as_ref(), ch, &report, &subjects)
                    .unwrap_or_else(|_| template_prose(&report, &subjects)),
                None => template_prose(&report, &subjects),
            };
            cache.insert(key.clone(), p.clone());
            cache_dirty = true;
            p
        };

        let anchor = slugify(&ch.title);
        toc.push(format!("- [{}](#{})", ch.title, anchor));
        rendered.push(render_chapter(ch, &prose, &report));
    }

    if cache_dirty {
        save_cache(&cache_path, &cache);
    }

    // Newest-first reading order.
    rendered.reverse();
    toc.reverse();

    let book = render_book(&project_config.name, &from, &to, &model, &toc, &rendered);
    std::fs::write(&args.output, &book)
        .with_context(|| format!("failed to write {}", args.output.display()))?;
    println!(
        "Wrote {} ({} chapters) to {}",
        project_config.name,
        chapters.len(),
        args.output.display()
    );
    Ok(())
}

/// Build the chapter list for the range. Release mode (default) makes one
/// chapter per tag boundary plus a trailing `Unreleased` chapter when `to` is
/// past the last tag; commit mode makes one chapter per commit.
fn build_chapters(args: &NarrateArgs, from: &str, to: &str) -> Result<Vec<Chapter>> {
    let want_commits = args.per.eq_ignore_ascii_case("commit");
    let tags = if want_commits {
        Vec::new()
    } else {
        tags_in_range(&args.path, from, to)
    };

    if tags.is_empty() {
        // Commit mode (explicit, or no tags in range).
        let mut commits = commits_in_range(&args.path, from, to);
        if !want_commits && !commits.is_empty() {
            eprintln!("narrate: no tags in range — falling back to per-commit chapters");
        }
        if commits.len() > args.max_chapters {
            let dropped = commits.len() - args.max_chapters;
            eprintln!(
                "narrate: range has {} commits; keeping the {} most recent ({} older dropped)",
                commits.len(),
                args.max_chapters,
                dropped
            );
            // commits are oldest→newest; keep the newest max_chapters.
            commits = commits.split_off(dropped);
        }
        return Ok(commits
            .into_iter()
            .map(|c| Chapter {
                title: format!("{} {}", &c.short, c.subject),
                date: c.date,
                base: format!("{}^", c.sha),
                head: c.sha,
            })
            .collect());
    }

    // Release mode: boundaries from -> t1 -> t2 -> ... -> tn (-> to if ahead).
    let mut chapters = Vec::new();
    let mut prev = from.to_string();
    for t in &tags {
        chapters.push(Chapter {
            title: t.name.clone(),
            date: t.date.clone(),
            base: prev.clone(),
            head: t.name.clone(),
        });
        prev = t.name.clone();
    }
    // Trailing unreleased work past the last tag.
    let last_tag = &tags[tags.len() - 1].name;
    if !refs_equal(&args.path, last_tag, to) {
        let date = rev_date(&args.path, to).unwrap_or_default();
        chapters.push(Chapter {
            title: "Unreleased".to_string(),
            date,
            base: last_tag.clone(),
            head: to.to_string(),
        });
    }
    Ok(chapters)
}

struct TagInfo {
    name: String,
    date: String,
}

/// A release tag looks like `v1.2.3` or `1.2.3` — a `v`/`V` prefix or a digit,
/// then a digit. Excludes namespaced tags like `checkpoint/2026-…` that gng
/// and other tooling create but which are not releases.
fn is_version_tag(name: &str) -> bool {
    if name.contains('/') {
        return false;
    }
    let rest = name.strip_prefix(['v', 'V']).unwrap_or(name);
    rest.chars().next().is_some_and(|c| c.is_ascii_digit())
}

struct CommitInfo {
    sha: String,
    short: String,
    date: String,
    subject: String,
}

/// Tags reachable from `to`, that come after `from`, ordered oldest→newest by
/// commit date.
fn tags_in_range(path: &Path, from: &str, to: &str) -> Vec<TagInfo> {
    let out = Command::new("git")
        .args(["tag", "--merged", to])
        .current_dir(path)
        .output();
    let names: Vec<String> = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .filter(|s| is_version_tag(s))
            .collect(),
        _ => return Vec::new(),
    };

    let from_ts = commit_ts(path, from).unwrap_or(0);
    let to_ts = commit_ts(path, to).unwrap_or(i64::MAX);

    let mut tags: Vec<(i64, TagInfo)> = names
        .into_iter()
        .filter_map(|name| {
            let ts = commit_ts(path, &name)?;
            // strictly after `from`, up to and including `to`
            if ts > from_ts && ts <= to_ts {
                let date = rev_date(path, &name).unwrap_or_default();
                Some((ts, TagInfo { name, date }))
            } else {
                None
            }
        })
        .collect();
    tags.sort_by_key(|(ts, _)| *ts);
    tags.into_iter().map(|(_, t)| t).collect()
}

/// Commits in `from..to`, oldest→newest.
fn commits_in_range(path: &Path, from: &str, to: &str) -> Vec<CommitInfo> {
    let range = format!("{}..{}", from, to);
    let out = Command::new("git")
        .args([
            "log",
            "--no-merges",
            "--reverse",
            "--pretty=%H%x1f%h%x1f%cI%x1f%s",
            &range,
        ])
        .current_dir(path)
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|line| {
                let mut parts = line.split('\u{1f}');
                Some(CommitInfo {
                    sha: parts.next()?.to_string(),
                    short: parts.next()?.to_string(),
                    date: parts.next().unwrap_or("").to_string(),
                    subject: parts.next().unwrap_or("").to_string(),
                })
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Commit subjects in `base..head` (newest first), for the prose prompt.
fn commit_subjects(path: &Path, base: &str, head: &str) -> Vec<String> {
    let range = format!("{}..{}", base, head);
    let out = Command::new("git")
        .args(["log", "--no-merges", "--pretty=%s", &range])
        .current_dir(path)
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn resolve_default_from(path: &Path, to: &str) -> Result<String> {
    let tags = tags_in_range(path, "", to);
    if let Some(first) = tags.first() {
        return Ok(first.name.clone());
    }
    // No tags — use the root commit reachable from `to`.
    let out = Command::new("git")
        .args(["rev-list", "--max-parents=0", to])
        .current_dir(path)
        .output()
        .context("git rev-list failed")?;
    let root = String::from_utf8_lossy(&out.stdout)
        .lines()
        .last()
        .unwrap_or("")
        .trim()
        .to_string();
    if root.is_empty() {
        anyhow::bail!("could not resolve a default --from (no tags, no root commit)");
    }
    Ok(root)
}

fn commit_ts(path: &Path, r: &str) -> Option<i64> {
    let out = Command::new("git")
        .args(["log", "-1", "--format=%ct", r])
        .current_dir(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<i64>()
        .ok()
}

fn rev_date(path: &Path, r: &str) -> Option<String> {
    let out = Command::new("git")
        .args(["log", "-1", "--format=%cs", r])
        .current_dir(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn rev_parse(path: &Path, r: &str) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", r])
        .current_dir(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn refs_equal(path: &Path, a: &str, b: &str) -> bool {
    match (rev_parse(path, a), rev_parse(path, b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

fn chapter_key(base_sha: &str, head_sha: &str, model: &str) -> String {
    let input = format!("{base_sha}|{head_sha}|{model}|v1");
    blake3::hash(input.as_bytes()).to_hex().to_string()
}

// ── Prose generation ────────────────────────────────────────────────────────

fn narrate_chapter(
    provider: &dyn llm::TextProvider,
    ch: &Chapter,
    report: &AnalyzeReport,
    subjects: &[String],
) -> Result<String> {
    let system = "You are a release-notes author. Given the commit subjects and a \
structural summary of what changed in a software release, write 1 to 3 short \
paragraphs of plain prose explaining what this release changed and why it \
matters to an engineer reading a changelog. Be concrete and specific. Do NOT \
output bullet lists, headings, or a preamble — prose only.";

    let mut facts = String::new();
    facts.push_str(&format!("Release: {}\n", ch.title));
    facts.push_str(&format!(
        "Scope: {} symbol(s) changed across {} file(s) ({} added, {} modified). Risk: {}.\n",
        report.stats.symbols_changed,
        report.stats.files_changed,
        report.stats.symbols_added,
        report.stats.symbols_modified,
        report.risk.level,
    ));
    if !report.breaking_changes.is_empty() {
        let names: Vec<&str> = report
            .breaking_changes
            .iter()
            .take(8)
            .map(|b| b.name.as_str())
            .collect();
        facts.push_str(&format!(
            "Breaking (removed public symbols): {}\n",
            names.join(", ")
        ));
    }
    if !report.touched_symbols.is_empty() {
        facts.push_str("Changed symbols (sample):\n");
        for s in report.touched_symbols.iter().take(12) {
            facts.push_str(&format!("- {} `{}` ({})\n", s.status, s.name, s.kind));
        }
        if report.touched_symbols.len() > 12 {
            facts.push_str(&format!(
                "- … and {} more\n",
                report.touched_symbols.len() - 12
            ));
        }
    }
    if !subjects.is_empty() {
        facts.push_str("Commits:\n");
        for s in subjects.iter().take(40) {
            facts.push_str(&format!("- {}\n", s));
        }
    }

    let text = provider
        .generate(system, &facts, 600)
        .context("text provider failed")?;
    let text = text.trim().to_string();
    if text.is_empty() {
        anyhow::bail!("empty completion");
    }
    Ok(text)
}

/// Deterministic, LLM-free prose used offline or as the fallback when the
/// provider errors. Still reads as a paragraph + a tight summary.
fn template_prose(report: &AnalyzeReport, subjects: &[String]) -> String {
    let mut out = String::new();
    out.push_str(&report.summary);
    if !report.breaking_changes.is_empty() {
        out.push_str(&format!(
            " This release removed {} public symbol(s), so downstream callers may need updates.",
            report.breaking_changes.len()
        ));
    }
    out.push_str("\n\n");
    if subjects.is_empty() {
        out.push_str("_No commit subjects in this range._");
    } else {
        out.push_str("Commits in this release:\n");
        for s in subjects.iter().take(40) {
            out.push_str(&format!("- {}\n", s));
        }
        if subjects.len() > 40 {
            out.push_str(&format!("- … and {} more\n", subjects.len() - 40));
        }
    }
    out
}

// ── Rendering ────────────────────────────────────────────────────────────────

fn render_chapter(ch: &Chapter, prose: &str, report: &AnalyzeReport) -> String {
    let mut s = String::new();
    if ch.date.is_empty() {
        s.push_str(&format!("## {}\n\n", ch.title));
    } else {
        s.push_str(&format!("## {} — {}\n\n", ch.title, ch.date));
    }
    s.push_str(prose.trim());
    s.push_str("\n\n");
    s.push_str(&render_appendix(report));
    s
}

/// Compact, collapsible "what changed" appendix. Honest under lite analysis:
/// it lists changed symbols by name/kind/status and breaking changes, and does
/// NOT claim caller counts or test coverage (which narrate intentionally
/// skips for speed).
fn render_appendix(report: &AnalyzeReport) -> String {
    if report.stats.symbols_changed == 0 && report.breaking_changes.is_empty() {
        return String::new();
    }
    const CAP: usize = 60;
    let mut s = String::new();
    s.push_str("<details><summary>What changed</summary>\n\n");

    if !report.breaking_changes.is_empty() {
        s.push_str(&format!(
            "**Breaking — {} public symbol(s) removed:**\n",
            report.breaking_changes.len()
        ));
        for b in report.breaking_changes.iter().take(CAP) {
            s.push_str(&format!("- `{}` ({}) — {}\n", b.name, b.kind, b.file));
        }
        s.push('\n');
    }

    let added: Vec<&_> = report
        .touched_symbols
        .iter()
        .filter(|t| t.status == "added")
        .collect();
    let modified: Vec<&_> = report
        .touched_symbols
        .iter()
        .filter(|t| t.status != "added")
        .collect();
    push_section(&mut s, "Added", &added, CAP);
    push_section(&mut s, "Modified", &modified, CAP);

    s.push_str("</details>\n\n");
    s
}

fn push_section(s: &mut String, label: &str, items: &[&crate::analyze::TouchedSymbol], cap: usize) {
    if items.is_empty() {
        return;
    }
    s.push_str(&format!("**{} ({})**\n", label, items.len()));
    for t in items.iter().take(cap) {
        s.push_str(&format!("- `{}` ({}) — {}\n", t.name, t.kind, t.file));
    }
    if items.len() > cap {
        s.push_str(&format!("- … and {} more\n", items.len() - cap));
    }
    s.push('\n');
}

fn render_book(
    project: &str,
    from: &str,
    to: &str,
    model: &Option<String>,
    toc: &[String],
    chapters: &[String],
) -> String {
    let mut s = String::new();
    s.push_str(&format!("# {} — Changelog\n\n", project));
    let how = match model {
        Some(m) => format!("narrated by `{}`", m),
        None => "deterministic template (no LLM provider configured)".to_string(),
    };
    s.push_str(&format!(
        "_Auto-generated by `gng narrate` over `{}..{}` — {}._\n\n",
        from, to, how
    ));
    s.push_str("## Releases\n\n");
    for line in toc {
        s.push_str(line);
        s.push('\n');
    }
    s.push_str("\n---\n\n");
    for ch in chapters {
        s.push_str(ch);
    }
    s.push_str(
        "\n---\n\n_Impact and caller counts are computed against the current code graph, \
so figures are most accurate for recent releases._\n",
    );
    s
}

fn slugify(title: &str) -> String {
    title
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

// ── Cache I/O ────────────────────────────────────────────────────────────────

fn load_cache(path: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_cache(path: &Path, cache: &HashMap<String, String>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(cache) {
        let _ = std::fs::write(path, json);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::{Risk, Stats, TestGap};

    fn empty_report() -> AnalyzeReport {
        AnalyzeReport {
            schema_version: 1,
            base: "a".into(),
            head: "b".into(),
            stats: Stats {
                files_changed: 2,
                symbols_changed: 3,
                symbols_added: 1,
                symbols_modified: 2,
            },
            touched_symbols: vec![],
            risk: Risk {
                level: "low".into(),
                reasons: vec![],
            },
            test_gap: TestGap {
                total_untested: 0,
                new_untested: 0,
                items: vec![],
            },
            breaking_changes: vec![],
            route_traces: vec![],
            rule_violations: vec![],
            summary: "3 symbols changed across 2 files. Risk: low.".into(),
        }
    }

    #[test]
    fn template_prose_is_deterministic_and_nonempty() {
        let r = empty_report();
        let subjects = vec!["fix: a".to_string(), "feat: b".to_string()];
        let a = template_prose(&r, &subjects);
        let b = template_prose(&r, &subjects);
        assert_eq!(a, b, "template prose must be deterministic");
        assert!(a.contains("3 symbols changed"));
        assert!(a.contains("fix: a"));
    }

    #[test]
    fn chapter_key_is_stable_and_model_sensitive() {
        let k1 = chapter_key("base", "head", "gpt-4o-mini");
        let k2 = chapter_key("base", "head", "gpt-4o-mini");
        let k3 = chapter_key("base", "head", "offline");
        assert_eq!(k1, k2, "same inputs → same key");
        assert_ne!(k1, k3, "model change → different key (forces re-narration)");
    }

    #[test]
    fn version_tag_filter_excludes_checkpoints() {
        assert!(is_version_tag("v0.9.100"));
        assert!(is_version_tag("1.2.3"));
        assert!(is_version_tag("V2"));
        assert!(!is_version_tag("checkpoint/2026-06-01T11-23"));
        assert!(!is_version_tag("nightly"));
        assert!(!is_version_tag("release-candidate"));
    }

    #[test]
    fn slugify_makes_anchor_safe() {
        assert_eq!(slugify("v0.9.100"), "v0-9-100");
        assert_eq!(slugify("Unreleased"), "unreleased");
        assert_eq!(slugify("a1b2c3 fix: thing"), "a1b2c3-fix--thing");
    }

    #[test]
    fn render_book_has_title_toc_and_footer() {
        let toc = vec!["- [v1](#v1)".to_string()];
        let chapters = vec!["## v1\n\nbody\n\n".to_string()];
        let book = render_book("proj", "v0", "HEAD", &Some("m".into()), &toc, &chapters);
        assert!(book.contains("# proj — Changelog"));
        assert!(book.contains("## Releases"));
        assert!(book.contains("- [v1](#v1)"));
        assert!(book.contains("current code graph"));
    }

    #[test]
    fn render_book_notes_offline_mode() {
        let book = render_book("p", "a", "b", &None, &[], &[]);
        assert!(book.contains("deterministic template"));
    }
}
