//! Preflight gate for `gng squad new` — classifies the target directory and
//! either proceeds, refuses with a one-line fix, or prompts to initialize it.
//!
//! Without this gate `gng squad new` goes straight to `git worktree add`, so a
//! directory that isn't a ready git repo produces a wall of per-agent git errors
//! and zero agents. See
//! `docs/superpowers/specs/2026-07-07-squad-preflight-design.md`.

use anyhow::{Result, anyhow, bail};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Classification of the directory a squad is about to start in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DirState {
    /// Git repo, at least one commit, clean working tree — ready to go.
    Ready,
    /// Not a git repo, and the directory is empty.
    NoGit,
    /// Git repo with zero commits.
    EmptyGit,
    /// Not a git repo, but the directory already contains files.
    FilesNoGit,
    /// Git repo with a dirty working tree (uncommitted changes).
    Dirty,
    /// Bare git repo — no working tree.
    Bare,
    /// Path is inside a `.conductor/worktrees/*` — already a squad worktree.
    NestedConductor,
}

/// Options controlling preflight behavior.
#[derive(Clone, Debug, Default)]
pub struct PreflightOpts {
    /// `-y` / non-interactive: auto-accept mutating prompts.
    pub assume_yes: bool,
    /// `--base <ref>`: override the base ref agents branch from.
    pub base: Option<String>,
}

/// Result of a successful preflight — the resolved base agents will branch from.
#[derive(Clone, Debug)]
pub struct Preflight {
    pub base_branch: String,
    pub base_sha: String,
    pub warnings: Vec<String>,
}

/// Run a git command in `repo`, returning trimmed stdout on success.
fn git(repo: &Path, args: &[&str]) -> Option<String> {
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

/// True when a git command in `repo` exits 0.
fn git_ok(repo: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Run a git command, erroring (with stderr) on non-zero exit.
fn run_git(repo: &Path, args: &[&str]) -> Result<()> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Commit in `repo`, supplying a fallback identity only when none is configured
/// (a fresh machine may have no `user.email`, which would abort the commit).
fn git_commit(repo: &Path, extra: &[&str]) -> Result<()> {
    let has_ident = git(repo, &["config", "user.email"])
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let mut args: Vec<&str> = Vec::new();
    if !has_ident {
        args.extend_from_slice(&["-c", "user.name=squad", "-c", "user.email=squad@localhost"]);
    }
    args.push("commit");
    args.extend_from_slice(extra);
    run_git(repo, &args)
}

/// Count of entries directly in `repo` (files + dirs, including hidden).
fn dir_entries(repo: &Path) -> usize {
    std::fs::read_dir(repo)
        .map(|rd| rd.flatten().count())
        .unwrap_or(0)
}

/// True if any component pair of `p` is `.conductor/worktrees`.
fn inside_conductor_worktree(p: &Path) -> bool {
    let comps: Vec<_> = p.components().collect();
    comps
        .windows(2)
        .any(|w| w[0].as_os_str() == ".conductor" && w[1].as_os_str() == "worktrees")
}

/// Classify the directory `repo` for squad startup.
pub fn classify(repo: &Path) -> DirState {
    // Bare repo? (checked first — a bare repo has no working tree.)
    if git(repo, &["rev-parse", "--is-bare-repository"]).as_deref() == Some("true") {
        return DirState::Bare;
    }
    // Not a git working tree at all → distinguish empty vs. has-files.
    if git(repo, &["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true") {
        if dir_entries(repo) > 0 {
            return DirState::FilesNoGit;
        }
        return DirState::NoGit;
    }
    // Inside a `.conductor/worktrees/*`? (a squad worktree, not a top-level repo).
    let top = git(repo, &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.to_path_buf());
    if inside_conductor_worktree(&top) || inside_conductor_worktree(repo) {
        return DirState::NestedConductor;
    }
    // Any commits yet?
    if !git_ok(repo, &["rev-parse", "--verify", "HEAD"]) {
        return DirState::EmptyGit;
    }
    // Dirty working tree?
    match git(repo, &["status", "--porcelain"]) {
        Some(s) if !s.is_empty() => DirState::Dirty,
        _ => DirState::Ready,
    }
}

/// Ask a yes/no question (default yes). `-y`/assume_yes auto-accepts. A
/// non-interactive terminal without `-y` is treated as "no", and the manual
/// command is printed so the user can do it themselves.
fn confirm(prompt: &str, assume_yes: bool, manual_cmd: &str) -> Result<bool> {
    if assume_yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        println!("Not an interactive terminal — skipping. To do it yourself: {manual_cmd}");
        return Ok(false);
    }
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return Ok(false);
    }
    let a = line.trim().to_ascii_lowercase();
    Ok(a.is_empty() || a == "y" || a == "yes")
}

/// User's answer to the dirty-working-tree prompt.
enum DirtyChoice {
    Commit,
    Continue,
    Quit,
}

fn dirty_prompt(assume_yes: bool) -> DirtyChoice {
    // Default on `-y` or non-interactive: continue with the warning printed.
    if assume_yes || !std::io::stdin().is_terminal() {
        return DirtyChoice::Continue;
    }
    print!(
        "You have uncommitted changes — agents branch from the last commit and won't see \
         them. [c]ommit to base / continue [a]nyway / [q]uit: "
    );
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return DirtyChoice::Continue;
    }
    match line.trim().to_ascii_lowercase().as_str() {
        "c" | "commit" => DirtyChoice::Commit,
        "q" | "quit" => DirtyChoice::Quit,
        _ => DirtyChoice::Continue,
    }
}

