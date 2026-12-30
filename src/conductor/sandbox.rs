//! Optional bubblewrap jail for squad agents.
//!
//! Off unless `GNG_SANDBOX=1`. When on, each agent's command is wrapped in
//! `bwrap` so the agent sees only its own worktree — not its siblings', not
//! `$HOME`, not the rest of the disk.
//!
//! What this buys and what it does not, stated plainly, because the difference
//! matters when you decide how much to trust `GNG_AGENT_YOLO`:
//!
//! * Blocked: reading `~/.ssh` / `~/.aws`, wandering into another agent's
//!   worktree, `rm -rf` anywhere outside the binds.
//! * NOT blocked: the network. Agents call the model API, so `--unshare-net`
//!   is off by default and the repo can still leave the box. Set
//!   `GNG_SANDBOX_NET=off` for offline agents that don't need the API.
//! * NOT blocked: destroying its own worktree. A bind mount is a real mount;
//!   writes land on real disk. This is a wall, not an undo button — pair it
//!   with `squad checkpoints` for that.
//!
//! Residual surface worth knowing: the shared `.git` common dir is bound
//! read-write, because a linked worktree cannot commit without writing objects
//! and refs there. So agents are isolated from each other's *files* but still
//! share ref storage. Ref damage is recoverable from the reflog; file damage
//! would not have been.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// Truthy values accepted for the on/off env knobs.
fn truthy(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

fn env_truthy(key: &str) -> bool {
    std::env::var(key).map(|v| truthy(&v)).unwrap_or(false)
}

/// Has the operator asked for sandboxing?
pub fn requested() -> bool {
    env_truthy("GNG_SANDBOX")
}

/// Probe whether `bwrap` actually works here. Cheap to call repeatedly; the
/// real probe runs once.
///
/// Returns `None` when usable, or `Some(reason)` explaining why not. Reasons
/// are phrased for a human reading a terminal warning.
pub fn unavailable_reason() -> Option<&'static str> {
    static PROBE: OnceLock<Option<String>> = OnceLock::new();
    PROBE
        .get_or_init(|| {
            if !cfg!(target_os = "linux") {
                return Some("bubblewrap is Linux-only".to_string());
            }
            if !bin_exists("bwrap") {
                return Some("bwrap not found on PATH (apt install bubblewrap)".to_string());
            }
            // Unprivileged user namespaces are disabled in some distros and in
            // Docker without the right seccomp profile. Only a real run tells.
            let probe = Command::new("bwrap")
                .args(["--ro-bind", "/", "/", "--dev", "/dev", "true"])
                .output();
            match probe {
                Ok(o) if o.status.success() => None,
                Ok(o) => {
                    let err = String::from_utf8_lossy(&o.stderr);
                    let first = err.lines().next().unwrap_or("unknown error").trim();
                    Some(format!("bwrap cannot create a namespace here: {first}"))
                }
                Err(e) => Some(format!("bwrap failed to start: {e}")),
            }
        })
        .as_deref()
}

/// Sandboxing requested *and* usable. Warns once on the requested-but-broken
/// path so a silent fallback never masquerades as protection.
pub fn active() -> bool {
    if !requested() {
        return false;
    }
    match unavailable_reason() {
        None => true,
        Some(why) => {
            static WARNED: OnceLock<()> = OnceLock::new();
            if WARNED.set(()).is_ok() {
                eprintln!("  ! GNG_SANDBOX=1 ignored — {why}");
                eprintln!("    agents will run unsandboxed.");
            }
            false
        }
    }
}

fn bin_exists(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

/// Absolute path to the shared git dir backing this worktree. Linked worktrees
/// keep objects and refs in the main repo, so this must be writable for the
/// agent to commit at all.
fn git_common_dir(worktree: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let s = s.trim();
    if s.is_empty() { None } else { Some(PathBuf::from(s)) }
}

/// Bind a system path read-only, preserving symlinks (merged-`/usr` systems
/// have `/bin -> usr/bin`; binding the target over the link breaks `$PATH`).
fn ro_system(args: &mut Vec<String>, p: &str) {
    let path = Path::new(p);
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() => {
            if let Ok(target) = std::fs::read_link(path) {
                args.push("--symlink".into());
                args.push(target.to_string_lossy().into_owned());
                args.push(p.into());
            }
        }
        Ok(_) => {
            args.push("--ro-bind".into());
            args.push(p.into());
            args.push(p.into());
        }
        Err(_) => {}
    }
}

fn bind_if_exists(args: &mut Vec<String>, flag: &str, p: &Path) {
    if p.exists() {
        args.push(flag.into());
        args.push(p.to_string_lossy().into_owned());
        args.push(p.to_string_lossy().into_owned());
    }
}

