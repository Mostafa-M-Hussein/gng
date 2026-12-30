//! Automatic per-agent snapshots, so any state an agent passed through stays
//! reachable by SHA.
//!
//! The sandbox in [`super::sandbox`] stops an agent from damaging anything
//! *outside* its worktree. It does nothing about the agent wrecking its own
//! work, because a bind mount is a real mount. This is the other half: before
//! every tool call and at every stop, snapshot the worktree onto a shadow ref.
//!
//! Snapshots deliberately do **not** touch HEAD, the index, or the agent's
//! branch. They are built with a scratch index and `commit-tree`, then parked
//! on `refs/gng/checkpoints/<agent>`. The agent never sees them, its history
//! stays clean, and nothing it does can race with them.
//!
//! Each snapshot's first parent is the previous snapshot, so
//! `git log --first-parent` on the ref walks the recovery timeline and nothing
//! else. `--create-reflog` gives every update a timestamp for `squad
//! checkpoints`.

use anyhow::{Result, anyhow};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Minimum gap between snapshots of the same agent. PreToolUse fires on every
/// single tool call; without this a busy agent would snapshot dozens of times a
/// minute for no added recoverability.
const DEBOUNCE_SECS: u64 = 15;

/// Largest individually-ignored file worth keeping. Local config, dotenv files
/// and certs are small; past this it is almost certainly a build artifact.
const MAX_FILE_BYTES: u64 = 1 << 20;
/// Bounds on descending into an ignored *directory*. These exist to make
/// pointing this at node_modules cheap, not to be precise.
const MAX_DIR_FILES: usize = 64;
const MAX_DIR_BYTES: u64 = 2 << 20;
/// Ceiling on ignored data per snapshot, across everything.
const MAX_TOTAL_BYTES: u64 = 16 << 20;

/// Ignored-but-precious paths to fold into a snapshot alongside the tracked
/// tree, newest-first is irrelevant here — order follows git's own listing.
///
/// `git add -A` honours .gitignore, so an agent that destroys a gitignored
/// `.env` leaves nothing to recover from. That is the gap this closes.
///
/// Ignored *directories* are where the bulk lives, and git collapses each to a
/// single entry, so skipping them costs nothing. A directory is descended into
/// only when a bounded probe shows it is small. Individually-ignored files are
/// taken when they fit under the size cap.
///
/// Set `GNG_CHECKPOINT_IGNORED=off` to disable. Worth knowing before you leave
/// it on: this writes the contents of files you deliberately kept out of git
/// into the object database. Those objects live only in
/// `refs/gng/checkpoints/*`, which is outside the default push refspec, but
/// they do persist after the file itself is deleted.
fn ignored_candidates(worktree: &Path) -> Vec<String> {
    if std::env::var("GNG_CHECKPOINT_IGNORED")
        .map(|v| v.trim().eq_ignore_ascii_case("off"))
        .unwrap_or(false)
    {
        return Vec::new();
    }
    let Ok(raw) = git(
        worktree,
        &["status", "--porcelain", "--ignored=traditional", "-z"],
    ) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut budget = MAX_TOTAL_BYTES;
    for entry in raw.split('\0') {
        let Some(path) = entry.strip_prefix("!! ") else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let full = worktree.join(path);
        if path.ends_with('/') {
            collect_small_dir(&full, path, &mut out, &mut budget);
        } else if let Ok(md) = std::fs::symlink_metadata(&full) {
            if md.is_file() && md.len() <= MAX_FILE_BYTES && md.len() <= budget {
                budget -= md.len();
                out.push(path.to_string());
            }
        }
    }
    out
}