/// Resolve the base ref (explicit `--base`, else current branch/HEAD) into a
/// `(branch_label, sha)` pair.
fn resolve_base(repo: &Path, base: Option<&str>) -> Result<(String, String)> {
    let base_ref = match base {
        Some(b) if !b.trim().is_empty() => b.trim().to_string(),
        _ => {
            git(repo, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_else(|| "HEAD".to_string())
        }
    };
    let sha = git(repo, &["rev-parse", &base_ref])
        .ok_or_else(|| anyhow!("could not resolve base ref '{base_ref}' — does it exist?"))?;
    Ok((base_ref, sha))
}

/// Best-effort low-disk warning: if free space < 2× the repo size, warn before
/// creating N worktrees. Silently skipped if `du`/`df` are unavailable.
fn disk_space_warning(repo: &Path) -> Option<String> {
    let repo_kb = du_kb(repo)?;
    let avail_kb = df_avail_kb(repo)?;
    if repo_kb > 0 && avail_kb < repo_kb.saturating_mul(2) {
        return Some(format!(
            "low disk space (~{} MB free vs ~{} MB repo) — creating several worktrees may fill the disk.",
            avail_kb / 1024,
            repo_kb / 1024
        ));
    }
    None
}

fn du_kb(p: &Path) -> Option<u64> {
    let out = Command::new("du").arg("-sk").arg(p).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn df_avail_kb(p: &Path) -> Option<u64> {
    let out = Command::new("df").arg("-Pk").arg(p).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()
}

/// Bounded scan for any recognizable source file (proxy for "has indexed code").
fn has_source_files(repo: &Path) -> bool {
    const EXTS: &[&str] = &[
        "rs", "ts", "tsx", "js", "jsx", "py", "go", "java", "rb", "c", "h", "cpp", "hpp", "cs",
        "php", "swift", "kt", "scala", "sh", "sql",
    ];
    fn skip(name: &std::ffi::OsStr) -> bool {
        matches!(
            name.to_str(),
            Some(".git")
                | Some(".conductor")
                | Some("node_modules")
                | Some("target")
                | Some("dist")
                | Some(".gng")
        )
    }
    // BFS with a shallow depth cap to keep this cheap.
    let mut queue: Vec<(PathBuf, u32)> = vec![(repo.to_path_buf(), 0)];
    while let Some((dir, depth)) = queue.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for ent in rd.flatten() {
            let path = ent.path();
            let name = ent.file_name();
            if skip(&name) {
                continue;
            }
            if path.is_dir() {
                if depth < 4 {
                    queue.push((path, depth + 1));
                }
            } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                if EXTS.contains(&ext) {
                    return true;
                }
            }
        }
    }
    false
}

