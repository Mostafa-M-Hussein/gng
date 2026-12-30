//! Inline `#GG:` code markers — a TODO-tree-style scanner that lifts book chapters
//! straight out of source comments, plus a manual strip command.
//!
//! Grammar (D1 in the design spec): `<line-comment-token> #GG[(tag)]: <text>` on a
//! single physical line. Scan scope (D2) is the added lines in `base..head` — the
//! same range `capture()` already diffs, so a lifted marker can never be re-lifted
//! into a later capture's book. No dependency on the Cozo graph: pure git plumbing.

use crate::ganglion::book::Chapter;
use regex::Regex;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

/// Cap on how many marker hits get a resolved (`git log -L`) provenance lookup per
/// scan. Parsing the diff for *all* matches is cheap (no I/O beyond the one `git
/// diff` already spawned), so the truncation note below is always accurate — only
/// the per-hit provenance lookups are bounded, at one `git log -L` spawn each.
pub const DEFAULT_MARKER_CAP: usize = 200;

/// `GL_GANGLION_MARKERS` gate — opt-in, mirrors `ganglion_enabled()`'s convention.
/// Absent or any value other than `1`/`true`/`on` means disabled: `auto_capture`
/// runs exactly as it did before this feature existed.
pub fn markers_enabled() -> bool {
    std::env::var("GL_GANGLION_MARKERS")
        .map(|v| {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on")
        })
        .unwrap_or(false)
}

/// Extension -> ordered candidate line-comment tokens (first match wins).
/// Unknown/unmapped extensions fall through to the `//`/`#` default.
pub fn comment_tokens_for(path: &str) -> &'static [&'static str] {
    match ext_of(path).as_str() {
        "py" | "rb" | "sh" | "bash" | "zsh" | "yaml" | "yml" | "toml" | "pl" | "r" => &["#"],
        "sql" | "lua" => &["--"],
        _ => &["//", "#"],
    }
}

fn ext_of(path: &str) -> String {
    path.rsplit('.').next().unwrap_or("").to_ascii_lowercase()
}

fn marker_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^#GG(?:\(([\w-]+)\))?:\s*(.+)$").unwrap())
}

struct LineMarker {
    /// Byte offset where the comment token itself starts (used by `strip_markers`
    /// to truncate trailing-comment lines at the token, preserving real code).
    token_start: usize,
    tag: Option<String>,
    text: String,
}

/// Find the first comment token (per `comment_tokens_for`) present in `line`,
/// returning `(token_start, token_end)` byte offsets.
fn find_comment_token(line: &str, file: &str) -> Option<(usize, usize)> {
    for tok in comment_tokens_for(file) {
        if let Some(idx) = line.find(tok) {
            return Some((idx, idx + tok.len()));
        }
    }
    None
}

/// Match `#GG[(tag)]: text` immediately (modulo whitespace) after the comment
/// token. A comment token with unrelated trailing text (`// blah #GG: x`) is NOT
/// a marker — the marker must start right where the comment starts.
fn match_marker(line: &str, file: &str) -> Option<LineMarker> {
    let (start, after_idx) = find_comment_token(line, file)?;
    let after = line[after_idx..].trim_start();
    let caps = marker_regex().captures(after)?;
    let text = caps.get(2)?.as_str().trim().to_string();
    if text.is_empty() {
        return None;
    }
    let tag = caps.get(1).map(|m| m.as_str().to_string());
    Some(LineMarker {
        token_start: start,
        tag,
        text,
    })
}

#[derive(Debug, Clone, PartialEq)]
struct RawMarker {
    file: String,
    line: u32,
    tag: Option<String>,
    text: String,
}