/// Walk an ignored directory only as far as it takes to decide it is small,
/// bailing the moment either limit is passed. Symlinks are never followed —
/// one pointing at `/` would otherwise turn this into a full disk walk.
fn collect_small_dir(dir: &Path, rel: &str, out: &mut Vec<String>, budget: &mut u64) {
    let mut found: Vec<String> = Vec::new();
    let mut total = 0u64;
    let mut stack = vec![(dir.to_path_buf(), rel.trim_end_matches('/').to_string())];
    while let Some((d, r)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            return;
        };
        for e in rd.flatten() {
            if found.len() >= MAX_DIR_FILES {
                return;
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let child = format!("{r}/{}", e.file_name().to_string_lossy());
            if ft.is_dir() {
                stack.push((e.path(), child));
            } else if ft.is_file() {
                let Ok(md) = e.metadata() else { continue };
                total += md.len();
                if total > MAX_DIR_BYTES || md.len() > MAX_FILE_BYTES {
                    return;
                }
                found.push(child);
            }
        }
    }
    if total > *budget {
        return;
    }
    *budget -= total;
    out.extend(found);
}

/// The shadow ref holding one agent's snapshot chain.
pub fn ref_name(agent: &str) -> String {
    format!("refs/gng/checkpoints/{}", sanitize(agent))
}

/// Ref components can't contain spaces, `~`, `^`, `:` or a leading dot.
fn sanitize(agent: &str) -> String {
    let s: String = agent
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() { "agent".to_string() } else { s }
}

fn git(worktree: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(worktree).args(args).output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim().to_string()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git_ok(worktree: &Path, args: &[&str]) -> Option<String> {
    git(worktree, args).ok().filter(|s| !s.is_empty())
}

/// Per-worktree git dir (not the shared common dir) — the right home for
/// scratch state that belongs to this agent alone.
fn git_dir(worktree: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(git(worktree, &["rev-parse", "--absolute-git-dir"])?))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// True when enough time has passed since this agent's last snapshot. Records
/// the new time as a side effect.
fn debounce_ok(git_dir: &Path, agent: &str) -> bool {
    let stamp = git_dir.join(format!("gng-ckpt-{}.stamp", sanitize(agent)));
    let now = now_secs();
    let last = std::fs::read_to_string(&stamp)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if now.saturating_sub(last) < DEBOUNCE_SECS {
        return false;
    }
    let _ = std::fs::write(&stamp, now.to_string());
    true
}

/// Snapshot `worktree` onto the agent's shadow ref.
///
/// Returns the new commit SHA, or `None` when nothing was written — debounced,
/// or the tree is byte-identical to the last snapshot. Both are normal.
pub fn snapshot(worktree: &Path, agent: &str, label: &str) -> Result<Option<String>> {
    let gd = git_dir(worktree)?;
    if !debounce_ok(&gd, agent) {
        return Ok(None);
    }

    // A scratch index: `git add -A` here stages the whole worktree without
    // disturbing the index the agent is actively using.
    let idx = gd.join(format!("gng-ckpt-{}.index", sanitize(agent)));
    let _ = std::fs::remove_file(&idx);
    let idx_env = idx.to_string_lossy().to_string();

    let run = |args: &[&str]| -> Result<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(worktree)
            .args(args)
            .env("GIT_INDEX_FILE", &idx_env)
            .output()?;
        if !out.status.success() {
            return Err(anyhow!(
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim().to_string()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };

    let staged = (|| -> Result<String> {
        run(&["add", "-A"])?;
        // ...then the gitignored files worth recovering, which -A skipped.
        let extra = ignored_candidates(worktree);
        for chunk in extra.chunks(64) {
            let mut args: Vec<&str> = vec!["add", "-f", "--"];
            args.extend(chunk.iter().map(|s| s.as_str()));
            run(&args)?;
        }
        run(&["write-tree"])
    })();
    let _ = std::fs::remove_file(&idx);
    let tree = staged?;

    let refname = ref_name(agent);
    let prev = git_ok(worktree, &["rev-parse", "--verify", "--quiet", &refname]);

    // Unchanged tree: the agent has done nothing to recover from.
    if let Some(p) = &prev {
        if git_ok(worktree, &["rev-parse", "--verify", "--quiet", &format!("{p}^{{tree}}")])
            .as_deref()
            == Some(tree.as_str())
        {
            return Ok(None);
        }
    }

    // First parent = previous snapshot, so --first-parent walks only the
    // recovery timeline. HEAD comes second to keep the real history reachable
    // (and to stop gc from treating the snapshot's base as unreferenced).
    let head = git_ok(worktree, &["rev-parse", "--verify", "--quiet", "HEAD"]);
    let mut args: Vec<String> = vec!["commit-tree".into(), tree.clone()];
    for p in prev.iter().chain(head.iter()) {
        args.push("-p".into());
        args.push(p.clone());
    }
    args.push("-m".into());
    args.push(format!("gng checkpoint [{agent}] {label}"));

    let argv: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    // Snapshots are machine-made; stamping them with the user's identity would
    // misattribute them in any log that mixes them with real commits.
    let out = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(&argv)
        .env("GIT_AUTHOR_NAME", "gng squad")
        .env("GIT_AUTHOR_EMAIL", "squad@ganglia.local")
        .env("GIT_COMMITTER_NAME", "gng squad")
        .env("GIT_COMMITTER_EMAIL", "squad@ganglia.local")
        .output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "git commit-tree: {}",
            String::from_utf8_lossy(&out.stderr).trim().to_string()
        ));
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();

    git(
        worktree,
        &["update-ref", "--create-reflog", "-m", label, &refname, &sha],
    )?;
    Ok(Some(sha))
}

/// One entry in an agent's recovery timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub sha: String,
    pub when: String,
    pub label: String,
}