/// Run the preflight gate: classify the directory, prompt/fix as needed, and
/// return the resolved base agents will branch from. Bails on unrecoverable
/// states (bare repo, nested worktree, declined init).
pub fn preflight(repo: &Path, opts: &PreflightOpts) -> Result<Preflight> {
    let mut warnings: Vec<String> = Vec::new();

    match classify(repo) {
        DirState::Bare => {
            bail!(
                "this is a bare git repo — squad needs a working tree. Run it in a normal checkout."
            );
        }
        DirState::NestedConductor => {
            bail!(
                "already inside a squad worktree (.conductor/worktrees/…) — run `gng squad` from the top-level repo."
            );
        }
        DirState::NoGit => {
            let manual = "git init && git commit --allow-empty -m \"squad: init\"";
            if confirm(
                "Not a git repo. Initialize one here and start the squad? [Y/n] ",
                opts.assume_yes,
                manual,
            )? {
                run_git(repo, &["init"])?;
                git_commit(repo, &["--allow-empty", "-m", "squad: init"])?;
            } else {
                bail!("aborted — not a git repo. Initialize it yourself: {manual}");
            }
        }
        DirState::FilesNoGit => {
            let n = dir_entries(repo);
            let manual = "git init && git add -A && git commit -m \"squad: baseline\"";
            if confirm(
                &format!(
                    "This folder has {n} file(s) but isn't a git repo. Initialize and commit them as the baseline? [Y/n] "
                ),
                opts.assume_yes,
                manual,
            )? {
                run_git(repo, &["init"])?;
                run_git(repo, &["add", "-A"])?;
                git_commit(repo, &["-m", "squad: baseline"])?;
            } else {
                bail!("aborted — not a git repo. Initialize it yourself: {manual}");
            }
        }
        DirState::EmptyGit => {
            let manual = "git add -A && git commit -m \"squad: init\"";
            if confirm(
                "Repo has no commits. Create an initial commit so agents can branch? [Y/n] ",
                opts.assume_yes,
                manual,
            )? {
                let _ = run_git(repo, &["add", "-A"]);
                let staged = git(repo, &["diff", "--cached", "--name-only"])
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                if staged {
                    git_commit(repo, &["-m", "squad: init"])?;
                } else {
                    git_commit(repo, &["--allow-empty", "-m", "squad: init"])?;
                }
            } else {
                bail!("aborted — repo has no commits. Create one yourself: {manual}");
            }
        }
        DirState::Dirty => match dirty_prompt(opts.assume_yes) {
            DirtyChoice::Commit => {
                run_git(repo, &["add", "-A"])?;
                git_commit(repo, &["-m", "squad: baseline"])?;
            }
            DirtyChoice::Continue => {
                warnings.push(
                    "uncommitted changes won't be visible to agents — they branch from the last commit."
                        .to_string(),
                );
            }
            DirtyChoice::Quit => {
                bail!("aborted — commit or stash your changes, then re-run.");
            }
        },
        DirState::Ready => {}
    }

    let (base_branch, base_sha) = resolve_base(repo, opts.base.as_deref())?;
    if base_branch == "HEAD" {
        warnings.push(format!(
            "basing agents on {} (detached HEAD)",
            &base_sha[..base_sha.len().min(12)]
        ));
    }

    if let Some(w) = disk_space_warning(repo) {
        warnings.push(w);
    }
    if !has_source_files(repo) {
        warnings.push(
            "this project has no indexed code yet, so the task breakdown is based only on your description."
                .to_string(),
        );
    }

    Ok(Preflight {
        base_branch,
        base_sha,
        warnings,
    })
}