/// The `bwrap` argv (everything up to but excluding `--`) jailing one agent to
/// `worktree`.
pub fn bwrap_args(worktree: &Path) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();

    // Read-only OS. /etc goes in whole: nsswitch, resolv.conf and the CA
    // bundle are all needed to reach the model API, and picking them out
    // individually breaks differently on every distro.
    for p in ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/etc", "/opt"] {
        ro_system(&mut a, p);
    }
    a.extend(["--proc".into(), "/proc".into()]);
    a.extend(["--dev".into(), "/dev".into()]);
    a.extend(["--tmpfs".into(), "/tmp".into()]);

    // The agent's own worktree — the one place it may freely write.
    a.push("--bind".into());
    a.push(worktree.to_string_lossy().into_owned());
    a.push(worktree.to_string_lossy().into_owned());

    // Shared git dir, read-write: commits write objects and refs here. Sibling
    // worktree *directories* are still absent from the mount namespace, which
    // is the isolation that actually matters.
    if let Some(common) = git_common_dir(worktree) {
        if !common.starts_with(worktree) {
            bind_if_exists(&mut a, "--bind", &common);
        }
    }

    if let Some(home) = home_dir() {
        // Empty $HOME, then hand back only what an agent needs to function.
        // Everything not listed here — .ssh, .aws, .config/gh, .docker — is
        // simply not in the namespace. That is what stops a rogue `git push`
        // and credential theft, and it is deliberate.
        a.push("--tmpfs".into());
        a.push(home.to_string_lossy().into_owned());

        for rw in [".claude", ".claude.json", ".gng", ".cargo", ".npm", ".cache", ".local/state"] {
            bind_if_exists(&mut a, "--bind", &home.join(rw));
        }
        // ~/.local/bin and ~/.local/share are not optional. Both `claude` and
        // `gng` install there, and `~/.local/bin/claude` is a symlink into
        // ~/.local/share/claude/versions/. Omit them and the jail does not fail
        // loudly -- $PATH falls through to whatever stale copy sits in
        // /usr/local/bin, so the agent silently runs a months-old binary. Worse,
        // write_agent_hooks bakes an *absolute* gng path into the agent's
        // settings, so without this bind the checkpoint hook simply never fires.
        // Read-only: an agent has no business rewriting its own toolchain.
        for ro in [".gitconfig", ".rustup", ".nvm", ".bun", ".local/bin", ".local/share"] {
            bind_if_exists(&mut a, "--ro-bind", &home.join(ro));
        }
        // Opt back in when the agent genuinely needs to push.
        if env_truthy("GNG_SANDBOX_ALLOW_VCS") {
            for p in [".ssh", ".config/gh"] {
                bind_if_exists(&mut a, "--ro-bind", &home.join(p));
            }
            if let Ok(sock) = std::env::var("SSH_AUTH_SOCK") {
                bind_if_exists(&mut a, "--bind", Path::new(&sock));
            }
        }
    }

    // Escape hatch: GNG_SANDBOX_BIND=/data:/mnt/shared (colon-separated, rw).
    if let Ok(extra) = std::env::var("GNG_SANDBOX_BIND") {
        for p in extra.split(':').filter(|s| !s.trim().is_empty()) {
            bind_if_exists(&mut a, "--bind", Path::new(p.trim()));
        }
    }

    a.extend(["--unshare-pid".into(), "--unshare-ipc".into(), "--unshare-uts".into()]);
    // Network stays shared: agents call the model API. Offline agents can opt
    // into a fully severed net.
    if std::env::var("GNG_SANDBOX_NET")
        .map(|v| v.trim().eq_ignore_ascii_case("off"))
        .unwrap_or(false)
    {
        a.push("--unshare-net".into());
    }
    // No --new-session: it calls setsid(), which drops the controlling
    // terminal the mux pane just handed us and leaves the agent's TUI dead.
    a.push("--die-with-parent".into());
    a.push("--chdir".into());
    a.push(worktree.to_string_lossy().into_owned());

    a
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// Wrap a (program, args) pair — the zellij pane path.
///
/// A no-op when sandboxing is off or unusable, so callers can apply it
/// unconditionally.
pub fn wrap_parts(worktree: &Path, prog: String, args: Vec<String>) -> (String, Vec<String>) {
    if !active() {
        return (prog, args);
    }
    let mut out = bwrap_args(worktree);
    out.push("--".into());
    out.push(prog);
    out.extend(args);
    ("bwrap".to_string(), out)
}

