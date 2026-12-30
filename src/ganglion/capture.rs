//! `gg save` — capture the current feature as a Ganglion descriptor.

use super::{Ganglion, State, read_all, slug_name, timeline, write_descriptor};
use crate::llm::TextProvider;
use anyhow::{Result, anyhow};
use std::path::Path;
use std::process::Command;

fn git(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(repo);
    c
}

fn git_out(repo: &Path, args: &[&str]) -> Result<String> {
    let o = git(repo).args(args).output()?;
    if !o.status.success() {
        return Err(anyhow!("git {:?} failed", args));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Parse `git diff --name-only` output into a file list.
pub fn parse_name_only(out: &str) -> Vec<String> {
    out.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

pub fn changed_files(repo: &Path, base: &str, head: &str) -> Vec<String> {
    git_out(repo, &["diff", "--name-only", &format!("{base}..{head}")])
        .map(|s| parse_name_only(&s))
        .unwrap_or_default()
}

/// Ask the LLM for a NAME + SUMMARY of the diff; fall back to a generic name/summary
/// on any error or unparseable reply. Never returns empty strings.
pub fn summarize(provider: &dyn TextProvider, diff_stat: &str) -> (String, String) {
    let system = "You name a code change. Reply exactly:\nNAME: <=5 word feature name\nSUMMARY: one sentence.";
    let user = format!("Diff summary:\n{diff_stat}\n\nName and summarize this feature.");
    let (mut name, mut summary) = (String::new(), String::new());
    if let Ok(resp) = provider.generate(system, &user, 200) {
        for line in resp.lines() {
            let l = line.trim();
            if let Some(v) = l.strip_prefix("NAME:").or_else(|| l.strip_prefix("name:")) {
                name = v.trim().to_string();
            } else if let Some(v) = l
                .strip_prefix("SUMMARY:")
                .or_else(|| l.strip_prefix("summary:"))
            {
                summary = v.trim().to_string();
            }
        }
    }
    if name.is_empty() {
        name = "feature".to_string();
    }
    if summary.is_empty() {
        summary = format!("Captured feature ({diff_stat}).");
    }
    (name, summary)
}

fn short_hash(s: &str) -> String {
    let mut h: u64 = 1469598103934665603;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    format!("{h:016x}")[..8].to_string()
}

/// Symbol ids defined in the given files, from the code graph. Async (opens the store).
async fn symbols_for_files(repo: &Path, files: &[String]) -> Result<Vec<String>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let store = crate::ganglion::ops::open_store(repo).await?;
    let s = crate::ganglion::ops::cozo_of(&store)?;
    let mut out = Vec::new();
    for f in files {
        out.extend(crate::ganglion::ops::symbol_ids_in_file(s, f));
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Capture the current branch's feature. `now` is an injected ISO-8601 timestamp.
pub async fn capture(
    repo: &Path,
    name: Option<String>,
    summary: Option<String>,
    provider: &dyn TextProvider,
    now: &str,
    include_files: Vec<String>,
    exclude_symbols: Vec<String>,
    intent: Option<String>,
    notes: Option<String>,
) -> Result<Ganglion> {
    let existing = timeline(read_all(repo)?);
    let parent = existing.first().map(|g| g.id.clone());
    let head_ref = git_out(repo, &["rev-parse", "HEAD"])?;
    let base_ref = match existing.first() {
        Some(prev) if !prev.head_ref.is_empty() => prev.head_ref.clone(),
        _ => {
            let def = crate::conductor::default_base_branch(repo);
            git_out(repo, &["merge-base", &def, "HEAD"]).unwrap_or_else(|_| head_ref.clone())
        }
    };
    let files = changed_files(repo, &base_ref, &head_ref);
    let files = if include_files.is_empty() {
        files
    } else {
        let inc_set: std::collections::HashSet<&str> =
            include_files.iter().map(|s| s.as_str()).collect();
        files
            .into_iter()
            .filter(|f| inc_set.contains(f.as_str()))
            .collect()
    };
    let diff_stat = git_out(
        repo,
        &["diff", "--stat", &format!("{base_ref}..{head_ref}")],
    )
    .unwrap_or_else(|_| format!("{} file(s)", files.len()));
    let (name, summary) = if name.is_some() && summary.is_some() {
        (name.unwrap(), summary.unwrap())
    } else {
        let (auto_name, auto_summary) = summarize(provider, &diff_stat);
        (name.unwrap_or(auto_name), summary.unwrap_or(auto_summary))
    };
    let slug = slug_name(&name);
    let id = format!("gg_{}", &short_hash(&format!("{slug}{head_ref}")));
    let branch = format!("ganglion/{slug}");
    let _ = git(repo)
        .args(["branch", "-f", &branch, &head_ref])
        .status();
    let symbols = symbols_for_files(repo, &files).await.unwrap_or_default();
    let symbols = apply_symbol_exclude(&symbols, &exclude_symbols);
    let g = Ganglion {
        id,
        name,
        summary,
        created_at: now.to_string(),
        base_ref,
        branch,
        head_ref,
        symbols,
        parent,
        intent,
        include_files,
        exclude_symbols,
        notes,
        state: State::Present,
    };
    write_descriptor(repo, &g)?;

    // Best-effort breadcrumb into code_memory's local store (D4): never fails
    // or slows down capture. The book itself lives only in `notes`, which is
    // portable; this is just a discoverability pointer back to it.
    let _ = write_breadcrumb(repo, &g);

    Ok(g)
}

/// Register a small, capped pointer digest for a captured book into
/// code_memory's local JSONL store so a general `code_memory recall` sweep
/// can surface it. Best-effort: any failure (no HOME, IO error, non-book
/// notes) is swallowed by the caller via `let _ =`; this never fails or
/// slows down `capture` itself.
fn write_breadcrumb(repo: &Path, g: &Ganglion) -> Result<()> {
    let notes = g.notes.as_deref().unwrap_or("");
    if notes.trim().is_empty() {
        return Ok(());
    }
    let book = super::book::parse(notes);
    if book.preface.is_empty() && book.chapters.is_empty() {
        return Ok(());
    }

    let mut digest = format!("{}: {}", g.name, book.preface);
    for c in &book.chapters {
        let headline = c.text.lines().next().unwrap_or("").trim();
        digest.push('\n');
        digest.push_str(headline);
    }
    digest.push_str(&format!("\nFull book: gng gg show {}", g.name));
    const DIGEST_CAP_BYTES: usize = 2048;
    let digest = cap_bytes(&digest, DIGEST_CAP_BYTES);

    let project_name = repo
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "default".to_string());

    let entry = crate::local_memory::LocalMemoryEntry {
        id: crate::local_memory::new_id(),
        text: digest,
        tags: vec!["ganglion-book".to_string(), slug_name(&g.name)],
        created_at: super::now_iso(),
        project: project_name.clone(),
        embedding: vec![],
        embedding_model: String::new(),
        category: "project".to_string(),
        status: String::new(),
    };
    crate::local_memory::append(&project_name, &entry)
}

/// Truncate `s` to at most `max_bytes` bytes, backing off to the nearest
/// char boundary so it never panics on multi-byte UTF-8.
fn cap_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Remove symbols whose leaf name (stripped of file/type prefix) appears in `excludes`.
/// Pure function — no graph access. Unknown exclude names are silently ignored.
pub fn apply_symbol_exclude(symbols: &[String], excludes: &[String]) -> Vec<String> {
    if excludes.is_empty() {
        return symbols.to_vec();
    }
    let excl_set: std::collections::HashSet<&str> = excludes.iter().map(|s| s.as_str()).collect();
    symbols
        .iter()
        .filter(|id| {
            !excl_set.contains(crate::ganglion::ops::symbol_leaf_name(id.as_str()).as_str())
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_symbol_exclude_removes_matching_leaf_names() {
        let symbols = vec![
            "src/auth.rs_function_login".to_string(),
            "src/auth.rs_function_validate_email".to_string(),
            "src/tokens.rs_struct_TokenStore".to_string(),
        ];
        let result = apply_symbol_exclude(&symbols, &["validate_email".to_string()]);
        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|s| !s.contains("validate_email")));
    }

    #[test]
    fn apply_symbol_exclude_unknown_name_is_noop() {
        let symbols = vec!["src/auth.rs_function_login".to_string()];
        let result = apply_symbol_exclude(&symbols, &["nonexistent".to_string()]);
        assert_eq!(result, symbols);
    }

    #[test]
    fn apply_symbol_exclude_empty_excludes_is_noop() {
        let symbols = vec!["src/auth.rs_function_login".to_string()];
        let result = apply_symbol_exclude(&symbols, &[]);
        assert_eq!(result, symbols);
    }

    #[test]
    fn parse_changed_files_from_git_output() {
        let out = "src/a.rs\nsrc/b.rs\n\n";
        let files = parse_name_only(out);
        assert_eq!(files, vec!["src/a.rs".to_string(), "src/b.rs".to_string()]);
    }

    #[test]
    fn summarize_uses_provider_then_falls_back() {
        let p = crate::llm::mock::MockTextProvider::new(
            "NAME: dark mode\nSUMMARY: adds a theme toggle",
        );
        let (name, summary) = summarize(&p, "3 files changed");
        assert_eq!(name, "dark mode");
        assert!(summary.contains("theme toggle"));

        let down = crate::llm::mock::MockTextProvider::failing("no llm");
        let (name2, summary2) = summarize(&down, "3 files changed");
        assert!(!name2.is_empty());
        assert!(!summary2.is_empty());
    }

    fn sh(repo: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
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
        std::fs::write(p.join("a.txt"), "1").unwrap();
        sh(p, &["add", "."]);
        sh(p, &["commit", "-q", "-m", "c1"]);
        dir
    }

    /// Bundles the shared HOME mutex guard together with a HOME-restoring
    /// guard. Field order matters: `_home` drops first (restoring HOME),
    /// then `_lock` drops (releasing the mutex) — so the next test to
    /// acquire the lock always sees a correctly-restored HOME.
    #[allow(dead_code)]
    struct HomeTestGuard(
        crate::local_memory::HomeGuard,
        std::sync::MutexGuard<'static, ()>,
    );

    fn fresh_home() -> (HomeTestGuard, tempfile::TempDir) {
        let guard = crate::local_memory::home_lock();
        let home_guard = crate::local_memory::guard_home();
        let dir = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        (HomeTestGuard(home_guard, guard), dir)
    }

    fn book_notes(name: &str, preface: &str, chapters: &[(&str, &str, &str)]) -> String {
        let chs: Vec<crate::ganglion::book::Chapter> = chapters
            .iter()
            .map(|(ts, sha, text)| crate::ganglion::book::Chapter {
                ts: ts.to_string(),
                head_ref: sha.to_string(),
                text: text.to_string(),
                tags: vec![],
                sub: None,
            })
            .collect();
        crate::ganglion::book::assemble(
            &chs,
            preface,
            &crate::ganglion::book::BookMeta {
                name: name.to_string(),
            },
        )
    }

    #[tokio::test]
    async fn breadcrumb_registers_capped_digest_tagged_and_pointing_at_show() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_lock, _home) = fresh_home();
        let dir = init_repo();
        let repo = dir.path();
        let notes = book_notes(
            "feat-a",
            "Why we did this.",
            &[
                (
                    "2026-07-02T10:00:00Z",
                    "aaa1111",
                    "First decision line.
more body",
                ),
                (
                    "2026-07-02T11:00:00Z",
                    "aaa2222",
                    "Second decision line.
more body",
                ),
            ],
        );

        let p = crate::llm::mock::MockTextProvider::new(
            "NAME: x
SUMMARY: y",
        );
        let g = capture(
            repo,
            Some("feat-a".to_string()),
            Some("adds feat-a".to_string()),
            &p,
            "2026-07-02T12:00:00Z",
            vec![],
            vec![],
            None,
            Some(notes),
        )
        .await
        .unwrap();

        let project_name = repo
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "default".to_string());
        let entries = crate::local_memory::load_all(&project_name).unwrap();
        assert_eq!(entries.len(), 1, "exactly one breadcrumb entry expected");
        let e = &entries[0];
        assert!(e.tags.contains(&"ganglion-book".to_string()));
        assert!(e.tags.contains(&crate::ganglion::slug_name(&g.name)));
        assert_eq!(e.category, "project");
        assert!(e.text.len() <= 2048, "digest must stay within the cap");
        assert!(
            e.text
                .ends_with(&format!("Full book: gng gg show {}", g.name)),
            "digest must end with the gg show pointer, got: {}",
            e.text
        );
        assert!(e.text.contains("First decision line."));
    }

    #[tokio::test]
    async fn breadcrumb_failure_is_swallowed_capture_still_ok() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let guard = crate::local_memory::home_lock();
        let _home_guard = crate::local_memory::guard_home();
        // Point HOME at a regular file so `create_dir_all(HOME/.gng/memory)`
        // fails with ENOTDIR -- simulates local_memory::append failing.
        let holder = tempfile::tempdir().unwrap();
        let fake_home = holder.path().join("not_a_dir");
        std::fs::write(&fake_home, "x").unwrap();
        unsafe {
            std::env::set_var("HOME", &fake_home);
        }

        let dir = init_repo();
        let repo = dir.path();
        let notes = book_notes(
            "feat-b",
            "preface",
            &[("2026-07-02T10:00:00Z", "aaa1111", "a decision")],
        );
        let p = crate::llm::mock::MockTextProvider::new(
            "NAME: x
SUMMARY: y",
        );
        let result = capture(
            repo,
            Some("feat-b".to_string()),
            Some("adds feat-b".to_string()),
            &p,
            "2026-07-02T12:00:00Z",
            vec![],
            vec![],
            None,
            Some(notes),
        )
        .await;

        assert!(
            result.is_ok(),
            "capture must still succeed even if the breadcrumb write fails"
        );
        let g = result.unwrap();
        assert!(
            repo.join(".ganglion")
                .join(format!("{}.json", g.id))
                .exists(),
            "descriptor must still be written"
        );
        drop(guard);
    }
}