/// Parse a `git diff -U0`-style unified diff, returning one entry per `#GG:`
/// marker found on an *added* line. Context and removed lines are ignored
/// entirely — under `-U0` there are no context lines anyway, but a marker
/// present only on a `-` (removed) line must never count: it doesn't exist at
/// `head`, so lifting it would be lifting something that's gone.
fn parse_added_markers(diff_text: &str) -> Vec<RawMarker> {
    let mut matches = Vec::new();
    let mut current_file: Option<String> = None;
    let mut new_line: u32 = 0;
    for line in diff_text.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            let path = path.trim();
            current_file = if path == "/dev/null" {
                None
            } else {
                Some(path.strip_prefix("b/").unwrap_or(path).to_string())
            };
            continue;
        }
        if line.starts_with("--- ") {
            continue;
        }
        if let Some(hunk) = line.strip_prefix("@@ ") {
            if let Some(start) = parse_hunk_new_start(hunk) {
                new_line = start;
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix('+') {
            if let Some(file) = &current_file {
                if let Some(m) = match_marker(rest, file) {
                    matches.push(RawMarker {
                        file: file.clone(),
                        line: new_line,
                        tag: m.tag,
                        text: m.text,
                    });
                }
            }
            new_line += 1;
            continue;
        }
        // '-' removed lines, "diff --git", "index ..." headers etc: not content,
        // and under -U0 there are no ' ' context lines — nothing else advances
        // new_line.
    }
    matches
}