/// Wrap a shell command string — the tmux pane path.
///
/// A no-op when sandboxing is off or unusable.
pub fn wrap_shell(worktree: &Path, cmd: &str) -> String {
    if !active() {
        return cmd.to_string();
    }
    let mut parts: Vec<String> = vec!["bwrap".into()];
    parts.extend(bwrap_args(worktree).into_iter().map(|a| shell_quote(&a)));
    parts.push("--".into());
    parts.push("sh".into());
    parts.push("-c".into());
    parts.push(shell_quote(cmd));
    parts.join(" ")
}

/// POSIX single-quote: safe for anything except a NUL byte.
fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+@".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_leaves_plain_words_alone() {
        assert_eq!(shell_quote("--ro-bind"), "--ro-bind");
        assert_eq!(shell_quote("/usr/lib64"), "/usr/lib64");
    }

    #[test]
    fn shell_quote_escapes_spaces_and_quotes() {
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn bwrap_args_bind_the_worktree_rw_and_chdir_into_it() {
        let a = bwrap_args(Path::new("/tmp/wt-xyz"));
        let joined = a.join(" ");
        assert!(joined.contains("--bind /tmp/wt-xyz /tmp/wt-xyz"), "got: {joined}");
        assert!(joined.contains("--chdir /tmp/wt-xyz"), "got: {joined}");
        assert!(joined.contains("--die-with-parent"));
        assert!(joined.contains("--unshare-pid"));
    }

    #[test]
    fn bwrap_args_never_use_new_session() {
        // --new-session would setsid() away the pane's controlling TTY.
        assert!(!bwrap_args(Path::new("/tmp/wt")).iter().any(|a| a == "--new-session"));
    }

    #[test]
    fn network_is_shared_by_default() {
        // Agents must reach the model API; severing net is opt-in only.
        assert!(!bwrap_args(Path::new("/tmp/wt")).iter().any(|a| a == "--unshare-net"));
    }

    #[test]
    fn truthy_accepts_the_usual_spellings() {
        for v in ["1", "true", "YES", " on "] {
            assert!(truthy(v), "{v} should be truthy");
        }
        for v in ["0", "false", "", "off"] {
            assert!(!truthy(v), "{v} should be falsy");
        }
    }

    /// The arg-list tests above only prove we *spell* the flags right. This one
    /// runs bwrap for real and proves the jail actually holds: the agent can
    /// write and commit in its own worktree, and its sibling does not exist.
    #[test]
    fn jail_isolates_siblings_but_still_allows_commits() {
        if unavailable_reason().is_some() {
            eprintln!("skipping: bwrap unusable here");
            return;
        }
        let root = std::env::temp_dir().join(format!("gng-sbtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let git = |dir: &Path, args: &[&str]| {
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
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("seed"), "1").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "seed"]);

        let mine = root.join("agent-a");
        let sibling = root.join("agent-b");
        git(&repo, &["worktree", "add", "-q", "-b", "a", mine.to_str().unwrap()]);
        git(&repo, &["worktree", "add", "-q", "-b", "b", sibling.to_str().unwrap()]);

        let script = format!(
            "set -e; \
             [ ! -e {sib} ] || {{ echo LEAK; exit 3; }}; \
             echo hi > new.txt; \
             git add -A && git commit -qm jailed && git rev-parse HEAD >/dev/null",
            sib = sibling.display()
        );
        let out = Command::new("bwrap")
            .args(bwrap_args(&mine))
            .arg("--")
            .args(["sh", "-c", &script])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@e")
            .output()
            .unwrap();

        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let code = out.status.code();
        let _ = std::fs::remove_dir_all(&root);

        assert_ne!(code, Some(3), "sibling worktree was visible inside the jail");
        assert_eq!(code, Some(0), "jailed agent could not commit: {stderr}");
    }

    /// Regression guard for a failure that is invisible rather than loud.
    ///
    /// `claude` and `gng` both install into ~/.local/bin, and ~/.local/bin/claude
    /// is a symlink into ~/.local/share/claude/versions/. When the tmpfs over
    /// $HOME hid those, the jail did not error -- $PATH fell through to a stale
    /// copy in /usr/local/bin and the agent silently ran a months-old binary,
    /// while the absolute gng path baked into the agent's hooks stopped
    /// resolving entirely, killing checkpoints.
    #[test]
    fn home_binaries_and_data_are_reachable_inside_the_jail() {
        let Some(home) = home_dir() else { return };
        let a = bwrap_args(Path::new("/tmp/wt"));
        let joined = a.join(" ");
        for p in [".local/bin", ".local/share"] {
            let full = home.join(p);
            if full.exists() {
                assert!(
                    joined.contains(&full.to_string_lossy().to_string()),
                    "{p} must be bound or the agent silently runs a stale binary"
                );
            }
        }
        // ...and the exclusions that make the jail worth having still hold.
        assert!(!joined.contains(&home.join(".ssh").to_string_lossy().to_string()));
    }
}