/// Most recent snapshots first.
pub fn list(worktree: &Path, agent: &str, limit: usize) -> Result<Vec<Entry>> {
    let refname = ref_name(agent);
    if git_ok(worktree, &["rev-parse", "--verify", "--quiet", &refname]).is_none() {
        return Ok(Vec::new());
    }
    let raw = git(
        worktree,
        &[
            "reflog",
            "show",
            "--date=iso",
            "--format=%H%x09%cd%x09%gs",
            &format!("-n{limit}"),
            &refname,
        ],
    )?;
    Ok(raw.lines().filter_map(parse_entry).collect())
}

fn parse_entry(line: &str) -> Option<Entry> {
    let mut f = line.splitn(3, '\t');
    let sha = f.next()?.trim();
    if sha.is_empty() {
        return None;
    }
    Some(Entry {
        sha: sha.to_string(),
        when: f.next().unwrap_or("").trim().to_string(),
        label: f.next().unwrap_or("").trim().to_string(),
    })
}

/// Check out a snapshot into a fresh worktree.
///
/// Never restores in place: an agent may still be running in the original, and
/// clobbering live files to recover from clobbered files is not recovery.
pub fn restore(worktree: &Path, sha: &str, into: &Path) -> Result<PathBuf> {
    if into.exists() {
        return Err(anyhow!("{} already exists — pick another path", into.display()));
    }
    let full = git(worktree, &["rev-parse", "--verify", &format!("{sha}^{{commit}}")])
        .map_err(|_| anyhow!("no such checkpoint: {sha}"))?;
    git(
        worktree,
        &["worktree", "add", "--detach", &into.to_string_lossy(), &full],
    )?;
    Ok(into.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) {
        let o = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@e")
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    struct Repo(PathBuf);
    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn repo(tag: &str) -> Repo {
        let root = std::env::temp_dir().join(format!("gng-ckpt-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        sh(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "one").unwrap();
        sh(&root, &["add", "-A"]);
        sh(&root, &["commit", "-qm", "seed"]);
        Repo(root)
    }

    /// Kill the debounce stamp so a test can snapshot twice in a row.
    fn undebounce(wt: &Path, agent: &str) {
        let gd = git_dir(wt).unwrap();
        let _ = std::fs::remove_file(gd.join(format!("gng-ckpt-{}.stamp", sanitize(agent))));
    }

    #[test]
    fn sanitize_makes_ref_safe_names() {
        assert_eq!(sanitize("fix auth"), "fix-auth");
        assert_eq!(sanitize("a~b^c:d"), "a-b-c-d");
        assert_eq!(sanitize("--"), "agent");
        assert_eq!(sanitize(""), "agent");
    }

    #[test]
    fn parse_entry_reads_tab_separated_reflog() {
        let e = parse_entry("abc123\t2026-09-10 12:00:00 +0000\tpretooluse").unwrap();
        assert_eq!(e.sha, "abc123");
        assert_eq!(e.label, "pretooluse");
        assert!(parse_entry("").is_none());
    }

    #[test]
    fn snapshot_captures_uncommitted_work_without_touching_head_or_branch() {
        let r = repo("basic");
        let wt = r.0.as_path();
        let head_before = git(wt, &["rev-parse", "HEAD"]).unwrap();

        std::fs::write(wt.join("a.txt"), "two").unwrap();
        std::fs::write(wt.join("untracked.txt"), "new").unwrap();
        // Baseline is the dirty state: snapshotting must leave it untouched,
        // including leaving the new file unstaged.
        let status_before = git(wt, &["status", "--porcelain"]).unwrap();
        assert!(status_before.contains("?? untracked.txt"), "{status_before}");

        let sha = snapshot(wt, "agent-a", "pretooluse").unwrap().expect("snapshot");

        // HEAD, branch and working tree are all exactly as the agent left them.
        assert_eq!(git(wt, &["rev-parse", "HEAD"]).unwrap(), head_before);
        assert_eq!(git(wt, &["status", "--porcelain"]).unwrap(), status_before);
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "two");

        // ...but the dirty state is recoverable from the snapshot.
        let blob = git(wt, &["show", &format!("{sha}:a.txt")]).unwrap();
        assert_eq!(blob, "two");
        assert_eq!(git(wt, &["show", &format!("{sha}:untracked.txt")]).unwrap(), "new");
    }

    #[test]
    fn snapshot_is_debounced_then_skips_an_unchanged_tree() {
        let r = repo("dedup");
        let wt = r.0.as_path();
        std::fs::write(wt.join("a.txt"), "two").unwrap();

        assert!(snapshot(wt, "ag", "first").unwrap().is_some());
        // Immediately again: debounced.
        assert!(snapshot(wt, "ag", "second").unwrap().is_none());
        // Debounce cleared but tree unchanged: still nothing to record.
        undebounce(wt, "ag");
        assert!(snapshot(wt, "ag", "third").unwrap().is_none());
        // Real change gets recorded.
        undebounce(wt, "ag");
        std::fs::write(wt.join("a.txt"), "three").unwrap();
        assert!(snapshot(wt, "ag", "fourth").unwrap().is_some());
    }

    #[test]
    fn snapshots_chain_so_first_parent_walks_the_timeline() {
        let r = repo("chain");
        let wt = r.0.as_path();
        for (i, body) in ["v1", "v2", "v3"].iter().enumerate() {
            undebounce(wt, "ag");
            std::fs::write(wt.join("a.txt"), body).unwrap();
            snapshot(wt, "ag", &format!("step{i}")).unwrap().expect("snapshot");
        }
        let chain = git(
            wt,
            &["log", "--first-parent", "--format=%s", &ref_name("ag")],
        )
        .unwrap();
        let subjects: Vec<&str> = chain.lines().collect();
        assert_eq!(subjects.len(), 4, "3 checkpoints + the seed commit: {subjects:?}");
        assert!(subjects[0].contains("step2"));
        assert!(subjects[2].contains("step0"));

        let entries = list(wt, "ag", 10).unwrap();
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert_eq!(entries[0].label, "step2");
        assert!(!entries[0].when.is_empty());
    }

    #[test]
    fn restore_rebuilds_the_snapshot_in_a_new_worktree_and_refuses_to_clobber() {
        let r = repo("restore");
        let wt = r.0.as_path();
        std::fs::write(wt.join("a.txt"), "precious").unwrap();
        let sha = snapshot(wt, "ag", "before-disaster").unwrap().unwrap();

        // The agent then destroys its work.
        std::fs::write(wt.join("a.txt"), "").unwrap();

        let dest = wt.parent().unwrap().join(format!("recovered-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dest);
        restore(wt, &sha, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("a.txt")).unwrap(), "precious");
        // Original left alone — restore is additive.
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "");

        assert!(restore(wt, &sha, &dest).is_err(), "must refuse an existing path");
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn list_is_empty_for_an_agent_that_never_ran() {
        let r = repo("empty");
        assert!(list(r.0.as_path(), "nobody", 10).unwrap().is_empty());
    }

    /// The whole point of capturing ignored files: `.env` is the file an agent
    /// is most likely to trash and the one `git add -A` guarantees not to save.
    #[test]
    fn gitignored_dotenv_is_captured_and_recoverable() {
        let r = repo("dotenv");
        let wt = r.0.as_path();
        std::fs::write(wt.join(".gitignore"), ".env\nnode_modules/\n").unwrap();
        std::fs::write(wt.join(".env"), "API_KEY=precious").unwrap();

        let sha = snapshot(wt, "ag", "pretooluse").unwrap().expect("snapshot");
        assert_eq!(git(wt, &["show", &format!("{sha}:.env")]).unwrap(), "API_KEY=precious");

        // Capturing it must not un-ignore it: the agent's own git state is
        // unchanged, so `.env` is still invisible to normal status.
        let status = git(wt, &["status", "--porcelain"]).unwrap();
        assert!(!status.contains(".env"), "{status}");
    }

    #[test]
    fn bulky_ignored_directories_are_skipped() {
        let r = repo("bulk");
        let wt = r.0.as_path();
        std::fs::write(wt.join(".gitignore"), "node_modules/\n").unwrap();
        let nm = wt.join("node_modules");
        std::fs::create_dir_all(nm.join("pkg")).unwrap();
        for i in 0..(MAX_DIR_FILES + 40) {
            std::fs::write(nm.join("pkg").join(format!("f{i}.js")), "x").unwrap();
        }
        let picked = ignored_candidates(wt);
        assert!(
            !picked.iter().any(|p| p.starts_with("node_modules")),
            "node_modules must not be snapshotted: {picked:?}"
        );
    }

    #[test]
    fn small_ignored_directories_are_kept() {
        let r = repo("smalldir");
        let wt = r.0.as_path();
        std::fs::write(wt.join(".gitignore"), ".secrets/\n").unwrap();
        std::fs::create_dir_all(wt.join(".secrets")).unwrap();
        std::fs::write(wt.join(".secrets").join("key.pem"), "KEYMATERIAL").unwrap();

        let sha = snapshot(wt, "ag", "x").unwrap().expect("snapshot");
        assert_eq!(
            git(wt, &["show", &format!("{sha}:.secrets/key.pem")]).unwrap(),
            "KEYMATERIAL"
        );
    }

    #[test]
    fn oversized_ignored_files_are_skipped() {
        let r = repo("big");
        let wt = r.0.as_path();
        std::fs::write(wt.join(".gitignore"), "big.bin\nsmall.cfg\n").unwrap();
        std::fs::write(wt.join("big.bin"), vec![0u8; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        std::fs::write(wt.join("small.cfg"), "keep=1").unwrap();

        let picked = ignored_candidates(wt);
        assert!(picked.contains(&"small.cfg".to_string()), "{picked:?}");
        assert!(!picked.contains(&"big.bin".to_string()), "{picked:?}");
    }

    #[test]
    fn a_symlink_out_of_the_worktree_is_never_followed() {
        let r = repo("symlink");
        let wt = r.0.as_path();
        std::fs::write(wt.join(".gitignore"), "escape/\n").unwrap();
        std::fs::create_dir_all(wt.join("escape")).unwrap();
        std::os::unix::fs::symlink("/", wt.join("escape").join("root")).unwrap();
        std::fs::write(wt.join("escape").join("ok.txt"), "fine").unwrap();

        // Terminates, and brings back only the real file.
        let picked = ignored_candidates(wt);
        assert!(picked.contains(&"escape/ok.txt".to_string()), "{picked:?}");
        assert!(!picked.iter().any(|p| p.contains("root/")), "{picked:?}");
    }
}