/// Parse the new-file starting line number out of a `-a,b +c,d @@` hunk header
/// tail (the `@@ ` prefix is already stripped by the caller).
fn parse_hunk_new_start(hunk: &str) -> Option<u32> {
    let plus_idx = hunk.find('+')?;
    let rest = &hunk[plus_idx + 1..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

fn git_out(repo: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn split_commit_date(out: &str) -> Option<(String, String)> {
    let first_line = out.lines().next()?;
    let mut parts = first_line.splitn(2, '\u{1f}');
    let commit = parts.next()?.to_string();
    let date = parts.next()?.to_string();
    if commit.is_empty() {
        return None;
    }
    Some((commit, date))
}

/// Resolve the introducing commit + author-date for one marker line via a
/// targeted `git log -L`. Renames, merge commits, and other `-L` quirks make
/// this fail sometimes — on failure the caller falls back to `(head, now)`
/// rather than dropping the hit (see `scan_range`'s doc comment).
fn resolve_provenance(
    repo: &Path,
    base: &str,
    head: &str,
    file: &str,
    line: u32,
) -> Option<(String, String)> {
    let range = format!("{base}..{head}");
    let l_arg = format!("-L{line},{line}:{file}");
    let out = git_out(repo, &["log", "-1", "--format=%H%x1f%aI", &l_arg, &range])?;
    split_commit_date(&out)
}

#[derive(Debug, Clone, PartialEq)]
pub struct MarkerHit {
    pub file: String,
    pub line: u32,
    pub tag: Option<String>,
    pub text: String,
    pub commit: String,
    pub author_date: String,
}

/// Scan `base..head` for `#GG:` markers on added lines and resolve each hit's
/// introducing-commit provenance. One `git diff -U0` spawn, plus at most `cap`
/// `git log -L` spawns (one per surviving hit — see `DEFAULT_MARKER_CAP`'s doc
/// comment for the cost model). Never errors: any failure (not a git repo,
/// unresolvable range, empty diff) yields `[]`, matching "never break a
/// capture on a scan error".
pub fn scan_range(repo: &Path, base: &str, head: &str, cap: usize) -> Vec<MarkerHit> {
    if base.is_empty() || head.is_empty() {
        return Vec::new();
    }
    let Some(diff) = git_out(repo, &["diff", "-U0", &format!("{base}..{head}")]) else {
        return Vec::new();
    };
    if diff.is_empty() {
        return Vec::new();
    }
    let raw = parse_added_markers(&diff);
    let total = raw.len();
    let mut hits: Vec<MarkerHit> = Vec::new();
    for m in raw.into_iter().take(cap) {
        let (commit, author_date) = resolve_provenance(repo, base, head, &m.file, m.line)
            .unwrap_or_else(|| (head.to_string(), crate::ganglion::now_iso()));
        hits.push(MarkerHit {
            file: m.file,
            line: m.line,
            tag: m.tag,
            text: m.text,
            commit,
            author_date,
        });
    }
    if total > cap {
        let (commit, author_date) = git_out(repo, &["log", "-1", "--format=%H%x1f%aI", head])
            .and_then(|s| split_commit_date(&s))
            .unwrap_or_else(|| (head.to_string(), crate::ganglion::now_iso()));
        hits.push(MarkerHit {
            file: String::new(),
            line: 0,
            tag: None,
            text: format!(
                "…({} more inline markers not captured — diff too large)",
                total - cap
            ),
            commit,
            author_date,
        });
    }
    hits
}

/// `MarkerHit` -> `Chapter`: `ts` = the introducing commit's author-date, `head_ref`
/// = the introducing commit, tags = the marker's own `(tag)` (if any) plus an
/// automatic `"inline"` tag so provenance is visible without a schema change (E5).
pub fn to_chapters(hits: Vec<MarkerHit>) -> Vec<Chapter> {
    hits.into_iter()
        .map(|h| {
            let mut tags = Vec::new();
            if let Some(t) = h.tag {
                tags.push(t);
            }
            tags.push("inline".to_string());
            Chapter {
                ts: h.author_date,
                head_ref: h.commit,
                text: h.text,
                tags,
                sub: None,
            }
        })
        .collect()
}

/// Pool CLI-authored chapters and marker-derived chapters into one list, sorted
/// by `ts` ascending (D3), with exact-text (post-trim) dedup keeping the first
/// occurrence (D4). Pure, no I/O.
pub fn merge_chapters(cli: Vec<Chapter>, markers: Vec<Chapter>) -> Vec<Chapter> {
    let mut all: Vec<Chapter> = cli;
    all.extend(markers);
    all.sort_by(|a, b| a.ts.cmp(&b.ts));
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    all.into_iter()
        .filter(|c| seen.insert(c.text.trim().to_string()))
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct StripHit {
    pub file: String,
    pub line: u32,
    pub text: String,
}

fn safe_join(repo: &Path, rel: &str) -> Option<std::path::PathBuf> {
    if rel.is_empty() {
        return None;
    }
    let candidate = Path::new(rel);
    if candidate.is_absolute()
        || candidate
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(repo.join(candidate))
}

/// Remove `#GG:` marker lines found in `base..head` from the working tree.
///
/// Dry-run by construction: with `apply = false` this only computes and returns
/// the hits — zero filesystem writes. With `apply = true`, each hit's line is
/// rewritten in place (a marker-only line is deleted; a trailing-comment line is
/// truncated at the comment token, preserving the code before it). Before writing
/// each line, the current file content is re-checked against what was scanned —
/// if the line no longer contains the matched marker text (race with a concurrent
/// edit), it is skipped rather than blind-overwritten. Never stages or commits.
fn tracked_files(repo: &Path) -> Vec<String> {
    let Some(out) = git_out(repo, &["ls-files"]) else {
        return Vec::new();
    };
    out.lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Scan the working tree (git-tracked files only) for `#GG:` marker lines and,
/// when `apply` is true, strip them in place. Unlike `scan_range`, this never
/// consults git history/diffs — it always reflects exactly what's on disk right
/// now, so it still finds markers immediately after an auto-capture collapses
/// `base..head` to an empty range.
pub fn strip_markers(repo: &Path, apply: bool) -> Vec<StripHit> {
    let mut results = Vec::new();

    for file in tracked_files(repo) {
        let Some(full_path) = safe_join(repo, &file) else {
            continue;
        };
        let Ok(contents) = std::fs::read_to_string(&full_path) else {
            continue;
        };
        let had_trailing_newline = contents.ends_with('\n');
        let mut lines: Vec<String> = contents.lines().map(String::from).collect();

        let marker_idxs: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| match_marker(line, &file).is_some())
            .map(|(idx, _)| idx)
            .collect();
        if marker_idxs.is_empty() {
            continue;
        }

        let mut changed = false;
        // Process from the bottom of the file up so removing a line never
        // invalidates the still-pending (smaller) indices.
        for &idx in marker_idxs.iter().rev() {
            // Re-verify against the CURRENT working-tree content right before
            // rewriting — nothing here is derived from stale diff data, but
            // this keeps the same match-then-mutate discipline as the lift path.
            let current = lines[idx].clone();
            let Some(lm) = match_marker(&current, &file) else {
                continue;
            };
            results.push(StripHit {
                file: file.clone(),
                line: (idx + 1) as u32,
                text: lm.text.clone(),
            });

            if apply {
                let prefix = &current[..lm.token_start];
                if prefix.trim().is_empty() {
                    lines.remove(idx);
                } else {
                    lines[idx] = prefix.trim_end().to_string();
                }
                changed = true;
            }
        }

        if apply && changed {
            let mut out = lines.join("\n");
            if had_trailing_newline && !out.is_empty() {
                out.push('\n');
            }
            let _ = std::fs::write(&full_path, out);
        }
    }

    results.sort_by(|a, b| a.file.cmp(&b.file).then(a.line.cmp(&b.line)));
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(ts: &str, text: &str) -> Chapter {
        Chapter {
            ts: ts.into(),
            head_ref: "cafe".into(),
            text: text.into(),
            tags: vec![],
            sub: None,
        }
    }

    // -- comment_tokens_for --------------------------------------------------

    #[test]
    fn comment_tokens_known_extensions() {
        assert_eq!(comment_tokens_for("foo.py"), &["#"]);
        assert_eq!(comment_tokens_for("foo.rs"), &["//", "#"]);
        assert_eq!(comment_tokens_for("foo.sql"), &["--"]);
        assert_eq!(comment_tokens_for("foo.ts"), &["//", "#"]);
    }

    #[test]
    fn comment_tokens_unknown_extension_falls_back() {
        assert_eq!(comment_tokens_for("foo.weird"), &["//", "#"]);
        assert_eq!(comment_tokens_for("no_extension_at_all"), &["//", "#"]);
    }

    // -- marker-line matcher --------------------------------------------------

    #[test]
    fn matches_leading_line_comment() {
        let m = match_marker("// #GG: chose exponential backoff", "x.rs").unwrap();
        assert_eq!(m.text, "chose exponential backoff");
        assert_eq!(m.tag, None);
    }

    #[test]
    fn matches_trailing_comment_after_code() {
        let m = match_marker("let x = 5; // #GG: chose 5 as default", "x.rs").unwrap();
        assert_eq!(m.text, "chose 5 as default");
        assert!(m.token_start > 0);
    }

    #[test]
    fn matches_tagged_marker() {
        let m = match_marker("# #GG(perf): avoid N+1 here", "x.py").unwrap();
        assert_eq!(m.tag, Some("perf".to_string()));
        assert_eq!(m.text, "avoid N+1 here");
    }

    #[test]
    fn no_comment_token_no_match() {
        assert!(match_marker("#GG: no comment token on this py-only line", "x.json").is_none());
    }

    #[test]
    fn hash_gg_without_colon_no_match() {
        assert!(match_marker("// #GG no colon here", "x.rs").is_none());
    }

    #[test]
    fn marker_text_mid_identifier_no_match() {
        assert!(match_marker("// some_GGvariable_name", "x.rs").is_none());
        assert!(match_marker("// #GGX: not a real marker", "x.rs").is_none());
    }

    #[test]
    fn unrelated_text_before_marker_on_same_comment_no_match() {
        // The marker must start right where the comment starts, not appear later
        // in an unrelated trailing comment.
        assert!(match_marker("// just a normal comment, no marker here", "x.rs").is_none());
    }

    // -- diff-hunk parser -----------------------------------------------------

    #[test]
    fn parses_added_only_marker() {
        let diff = "diff --git a/x.rs b/x.rs\n\
index 111..222 100644\n\
--- a/x.rs\n\
+++ b/x.rs\n\
@@ -1,0 +2,1 @@\n\
+// #GG: added marker\n";
        let hits = parse_added_markers(diff);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file, "x.rs");
        assert_eq!(hits[0].line, 2);
        assert_eq!(hits[0].text, "added marker");
    }

    #[test]
    fn context_and_removed_lines_are_not_lifted() {
        let diff = "diff --git a/x.rs b/x.rs\n\
index 111..222 100644\n\
--- a/x.rs\n\
+++ b/x.rs\n\
@@ -1,1 +1,1 @@\n\
-// #GG: removed marker, must not be lifted\n\
+// plain replacement line, no marker\n";
        let hits = parse_added_markers(diff);
        assert!(
            hits.is_empty(),
            "a marker only present on a removed line must never be lifted"
        );
    }

    #[test]
    fn multiple_hunks_and_files_track_line_numbers_independently() {
        let diff = "diff --git a/a.rs b/a.rs\n\
--- a/a.rs\n\
+++ b/a.rs\n\
@@ -0,0 +5,1 @@\n\
+// #GG: marker in a.rs\n\
diff --git a/b.py b/b.py\n\
--- a/b.py\n\
+++ b/b.py\n\
@@ -0,0 +9,1 @@\n\
+# #GG: marker in b.py\n";
        let hits = parse_added_markers(diff);
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[0].file.as_str(), hits[0].line), ("a.rs", 5));
        assert_eq!((hits[1].file.as_str(), hits[1].line), ("b.py", 9));
    }

    #[test]
    fn renamed_file_uses_new_path() {
        let diff = "diff --git a/old.rs b/new.rs\n\
similarity index 90%\n\
rename from old.rs\n\
rename to new.rs\n\
--- a/old.rs\n\
+++ b/new.rs\n\
@@ -3,0 +4,1 @@\n\
+// #GG: marker after rename\n";
        let hits = parse_added_markers(diff);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file, "new.rs");
    }

    // -- merge_chapters ---------------------------------------------------------

    #[test]
    fn merge_orders_by_ts_interleaving_marker_between_cli_chapters() {
        let cli = vec![
            ch("2026-07-02T10:00:00Z", "cli chapter one"),
            ch("2026-07-02T10:10:00Z", "cli chapter two"),
        ];
        let markers = vec![ch("2026-07-02T10:05:00Z", "marker chapter")];
        let merged = merge_chapters(cli, markers);
        let texts: Vec<&str> = merged.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["cli chapter one", "marker chapter", "cli chapter two"]
        );
    }

    #[test]
    fn merge_dedups_exact_text_keeping_first() {
        let cli = vec![ch("2026-07-02T10:00:00Z", "same text")];
        let markers = vec![ch("2026-07-02T10:05:00Z", "  same text  ")];
        let merged = merge_chapters(cli, markers);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].ts, "2026-07-02T10:00:00Z");
    }

    #[test]
    fn merge_stable_on_ts_ties() {
        let cli = vec![ch("2026-07-02T10:00:00Z", "cli first")];
        let markers = vec![ch("2026-07-02T10:00:00Z", "marker second")];
        let merged = merge_chapters(cli, markers);
        let texts: Vec<&str> = merged.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, vec!["cli first", "marker second"]);
    }

    // -- markers_enabled ----------------------------------------------------

    #[test]
    fn markers_enabled_env_gate() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let guard = crate::local_memory::home_lock();
        unsafe {
            std::env::remove_var("GL_GANGLION_MARKERS");
        }
        assert!(
            !markers_enabled(),
            "absent env var must default to disabled"
        );
        unsafe {
            std::env::set_var("GL_GANGLION_MARKERS", "1");
        }
        assert!(markers_enabled());
        unsafe {
            std::env::set_var("GL_GANGLION_MARKERS", "0");
        }
        assert!(!markers_enabled());
        unsafe {
            std::env::remove_var("GL_GANGLION_MARKERS");
        }
        drop(guard);
    }

    // -- strip_markers --------------------------------------------------------

    fn sh(repo: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        sh(p, &["init", "-q"]);
        sh(p, &["config", "user.email", "t@t"]);
        sh(p, &["config", "user.name", "t"]);
        std::fs::write(p.join("a.rs"), "fn main() {}\n").unwrap();
        sh(p, &["add", "."]);
        sh(p, &["commit", "-q", "-m", "c1"]);
        dir
    }

    #[test]
    fn strip_dry_run_touches_nothing() {
        let dir = init_repo();
        let repo = dir.path();

        std::fs::write(
            repo.join("a.rs"),
            "fn main() {}\n// #GG: chose this approach\n",
        )
        .unwrap();
        sh(repo, &["add", "."]);
        sh(repo, &["commit", "-q", "-m", "c2"]);

        let before = std::fs::read_to_string(repo.join("a.rs")).unwrap();
        let hits = strip_markers(repo, false);
        let after = std::fs::read_to_string(repo.join("a.rs")).unwrap();

        assert_eq!(before, after, "dry run must not touch the filesystem");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "chose this approach");
    }

    #[test]
    fn strip_ignores_untracked_files_and_scans_multiple_tracked_files() {
        let dir = init_repo();
        let repo = dir.path();

        // Tracked file with a marker.
        std::fs::write(
            repo.join("a.rs"),
            "fn main() {}\n// #GG: chose this approach\n",
        )
        .unwrap();
        // Tracked file (different extension/comment token) with a marker.
        std::fs::write(repo.join("b.py"), "x = 1\n# #GG: python marker\n").unwrap();
        // Tracked file with no marker at all.
        std::fs::write(repo.join("c.rs"), "fn noop() {}\n").unwrap();
        sh(repo, &["add", "a.rs", "b.py", "c.rs"]);
        sh(repo, &["commit", "-q", "-m", "c2"]);

        // Untracked file with a marker — must never be scanned, reported, or touched.
        let untracked_before = "fn untouched() {}\n// #GG: should never be seen\n";
        std::fs::write(repo.join("untracked.rs"), untracked_before).unwrap();

        let status_before = git_out(repo, &["status", "--porcelain"]).unwrap();

        let hits = strip_markers(repo, false);

        let mut files: Vec<&str> = hits.iter().map(|h| h.file.as_str()).collect();
        files.sort();
        assert_eq!(
            files,
            vec!["a.rs", "b.py"],
            "only tracked files with markers are reported; c.rs (no marker) and \
             untracked.rs (untracked) must be absent"
        );

        let untracked_after = std::fs::read_to_string(repo.join("untracked.rs")).unwrap();
        assert_eq!(
            untracked_before, untracked_after,
            "an untracked file must never be scanned or modified"
        );

        let status_after = git_out(repo, &["status", "--porcelain"]).unwrap();
        assert_eq!(
            status_before, status_after,
            "dry run must not change git status (no staging, no commit)"
        );
        assert!(
            status_after.contains("?? untracked.rs"),
            "the untracked file must remain untracked: {status_after}"
        );
    }

    #[test]
    fn strip_apply_deletes_marker_only_line_and_truncates_trailing_comment() {
        let dir = init_repo();
        let repo = dir.path();

        std::fs::write(
            repo.join("a.rs"),
            "fn main() {}\n// #GG: standalone marker line\nlet x = 5; // #GG: trailing marker\n",
        )
        .unwrap();
        sh(repo, &["add", "."]);
        sh(repo, &["commit", "-q", "-m", "c2"]);

        let hits = strip_markers(repo, true);
        assert_eq!(hits.len(), 2);

        let after = std::fs::read_to_string(repo.join("a.rs")).unwrap();
        assert!(
            !after.contains("#GG"),
            "no marker text should survive --apply: {after}"
        );
        assert!(
            after.contains("let x = 5;"),
            "real code on a trailing-comment marker line must survive: {after}"
        );
        assert!(
            !after.contains("standalone marker line"),
            "a marker-only line must be deleted entirely, not left blank with stray text"
        );

        // NOTE: `git_out` trims the whole output, so the porcelain line's
        // leading index-status column (a space, meaning "not staged") is
        // stripped along with real whitespace — "M a.rs" here means the
        // worktree-status column is `M` (modified) and the index column is
        // untouched, i.e. never staged.
        let status = git_out(repo, &["status", "--porcelain"]).unwrap();
        assert_eq!(
            status, "M a.rs",
            "apply must rewrite the working tree only — no staging, no commit: {status}"
        );

        let hits2 = strip_markers(repo, true);
        assert!(
            hits2.is_empty(),
            "re-running strip after already stripping must find nothing left to strip"
        );
    }
}