/// Offer to clean up the stale worktrees of a dead squad. Returns `true` when a
/// cleanup was performed (caller should start fresh), `false` to resume.
pub fn prompt_cleanup_dead_squad(
    repo: &Path,
    worktrees: &[PathBuf],
    assume_yes: bool,
) -> Result<bool> {
    let n = worktrees.len();
    if !confirm(
        &format!("Found a dead squad with {n} stale worktree(s). Clean up and start fresh? [Y/n] "),
        assume_yes,
        "git worktree prune",
    )? {
        return Ok(false);
    }
    for wt in worktrees {
        let _ = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["worktree", "remove", "--force"])
            .arg(wt)
            .output();
        if wt.exists() {
            let _ = std::fs::remove_dir_all(wt);
        }
    }
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["worktree", "prune"])
        .output();
    let _ = std::fs::remove_file(repo.join(".conductor").join("swarm.json"));
    Ok(true)
}

/// True when both stdin and stdout are interactive terminals — required before
/// launching a tmux/zellij mux session (avoids an `ENOTTY` panic when headless).
pub fn stdio_is_tty() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Friendly message for a mux command invoked without an interactive terminal.
pub fn no_tty_notice() -> String {
    "This needs an interactive terminal. Run it in your terminal, or use \
     `gng squad new --no-launch` and open the desktop app."
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn init_repo(p: &Path) {
        let run = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(p)
                .args(args)
                .output()
                .unwrap();
        };
        run(&["init"]);
        run(&["config", "user.email", "t@t.test"]);
        run(&["config", "user.name", "tester"]);
    }

    fn commit_empty(p: &Path) {
        Command::new("git")
            .arg("-C")
            .arg(p)
            .args(["commit", "--allow-empty", "-m", "x"])
            .output()
            .unwrap();
    }

    #[test]
    fn classify_non_git_empty() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(classify(d.path()), DirState::NoGit);
    }

    #[test]
    fn classify_files_no_git() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "hi").unwrap();
        assert_eq!(classify(d.path()), DirState::FilesNoGit);
    }

    #[test]
    fn classify_empty_git() {
        let d = tempfile::tempdir().unwrap();
        init_repo(d.path());
        assert_eq!(classify(d.path()), DirState::EmptyGit);
    }

    #[test]
    fn classify_dirty() {
        let d = tempfile::tempdir().unwrap();
        init_repo(d.path());
        commit_empty(d.path());
        std::fs::write(d.path().join("a.txt"), "hi").unwrap();
        assert_eq!(classify(d.path()), DirState::Dirty);
    }

    #[test]
    fn classify_ready() {
        let d = tempfile::tempdir().unwrap();
        init_repo(d.path());
        commit_empty(d.path());
        assert_eq!(classify(d.path()), DirState::Ready);
    }

    #[test]
    fn classify_bare() {
        let d = tempfile::tempdir().unwrap();
        Command::new("git")
            .arg("-C")
            .arg(d.path())
            .args(["init", "--bare"])
            .output()
            .unwrap();
        assert_eq!(classify(d.path()), DirState::Bare);
    }

    #[test]
    fn preflight_assume_yes_inits_non_git() {
        let d = tempfile::tempdir().unwrap();
        let opts = PreflightOpts {
            assume_yes: true,
            base: None,
        };
        let pf = preflight(d.path(), &opts).expect("preflight should succeed");
        assert!(!pf.base_sha.is_empty());
        // Exactly one commit exists now.
        let out = Command::new("git")
            .arg("-C")
            .arg(d.path())
            .args(["rev-list", "--count", "HEAD"])
            .output()
            .unwrap();
        let count = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert_eq!(count, "1");
    }
}
