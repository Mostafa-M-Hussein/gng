//! `gng squad` — interactive multiplexer over the existing swarm engine.
//!
//! The heavy lifting (decompose → worktrees → launch one tmux window per agent →
//! write `.conductor/swarm.json`) already lives in `swarm_run`. This module is the
//! ergonomic front door claude-squad has and we lacked: list, attach, fast-switch,
//! a tiled **grid** that shows every agent at once, and **broadcast send** to drive
//! many worktrees with one keystroke. It reuses `.conductor/swarm.json` as the
//! single source of truth — no second registry.

use anyhow::{Result, anyhow};
use std::path::Path;
use std::process::Command;

use super::squad_launch;
use super::squad_preflight;

#[derive(clap::Subcommand, Debug, Clone)]
pub enum SquadCmd {
    /// Decompose a feature and launch one agent per subtask (alias for `conductor --swarm --run --launch`).
    #[command(visible_alias = "start")]
    New {
        feature: String,
        /// Member count: a number, or "auto" to let the master decide (caps at 6;
        /// the decomposition produces fewer for a small feature).
        #[arg(long, default_value = "auto")]
        agents: String,
        #[arg(long, default_value = "claude")]
        agent: String,
        /// Run agents unattended (claude --dangerously-skip-permissions). As root, prompts before enabling IS_SANDBOX=1.
        #[arg(long)]
        yolo: bool,
        /// Start the squad in master mode (the supervisor auto-handles routine
        /// prompts). Off by default — opt in here or via `gng squad mode master`.
        #[arg(long)]
        master: bool,
        /// Create worktrees + members but DON'T open a tmux/zellij session. For
        /// non-interactive callers (the VS Code extension) — launch later with
        /// `gng squad resume`.
        #[arg(long)]
        no_launch: bool,

        /// Base ref agents branch from (default: current branch/HEAD).
        #[arg(long)]
        base: Option<String>,

        /// Assume "yes" to preflight prompts (non-interactive init/commit).
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// List the running squad with live status.
    #[command(visible_alias = "status", alias = "list")]
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Attach to the squad tmux session (one window per agent; switch with Ctrl-b n/p).
    #[command(visible_alias = "open")]
    Attach,
    /// Interactive window chooser (Ctrl-b w equivalent).
    Switch,
    /// Pull every agent into one tiled window with broadcast typing ON — see + drive all at once.
    Grid,
    /// Bring a swarm back after a machine restart — recreate the session and resume every agent.
    #[command(visible_alias = "up")]
    Resume {
        /// Resume agents unattended (claude --dangerously-skip-permissions).
        #[arg(long)]
        yolo: bool,
    },

    /// Start agents headlessly — spawn one `claude` per agent with no tmux/zellij,
    /// streaming to .conductor/agents/<window>.log. AGENT = `all` | index | window name.
    Run {
        #[arg(default_value = "all")]
        agent: String,
        /// Send this to the agent instead of its original task. The agent resumes its
        /// previous session, so it continues rather than starting over. This is the only
        /// headless way to message an agent — `squad send` needs tmux/zellij.
        #[arg(long, short = 'm')]
        message: Option<String>,
    },
    /// Broadcast a line to one or many agents. TARGETS = `all` | `1,3` | window names.
    #[command(visible_alias = "say")]
    Send {
        targets: String,
        #[arg(trailing_var_arg = true, required = true)]
        message: Vec<String>,
    },
    /// Merge clean agents into base after the semantic-conflict gate.
    Merge {
        /// Integration branch to merge into. Defaults to the repo's real default
        /// branch (origin/HEAD, else main/master) — never a hardcoded "main".
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        yes: bool,
    },
    /// Kill the tmux session and remove all squad worktrees.
    #[command(visible_alias = "stop")]
    Kill {
        #[arg(long)]
        force: bool,
    },
    /// Remove stale squad/conductor worktrees left by dead runs
    /// (.conductor/worktrees and /tmp/gng-conductor-*) and prune git refs.
    /// Prompts before deleting; active squad worktrees are never touched.
    #[command(visible_alias = "prune")]
    Clean {
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Optional master-agent supervisor: auto-handle routine prompts, escalate
    /// risky/uncertain ones. ACTION = start | stop | status (default status).
    Master {
        #[arg(default_value = "status")]
        action: String,
    },
    /// List open escalations awaiting a human answer.
    Inbox,
    /// Answer a waiting agent's question. AGENT = index | window name.
    Answer {
        agent: String,
        #[arg(trailing_var_arg = true, required = true)]
        message: Vec<String>,
    },
    /// Approve a waiting agent's pending permission prompt.
    Approve { agent: String },
    /// Deny a waiting agent's pending permission prompt.
    Deny { agent: String },
    /// Switch supervision mode. MODE = master | manual. With no AGENT, sets the
    /// squad default; with an AGENT (index | window) sets just that agent.
    Mode { mode: String, agent: Option<String> },
    /// Show file-overlap conflicts across agents (and pause the involved ones).
    Conflicts,
    /// Post a message to the group chat. With no --to, an @mention picks the
    /// single recipient, else it goes to everyone.
    Post {
        #[arg(long, default_value = "human")]
        from: String,
        #[arg(long)]
        to: Option<String>,
        #[arg(trailing_var_arg = true, required = true)]
        message: Vec<String>,
    },
    /// Broadcast to every agent: recorded in the chat and delivered to each pane
    /// so they read it and reply.
    Broadcast {
        #[arg(trailing_var_arg = true, required = true)]
        message: Vec<String>,
    },
    /// Print the group chat log as JSON (for the extension). --since <unix-ts>.
    Chat {
        #[arg(long, default_value_t = 0)]
        since: i64,
    },
    /// Print the group roster as JSON: members + presence + task + work-state.
    Roster,
    /// Add one member to this group. With TASK, that agent's job; without, the
    /// master derives one from the group's feature.
    Add {
        #[arg(trailing_var_arg = true)]
        task: Vec<String>,
    },
    /// Recovery timeline: snapshots taken automatically as agents work.
    #[command(visible_alias = "ckpt")]
    Checkpoints {
        /// Agent window name; defaults to every agent in the squad.
        #[arg(long)]
        agent: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Check a snapshot out into a new worktree. Never touches the original.
    Restore {
        sha: String,
        #[arg(long)]
        into: Option<String>,
    },
    /// Internal: relay a sub-agent's Claude Code hook event to the master socket.
    #[command(hide = true, name = "_hook")]
    Hook {
        #[arg(long)]
        session: String,
        #[arg(long)]
        agent: String,
        #[arg(long, default_value = "")]
        kind: String,
    },
    /// Full-screen interactive TUI dashboard for the squad (lazygit-style):
    /// live roster, chat, diffs, escalations — keyboard-driven.
    Tui,
}

/// One agent as recorded in `.conductor/swarm.json`.
#[derive(Debug, Clone)]
pub struct AgentRec {
    pub branch: String,
    pub worktree: String,
    pub title: String,
    pub window: String,
    /// Set once the agent's work has been merged: the branch it went into.
    /// The record is kept as a tombstone so the roster can show what landed
    /// instead of the agent just disappearing.
    pub merged_into: Option<String>,
}

/// tmux session name — MUST match `swarm_run` (`conductor-<repo-dir-name>`).
/// Sanitize to a tmux-legal session name: tmux forbids `.` and `:` (they are
/// target delimiters) and silently rewrites them, which breaks every later
/// `-t` lookup. Map anything outside [A-Za-z0-9_-] to `_`.
fn sanitize_session(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// tmux session name — MUST match `swarm_run` (`conductor-<repo-dir-name>`).
pub fn session_name(repo: &Path) -> String {
    format!(
        "conductor-{}",
        sanitize_session(repo.file_name().and_then(|n| n.to_str()).unwrap_or("swarm"))
    )
}

/// Read agents from `.conductor/swarm.json`. Returns (session, agents).
///
/// A missing swarm.json is NOT an error — it means "no squad here yet", so we
/// return an empty agent list and let callers print their own friendly
/// "gng squad new" hint. A corrupt swarm.json is backed up to `swarm.json.bak`
/// and also treated as empty, so one bad file never dead-ends the whole CLI.
pub fn load_agents(repo: &Path) -> Result<(String, Vec<AgentRec>)> {
    let swarm = repo.join(".conductor").join("swarm.json");
    let raw = match std::fs::read_to_string(&swarm) {
        Ok(r) => r,
        Err(_) => return Ok((session_name(repo), Vec::new())),
    };
    let v: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            let bak = swarm.with_extension("json.bak");
            let _ = std::fs::rename(&swarm, &bak);
            eprintln!(
                "warning: .conductor/swarm.json was corrupt ({e}); backed up to {} and starting empty — run: gng squad new \"<feature>\"",
                bak.display()
            );
            return Ok((session_name(repo), Vec::new()));
        }
    };
    let mut agents = Vec::new();
    for a in v
        .get("agents")
        .and_then(|a| a.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let title = a
            .get("title")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        agents.push(AgentRec {
            branch: a
                .get("branch")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string(),
            worktree: a
                .get("worktree")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string(),
            merged_into: a
                .get("merged_into")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            window: super::slugify(&title),
            title,
        });
    }
    Ok((session_name(repo), agents))
}

/// Ensure `.conductor/` exists with at least a minimal `swarm.json`. Idempotent
/// — safe to call on every state-writing command so a first run on a fresh repo
/// scaffolds instead of failing. Does NOT overwrite an existing swarm.json.
/// Returns the `.conductor` directory path.
pub fn ensure_conductor(repo: &Path) -> Result<std::path::PathBuf> {
    let cdir = repo.join(".conductor");
    std::fs::create_dir_all(&cdir).map_err(|e| anyhow!("cannot create {}: {e}", cdir.display()))?;
    let swarm = cdir.join("swarm.json");
    if !swarm.exists() {
        let default = serde_json::json!({ "feature": "", "agents": [] });
        std::fs::write(
            &swarm,
            serde_json::to_string_pretty(&default).unwrap_or_else(|_| "{\"agents\":[]}".into()),
        )
        .map_err(|e| anyhow!("cannot write {}: {e}", swarm.display()))?;
    }
    Ok(cdir)
}

/// Resolve a target spec (`all` | `1,3` | comma-separated window names) to window names.
/// PURE — unit-tested without tmux.
pub fn resolve_targets(agents: &[AgentRec], spec: &str) -> Result<Vec<String>> {
    let spec = spec.trim();
    if spec.eq_ignore_ascii_case("all") {
        return Ok(agents.iter().map(|a| a.window.clone()).collect());
    }
    let mut out = Vec::new();
    for part in spec.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Ok(idx) = part.parse::<usize>() {
            let a = agents
                .get(idx.wrapping_sub(1))
                .ok_or_else(|| anyhow!("agent index {idx} out of range (1..{})", agents.len()))?;
            out.push(a.window.clone());
        } else if let Some(a) = agents.iter().find(|a| a.window == part) {
            out.push(a.window.clone());
        } else {
            return Err(anyhow!("no agent matches '{part}'"));
        }
    }
    if out.is_empty() {
        return Err(anyhow!("no targets resolved from '{spec}'"));
    }
    out.dedup();
    Ok(out)
}

/// Build the `tmux send-keys` argv for a broadcast. PURE — unit-tested.
pub fn send_keys_cmds(session: &str, windows: &[String], message: &str) -> Vec<Vec<String>> {
    windows
        .iter()
        .map(|w| {
            vec![
                "send-keys".into(),
                "-t".into(),
                format!("{session}:{w}"),
                message.to_string(),
                "Enter".into(),
            ]
        })
        .collect()
}

/// Parse `list-panes -s -F '#{window_name}\t#{pane_id}'` output into the pane
/// id for a given window. tmux `session:window` targets are unreliable for some
/// session names, so grid resolves real pane ids (`%N`) and joins by those.
/// PURE — unit-tested.
pub fn pane_for(listing: &str, window: &str) -> Option<String> {
    for line in listing.lines() {
        let mut it = line.splitn(2, '\t');
        let w = it.next().unwrap_or("");
        let pane = it.next().unwrap_or("");
        if w == window && !pane.is_empty() {
            return Some(pane.to_string());
        }
    }
    None
}

fn tmux_capture(args: &[&str]) -> Option<String> {
    let o = Command::new("tmux").args(args).output().ok()?;
    if !o.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Pull every agent pane into one tiled "grid" window with broadcast typing ON.
/// Joins by real pane id (robust), drops the empty seed pane, then tiles + syncs.
fn do_grid(session: &str, agents: &[AgentRec]) -> Result<()> {
    let listing = tmux_capture(&[
        "list-panes",
        "-s",
        "-t",
        session,
        "-F",
        "#{window_name}\t#{pane_id}",
    ])
    .ok_or_else(|| anyhow!("could not list panes for session '{session}'"))?;
    let panes: Vec<String> = agents
        .iter()
        .filter_map(|a| pane_for(&listing, &a.window))
        .collect();
    if panes.is_empty() {
        return Err(anyhow!("no agent panes found in '{session}'"));
    }
    let seed = tmux_capture(&[
        "new-window",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        session,
        "-n",
        "grid",
    ])
    .ok_or_else(|| anyhow!("could not create grid window"))?;
    for pane in &panes {
        let _ = Command::new("tmux")
            .args(["join-pane", "-s", pane, "-t", &seed])
            .status();
    }
    // remove the empty seed shell so only agents remain
    let _ = Command::new("tmux")
        .args(["kill-pane", "-t", &seed])
        .status();
    let anchor = &panes[0];
    let _ = Command::new("tmux")
        .args(["select-layout", "-t", anchor, "tiled"])
        .status();
    let _ = Command::new("tmux")
        .args(["set-window-option", "-t", anchor, "synchronize-panes", "on"])
        .status();
    Ok(())
}

fn tmux(args: &[String]) -> Result<()> {
    let st = Command::new("tmux").args(args).status()?;
    if !st.success() {
        return Err(anyhow!("tmux {} failed", args.join(" ")));
    }
    Ok(())
}

fn session_alive(session: &str) -> bool {
    match detect_mux() {
        // .output() (not .status()) so tmux's "no server running" stderr stays quiet
        Mux::Tmux => Command::new("tmux")
            .args(["has-session", "-t", session])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false),
        Mux::Zellij => zellij_alive(session),
    }
}

fn worktree_dirty(worktree: &str) -> bool {
    Command::new("git")
        .args(["-C", worktree, "status", "--porcelain"])
        .output()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false)
}

fn inside_tmux() -> bool {
    std::env::var("TMUX")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

/// One row in the human `ls` table.
pub struct LsRow {
    pub idx: usize,
    pub status: &'static str,
    pub title: String,
    pub branch: String,
    /// Real git work-state (merged / ahead N / dirty M / clean / …).
    pub git: String,
    pub changes: usize,
}

fn worktree_changes(worktree: &str) -> usize {
    std::process::Command::new("git")
        .args(["-C", worktree, "status", "--porcelain"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count()
        })
        .unwrap_or(0)
}

/// Real git work-state of an agent worktree, independent of tmux liveness.
/// Liveness answers "is the agent process running?"; this answers "what is the
/// state of its work?" — the two are orthogonal and were previously conflated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeStatus {
    /// Worktree directory is gone.
    Missing,
    /// HEAD is not on the expected agent branch.
    Detached,
    /// N uncommitted real files (untracked `.conductor/` excluded).
    Dirty(usize),
    /// N commits not yet present in base, tree clean.
    Ahead(usize),
    /// All branch commits are present in base by patch-id, tree clean.
    Merged,
    /// Nothing committed beyond base, tree clean.
    Clean,
}

impl std::fmt::Display for WorktreeStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorktreeStatus::Missing => write!(f, "missing"),
            WorktreeStatus::Detached => write!(f, "detached"),
            WorktreeStatus::Dirty(n) => write!(f, "dirty {n}"),
            WorktreeStatus::Ahead(n) => write!(f, "ahead {n}"),
            WorktreeStatus::Merged => write!(f, "merged"),
            WorktreeStatus::Clean => write!(f, "clean"),
        }
    }
}

/// Pure status classifier — unit-tested without git. Priority order:
/// missing > detached > dirty > ahead > merged > clean. Dirty wins over ahead
/// because uncommitted work is the most immediate "don't touch this" signal.
pub fn classify_worktree(
    exists: bool,
    on_branch: bool,
    dirty: usize,
    ahead: usize,
    merged_any: bool,
) -> WorktreeStatus {
    if !exists {
        WorktreeStatus::Missing
    } else if !on_branch {
        WorktreeStatus::Detached
    } else if dirty > 0 {
        WorktreeStatus::Dirty(dirty)
    } else if ahead > 0 {
        WorktreeStatus::Ahead(ahead)
    } else if merged_any {
        WorktreeStatus::Merged
    } else {
        WorktreeStatus::Clean
    }
}

/// Count uncommitted real changes, EXCLUDING untracked `.conductor/` (squad
/// metadata, not the agent's work — this is why a merged agent used to show
/// "1 file(s)").
fn worktree_dirty_count(worktree: &str) -> usize {
    Command::new("git")
        .args(["-C", worktree, "status", "--porcelain"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| !l.trim().is_empty() && !l.contains(".conductor/"))
                .count()
        })
        .unwrap_or(0)
}

/// `(ahead, merged_any)` from `git cherry <base> <branch>`: `+` lines are not yet
/// in base, `-` lines are patch-present (already merged, even if rebased to a new
/// SHA — which is why a hash compare is not enough).
fn cherry_counts(worktree: &str, base: &str, branch: &str) -> (usize, bool) {
    Command::new("git")
        .args(["-C", worktree, "cherry", base, branch])
        .output()
        .map(|o| {
            let s = String::from_utf8_lossy(&o.stdout);
            let ahead = s.lines().filter(|l| l.starts_with('+')).count();
            let merged_any = s.lines().any(|l| l.starts_with('-'));
            (ahead, merged_any)
        })
        .unwrap_or((0, false))
}

/// Compute the real git work-state of an agent worktree vs `base`.
fn worktree_status(worktree: &str, branch: &str, base: &str) -> WorktreeStatus {
    if !std::path::Path::new(worktree).is_dir() {
        return WorktreeStatus::Missing;
    }
    let on_branch = Command::new("git")
        .args(["-C", worktree, "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == branch)
        .unwrap_or(false);
    let dirty = worktree_dirty_count(worktree);
    let (ahead, merged_any) = cherry_counts(worktree, base, branch);
    classify_worktree(true, on_branch, dirty, ahead, merged_any)
}

fn glyph(status: &str) -> &'static str {
    match status {
        "review" => "\u{25d0}",
        "stopped" => "\u{25cb}",
        _ => "\u{25cf}",
    }
}

/// Render the human-friendly squad table. PURE — unit-tested.
pub fn render_ls(session: &str, alive: bool, rows: &[LsRow]) -> String {
    let mut out = String::new();
    // No agents (swarm.json missing/empty, e.g. after `gng squad kill`) means there
    // is no squad here — don't render a phantom stopped slot for the derived name.
    if rows.is_empty() {
        out.push_str("\n  No squad in this repo.\n  Start one:  gng squad new \"<feature>\"\n");
        return out;
    }
    let head = if alive {
        "\u{25cf} live"
    } else {
        "\u{25cb} stopped"
    };
    out.push_str(&format!(
        "\n  Squad  {session}    {head} \u{b7} {} agent(s)\n\n",
        rows.len()
    ));
    let tw = rows
        .iter()
        .map(|r| r.title.chars().count())
        .max()
        .unwrap_or(5)
        .max(5);
    let bw = rows
        .iter()
        .map(|r| r.branch.chars().count())
        .max()
        .unwrap_or(6)
        .max(6);
    out.push_str(&format!(
        "  #   {:<10}{:<tw$}  {:<bw$}  {:<10}CHANGES\n",
        "STATUS",
        "AGENT",
        "BRANCH",
        "WORK",
        tw = tw,
        bw = bw
    ));
    for r in rows {
        let st = format!("{} {}", glyph(r.status), r.status);
        let ch = if r.changes == 0 {
            "\u{2014}".to_string()
        } else {
            format!("{} file(s)", r.changes)
        };
        out.push_str(&format!(
            "  {:<3} {:<10}{:<tw$}  {:<bw$}  {:<10}{}\n",
            r.idx,
            st,
            r.title,
            r.branch,
            r.git,
            ch,
            tw = tw,
            bw = bw
        ));
    }
    out.push_str("\n  attach: gng squad attach   \u{b7}   all-at-once: gng squad grid   \u{b7}   broadcast: gng squad send all \"continue\"\n");
    out
}

fn agent_resume_cmd(backend: &str) -> String {
    match backend {
        "claude" => {
            if std::env::var("GNG_AGENT_YOLO").is_ok() {
                "claude --continue --dangerously-skip-permissions".to_string()
            } else {
                "claude --continue".to_string()
            }
        }
        "aider" => "aider --yes".to_string(),
        other => other.to_string(),
    }
}

fn read_backend(repo: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(repo.join(".conductor").join("swarm.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    v.get("backend")
        .and_then(|b| b.as_str())
        .map(|s| s.to_string())
}

/// Normalise a git ref (`refs/heads/agent/add-auth`) to its branch name
/// (`agent/add-auth`), preserving any `agent/` prefix.
fn branch_from_ref(r: &str) -> String {
    r.strip_prefix("refs/heads/").unwrap_or(r).to_string()
}

/// Reconstruct an agent roster from surviving worktree dirs (branch + path).
/// Pure — used by resume-recovery when swarm.json lost its agent records.
fn roster_from_worktrees(entries: &[(std::path::PathBuf, String)]) -> Vec<AgentRec> {
    entries
        .iter()
        .map(|(path, branch)| {
            let title = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("agent")
                .to_string();
            AgentRec {
                window: super::slugify(&title),
                branch: branch.clone(),
                worktree: path.to_string_lossy().to_string(),
                title,
                merged_into: None,
            }
        })
        .collect()
}

/// Discover this repo's live squad worktrees on disk (git worktree list, filtered
/// to `.conductor/worktrees/`), returning (path, branch). Survives a lost swarm.json.
fn discover_conductor_worktrees(repo: &Path) -> Vec<(std::path::PathBuf, String)> {
    let out = match Command::new("git")
        .args([
            "-C",
            repo.to_str().unwrap_or("."),
            "worktree",
            "list",
            "--porcelain",
        ])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let wt_home = repo.join(".conductor").join("worktrees");
    let mut result = Vec::new();
    let mut path: Option<std::path::PathBuf> = None;
    let mut branch: Option<String> = None;
    for line in text.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if let Some(p) = path.take() {
                if p.starts_with(&wt_home) && p.is_dir() {
                    result.push((p, branch.take().unwrap_or_default()));
                }
            }
            branch = None;
        } else if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(std::path::PathBuf::from(p));
        } else if let Some(b) = line.strip_prefix("branch ") {
            branch = Some(branch_from_ref(b));
        }
    }
    result
}

/// Stale squad/conductor worktree dirs to sweep: every dir under
/// `.conductor/worktrees`, plus `/tmp/gng-conductor-*` leftovers, EXCLUDING any
/// path that is an active agent worktree. Pure over its inputs — unit-tested.
fn find_stale_worktrees(
    conductor_worktrees: &Path,
    tmp: &Path,
    active: &std::collections::HashSet<String>,
) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let is_active = |p: &Path| active.contains(&p.to_string_lossy().to_string());
    if let Ok(rd) = std::fs::read_dir(conductor_worktrees) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() && !is_active(&p) {
                out.push(p);
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(tmp) {
        for e in rd.flatten() {
            let p = e.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if p.is_dir() && name.starts_with("gng-conductor-") && !is_active(&p) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Reject an empty/whitespace feature so `gng squad new ""` fails clearly
/// instead of decomposing an empty task.
pub fn validate_feature(feature: &str) -> Result<()> {
    if feature.trim().is_empty() {
        return Err(anyhow!(
            "provide a feature to build, e.g. gng squad new \"add dark mode\""
        ));
    }
    Ok(())
}

/// Build the tmux argv to recreate a dead session: first agent opens the
/// session, the rest add windows. Each runs in its own worktree. PURE — tested.
pub fn resume_cmds(session: &str, agents: &[(String, String, String)]) -> Vec<Vec<String>> {
    let mut cmds: Vec<Vec<String>> = Vec::new();
    for (i, (win, wt, inner)) in agents.iter().enumerate() {
        if i == 0 {
            cmds.push(vec![
                "new-session".into(),
                "-d".into(),
                "-s".into(),
                session.into(),
                "-n".into(),
                win.clone(),
                "-c".into(),
                wt.clone(),
                inner.clone(),
            ]);
        } else {
            cmds.push(vec![
                "new-window".into(),
                "-t".into(),
                session.into(),
                "-n".into(),
                win.clone(),
                "-c".into(),
                wt.clone(),
                inner.clone(),
            ]);
        }
    }
    cmds
}

/// Launch/relaunch every agent into a fresh tmux session in its worktree.
fn start_agents(session: &str, repo: &Path, agents: &[AgentRec]) -> Result<usize> {
    let backend = require_backend(repo)?;
    let base_cmd = agent_resume_cmd(&backend);
    let mut specs: Vec<(String, String, String)> = Vec::new();
    let mut skipped = 0usize;
    for a in agents {
        if a.worktree.is_empty() || !Path::new(&a.worktree).is_dir() {
            eprintln!(
                "  ! skipping '{}' — worktree missing ({}). Recreate: git worktree add {} {}",
                a.title,
                if a.worktree.is_empty() {
                    "<empty path>"
                } else {
                    a.worktree.as_str()
                },
                if a.worktree.is_empty() {
                    "<path>"
                } else {
                    a.worktree.as_str()
                },
                a.branch
            );
            skipped += 1;
            continue;
        }
        // Jail per agent: each worktree gets its own bind set, so this cannot
        // be hoisted out of the loop.
        let inner = super::sandbox::wrap_shell(Path::new(&a.worktree), &base_cmd);
        specs.push((a.window.clone(), a.worktree.clone(), inner));
    }
    if specs.is_empty() {
        return Err(anyhow!(
            "no launchable agents — every worktree is missing. Clear this squad: gng squad kill"
        ));
    }
    for c in resume_cmds(session, &specs) {
        tmux(&c).map_err(|e| anyhow!("tmux failed launching an agent window: {e}"))?;
    }
    if skipped > 0 {
        eprintln!("  ({skipped} agent(s) skipped — worktrees missing, see above)");
    }
    Ok(specs.len())
}

/// Ensure the swarm's session is up, starting the agents if the multiplexer
/// server is down (e.g. after a restart). Returns true if it had to start them.
fn ensure_running(session: &str, repo: &Path, agents: &[AgentRec]) -> Result<bool> {
    if session_alive(session) {
        return Ok(false);
    }
    if agents.is_empty() {
        return Err(anyhow!(
            "no agents in swarm.json — start one: gng squad new \"<feature>\""
        ));
    }
    if detect_mux() == Mux::Zellij {
        return Err(anyhow!(
            "zellij session '{session}' isn't running — open it in a terminal first: gng squad resume"
        ));
    }
    start_agents(session, repo, agents)?;
    // give the agents a beat to spawn before we drive them
    std::thread::sleep(std::time::Duration::from_millis(700));
    Ok(true)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mux {
    Tmux,
    Zellij,
}

fn bin_exists(name: &str) -> bool {
    // PATH lookup, not `<bin> --version`: tmux (and others) reject `--version`
    // (it wants `-V`), so the old version probe reported tmux as missing and
    // every mux-requiring squad command died with "no multiplexer found".
    if name.contains('/') {
        return std::path::Path::new(name).is_file();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

/// Pick the multiplexer: GNG_MUX overrides; else the one we're inside; else tmux
/// if installed, else zellij. tmux is preferred because it can be driven headless.
pub fn detect_mux() -> Mux {
    if let Ok(v) = std::env::var("GNG_MUX") {
        match v.trim().to_ascii_lowercase().as_str() {
            "zellij" => return Mux::Zellij,
            "tmux" => return Mux::Tmux,
            _ => {}
        }
    }
    if std::env::var("ZELLIJ")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Mux::Zellij;
    }
    if std::env::var("TMUX")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Mux::Tmux;
    }
    if bin_exists("tmux") {
        return Mux::Tmux;
    }
    if bin_exists("zellij") {
        return Mux::Zellij;
    }
    Mux::Tmux
}

/// Preflight: a usable multiplexer must actually be installed — detect_mux
/// falls back to Tmux even when nothing is, and every later command would
/// die with a raw "No such file" error.
fn require_mux() -> Result<Mux> {
    let m = detect_mux();
    let ok = match m {
        Mux::Tmux => bin_exists("tmux"),
        Mux::Zellij => bin_exists("zellij"),
    };
    if ok {
        return Ok(m);
    }
    Err(anyhow!(
        "no terminal multiplexer found — squad drives agents through tmux (preferred) or zellij.\n\
         Install one first: apt install tmux  ·  then re-run this command"
    ))
}

/// Preflight: the agent backend binary must exist before launching — without
/// this every window spawns, instantly dies, and `ls` claims agents are
/// \"working\" while nothing runs.
fn require_backend(repo: &Path) -> Result<String> {
    let backend = read_backend(repo).unwrap_or_else(|| "claude".to_string());
    let bin = backend
        .split_whitespace()
        .next()
        .unwrap_or("claude")
        .to_string();
    if !bin_exists(&bin) {
        return Err(anyhow!(
            "agent backend '{bin}' not found on PATH — agents would start and instantly die.\n\
             Install it first (claude: npm i -g @anthropic-ai/claude-code), or change \"backend\" in .conductor/swarm.json"
        ));
    }
    Ok(backend)
}

/// Window names currently open in a tmux session (empty when it is down).
fn live_windows(session: &str) -> Vec<String> {
    Command::new("tmux")
        .args(["list-windows", "-t", session, "-F", "#{window_name}"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| l.trim().to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// The tmux session this process runs inside, if any.
fn current_session() -> Option<String> {
    if !inside_tmux() {
        return None;
    }
    Command::new("tmux")
        .args(["display-message", "-p", "#S"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

pub(crate) fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            while let Some(&n) = chars.peek() {
                chars.next();
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn zellij_alive(session: &str) -> bool {
    let out = match Command::new("zellij").arg("list-sessions").output() {
        Ok(o) => o,
        Err(_) => return false,
    };
    String::from_utf8_lossy(&out.stdout).lines().any(|l| {
        let c = strip_ansi(l);
        c.split_whitespace().next() == Some(session) && !c.contains("EXITED")
    })
}

/// (program, args) to run for one agent pane on zellij.
fn zellij_parts(backend: &str, title: &str, resume: bool) -> (String, Vec<String>) {
    match (backend, resume) {
        ("claude", true) => {
            let mut a = vec!["--continue".to_string()];
            if std::env::var("GNG_AGENT_YOLO").is_ok() {
                a.push("--dangerously-skip-permissions".to_string());
            }
            ("claude".to_string(), a)
        }
        ("claude", false) => {
            let mut a = Vec::new();
            if std::env::var("GNG_AGENT_YOLO").is_ok() {
                a.push("--dangerously-skip-permissions".to_string());
            }
            a.push(title.to_string());
            ("claude".to_string(), a)
        }
        ("aider", _) => ("aider".to_string(), vec!["--yes".to_string()]),
        (other, _) => (other.to_string(), vec![]),
    }
}

/// Generate a zellij layout (one pane per agent, in its worktree). PURE-ish — file IO only, unit-tested.
fn zellij_layout(
    repo: &Path,
    session: &str,
    agents: &[AgentRec],
    resume: bool,
) -> Result<std::path::PathBuf> {
    let backend = read_backend(repo).unwrap_or_else(|| "claude".to_string());
    let mut kdl = String::from("layout {\n    tab name=\"squad\" {\n");
    for a in agents {
        let (prog, args) = zellij_parts(&backend, &a.title, resume);
        let (prog, args) =
            super::sandbox::wrap_parts(Path::new(&a.worktree), prog, args);
        kdl.push_str(&format!(
            "        pane cwd={:?} command={:?}",
            a.worktree, prog
        ));
        if args.is_empty() {
            kdl.push('\n');
        } else {
            kdl.push_str(" {\n");
            for ar in &args {
                kdl.push_str(&format!("            args {:?}\n", ar));
            }
            kdl.push_str("        }\n");
        }
    }
    kdl.push_str("    }\n}\n");
    let path = repo.join(".conductor").join(format!("{session}.kdl"));
    std::fs::write(&path, kdl)?;
    Ok(path)
}

/// Open the swarm in zellij — generates the layout and attaches the terminal.
fn zellij_launch(repo: &Path, session: &str, agents: &[AgentRec], resume: bool) -> Result<()> {
    if agents.is_empty() {
        return Err(anyhow!("no agents to launch"));
    }
    let layout = zellij_layout(repo, session, agents, resume)?;
    println!(
        "Opening zellij session '{session}' with {} agents (Ctrl-o d to detach)…",
        agents.len()
    );
    // -n / --new-session-with-layout ALWAYS creates a new session (–-layout would
    // instead try to add a tab to an existing session and fail if none exists).
    let st = Command::new("zellij")
        .args(["--session", session, "--new-session-with-layout"])
        .arg(&layout)
        .status()?;
    if !st.success() {
        return Err(anyhow!("zellij exited with an error"));
    }
    Ok(())
}

fn zellij_send_all(session: &str, count: usize, msg: &str) -> Result<()> {
    for _ in 0..count {
        let _ = Command::new("zellij")
            .args(["-s", session, "action", "write-chars", msg])
            .status();
        let _ = Command::new("zellij")
            .args(["-s", session, "action", "write", "13"])
            .status();
        let _ = Command::new("zellij")
            .args(["-s", session, "action", "focus-next-pane"])
            .status();
    }
    Ok(())
}

fn mux_attach(session: &str) -> Result<()> {
    match detect_mux() {
        Mux::Tmux => {
            if inside_tmux() {
                tmux(&["switch-client".into(), "-t".into(), session.to_string()])
            } else {
                tmux(&["attach".into(), "-t".into(), session.to_string()])
            }
        }
        Mux::Zellij => {
            let st = Command::new("zellij").args(["attach", session]).status()?;
            if st.success() {
                Ok(())
            } else {
                Err(anyhow!("zellij attach failed"))
            }
        }
    }
}

fn mux_kill_session(session: &str) {
    match detect_mux() {
        Mux::Tmux => {
            let _ = tmux(&["kill-session".into(), "-t".into(), session.to_string()]);
        }
        Mux::Zellij => {
            let _ = Command::new("zellij")
                .args(["delete-session", session, "--force"])
                .status();
        }
    }
}

fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
        .unwrap_or(false)
}

/// Enable unattended ("yolo") agents. Sets GNG_AGENT_YOLO so agent commands add
/// `--dangerously-skip-permissions`. Claude refuses that flag as root unless
/// IS_SANDBOX=1 — so when root we PROMPT before enabling that escape hatch.
fn prepare_yolo(yolo: bool) -> Result<()> {
    if !yolo {
        return Ok(());
    }
    if is_root() {
        // Already in a sandbox (container/CI) — Claude accepts
        // --dangerously-skip-permissions there, so enable non-interactively instead
        // of blocking on a [y/N] prompt no headless squad agent can answer.
        if std::env::var("IS_SANDBOX")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
        {
            unsafe {
                std::env::set_var("GNG_AGENT_YOLO", "1");
            }
            return Ok(());
        }
        use std::io::Write;
        eprint!(
            "\u{26a0} Running as root — Claude blocks --dangerously-skip-permissions for root.\n  Enable it anyway via IS_SANDBOX=1 (only safe inside a container/VM you trust)? [y/N] "
        );
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        if line.trim().eq_ignore_ascii_case("y") {
            unsafe {
                std::env::set_var("IS_SANDBOX", "1");
                std::env::set_var("GNG_AGENT_YOLO", "1");
            }
            println!("\u{2192} IS_SANDBOX=1 set; agents will auto-accept.");
        } else {
            println!("\u{2192} Keeping permissions on; agents will prompt normally.");
        }
    } else {
        unsafe {
            std::env::set_var("GNG_AGENT_YOLO", "1");
        }
    }
    Ok(())
}

/// Capture a tmux pane's visible text (ANSI stripped). None if capture fails.
fn capture_pane(session: &str, window: &str) -> Option<String> {
    let out = Command::new("tmux")
        .args(["capture-pane", "-p", "-t", &format!("{session}:{window}")])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(strip_ansi(&String::from_utf8_lossy(&out.stdout)))
}

/// Pidfile for a squad's master supervisor.
fn master_pidfile(session: &str) -> std::path::PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join(".gng")
        .join("run")
        .join(format!("squad-{session}.master.pid"))
}

/// Is a master supervisor alive for this squad? (pidfile + `kill -0`).
fn master_running(pidf: &std::path::Path) -> bool {
    std::fs::read_to_string(pidf)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .map(|pid| {
            Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// One supervision pass over all live agents: capture → detect → decide → act.
/// The pure decision logic lives in `super::master`; this is just the tmux/LLM
/// I/O wrapper around it.
/// Files an agent is touching: committed-vs-base plus uncommitted, paths only
/// (untracked `.conductor/` metadata excluded).
/// Files gng itself writes into every squad worktree during setup.
///
/// They are identical in each agent's tree by construction, so counting them as "touched"
/// makes every pair of agents look like it is fighting over the same files — and the scan
/// then PAUSES both. Filtering untracked files wholesale would be wrong: a genuinely new
/// file an agent creates is untracked too, and hiding those would under-report real
/// conflicts. So exclude gng's own artifacts by name instead.
///
/// Trade-off: a task that legitimately edits CLAUDE.md or .mcp.json will not be flagged.
/// That is worth it — a conflict on gng's generated scaffolding is never actionable.
pub(super) fn is_gng_scaffolding(path: &str) -> bool {
    const GENERATED: [&str; 7] = [
        ".conductor/",
        ".gng/",
        ".gng.json",
        ".gngignore",
        ".mcp.json",
        ".claude/",
        "CLAUDE.md",
    ];
    // Build artifacts are not gng's, but they are just as meaningless a conflict: two
    // agents that both ran the code both produce __pycache__/. In a well-configured repo
    // these are gitignored and never reach us; this list covers the ones that aren't.
    // Heuristic by necessity — it cannot be exhaustive across every ecosystem.
    const ARTIFACTS: [&str; 9] = [
        "__pycache__/",
        "node_modules/",
        "target/",
        "dist/",
        ".venv/",
        ".pytest_cache/",
        ".mypy_cache/",
        ".ruff_cache/",
        ".DS_Store",
    ];
    let p = path.trim_start_matches("./");
    GENERATED
        .iter()
        .chain(ARTIFACTS.iter())
        .any(|g| p == *g || p.starts_with(g) || p.contains(&format!("/{g}")))
}

fn agent_touched_files(worktree: &str, branch: &str, base: &str) -> Vec<String> {
    let mut files = std::collections::BTreeSet::new();
    if let Ok(o) = Command::new("git")
        .args([
            "-C",
            worktree,
            "diff",
            "--name-only",
            &format!("{base}...{branch}"),
        ])
        .output()
    {
        for l in String::from_utf8_lossy(&o.stdout).lines() {
            let l = l.trim();
            if !l.is_empty() && !is_gng_scaffolding(l) {
                files.insert(l.to_string());
            }
        }
    }
    if let Ok(o) = Command::new("git")
        .args(["-C", worktree, "status", "--porcelain"])
        .output()
    {
        for l in String::from_utf8_lossy(&o.stdout).lines() {
            let path = l.get(3..).unwrap_or("").trim();
            if !path.is_empty() && !is_gng_scaffolding(path) {
                files.insert(path.to_string());
            }
        }
    }
    files.into_iter().collect()
}

/// Scan all agents for file-overlap conflicts; escalate each (kind `conflict`,
/// which pauses the involved agents) and return them. Idempotent — an agent
/// already flagged for a conflict isn't re-escalated.
fn conflict_scan(repo: &Path, agents: &[AgentRec]) -> Vec<super::master::Conflict> {
    let base = super::default_base_branch(repo);
    let agent_files: Vec<(String, Vec<String>)> = agents
        .iter()
        .map(|a| {
            (
                a.window.clone(),
                agent_touched_files(&a.worktree, &a.branch, &base),
            )
        })
        .collect();
    let conflicts = super::master::detect_conflicts(&agent_files);
    let existing = super::master::load_escalations(repo);
    for c in &conflicts {
        let q = format!(
            "conflict: agents '{}' and '{}' are both editing {}",
            c.agents.0,
            c.agents.1,
            c.files.join(", ")
        );
        // First time we see this pair, open a conflict thread in the group chat
        // so you (and the agents) can resolve it; the agents are then paused.
        let already = existing
            .iter()
            .any(|e| (e.agent == c.agents.0 || e.agent == c.agents.1) && e.kind == "conflict");
        if !already {
            let _ = super::chat::append_message(
                repo,
                &super::chat::new_message("system", "all", "conflict", &q, None),
            );
        }
        for w in [&c.agents.0, &c.agents.1] {
            if existing
                .iter()
                .any(|e| e.agent == *w && e.kind == "conflict")
            {
                continue;
            }
            let _ = super::master::push_escalation(
                repo,
                super::master::new_escalation(w, "conflict", &q, None, None),
            );
        }
        super::master::log_decision(
            repo,
            &format!(
                "conflict {} x {} — {}",
                c.agents.0,
                c.agents.1,
                c.files.join(",")
            ),
        );
    }
    conflicts
}

/// One periodic supervision pass over all live, non-paused agents (the tmux
/// poll channel). The structured socket channel triggers the same
/// `decide_and_act` on demand.
fn supervise_pass(repo: &Path, session: &str, agents: &[AgentRec]) {
    use super::master;
    let live = live_windows(session);
    let threshold = master::confidence_threshold();
    let squad_default = master::squad_mode(repo);
    // Conflict guard runs first: agents editing the same files get a conflict
    // escalation, which (like any open escalation) pauses them in decide_and_act
    // so the master never auto-drives a collision.
    conflict_scan(repo, agents);
    for a in agents {
        if !live.contains(&a.window) {
            continue;
        }
        decide_and_act(repo, session, a, squad_default, threshold);
    }
}

/// Capture one agent's pane, decide via the master engine, and act (auto-respond
/// or escalate). Shared by the tmux poll loop and the socket event handler.
fn decide_and_act(
    repo: &Path,
    session: &str,
    a: &AgentRec,
    squad_default: super::master::Mode,
    threshold: f64,
) {
    use super::master;
    // Already surfaced to the human (question / permission / conflict) and
    // waiting — don't re-process until it's resolved, so we never spam the
    // inbox or re-drive a paused agent.
    if master::load_escalations(repo)
        .iter()
        .any(|e| e.agent == a.window)
    {
        return;
    }
    let pane = match capture_pane(session, &a.window) {
        Some(p) => p,
        None => return,
    };
    let state = master::detect_pane_state(&pane);
    if state == master::PaneState::Working {
        return;
    }
    let mode = master::effective_mode(squad_default, master::agent_mode(repo, &a.window));
    // The brain is consulted only for ambiguous free-text questions in master
    // mode — risk-floor and permission cases never reach it.
    let brain = match (&mode, &state) {
        (master::Mode::Master, master::PaneState::AwaitingInput(q))
            if master::classify_prompt(q) == master::Decision::AskBrain =>
        {
            master::ask_brain(q, &format!("agent task: {}\nbranch: {}", a.title, a.branch))
        }
        _ => None,
    };
    match master::supervise(&state, mode, brain, threshold) {
        master::Outcome::Ignore => {}
        master::Outcome::AutoRespond(text) => {
            for cmd in send_keys_cmds(session, &[a.window.clone()], &text) {
                let _ = tmux(&cmd);
            }
            master::log_decision(repo, &format!("auto-respond [{}] {}", a.window, text));
        }
        master::Outcome::Escalate {
            question,
            suggested,
            confidence,
        } => {
            let kind = match state {
                master::PaneState::AwaitingPermission(_) => "permission",
                _ => "question",
            };
            let _ = master::push_escalation(
                repo,
                master::new_escalation(&a.window, kind, &question, suggested, confidence),
            );
            master::log_decision(repo, &format!("escalate [{}] {}", a.window, question));
        }
    }
}

/// Bind the per-squad event socket and handle hook events: each event triggers
/// an immediate `decide_and_act` for that agent (push channel; the tmux poll is
/// the fallback). Spawns a thread; returns immediately.
fn spawn_event_server(repo: std::path::PathBuf, session: String, agents: Vec<AgentRec>) {
    use super::master;
    let sock = master::event_socket(&session);
    let _ = std::fs::remove_file(&sock);
    if let Some(p) = sock.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let listener = match std::os::unix::net::UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("master: event socket unavailable ({e}) — using tmux poll only");
            return;
        }
    };
    std::thread::spawn(move || {
        use std::io::BufRead;
        let threshold = master::confidence_threshold();
        for stream in listener.incoming() {
            let stream = match stream {
                Ok(s) => s,
                Err(_) => continue,
            };
            for line in std::io::BufReader::new(stream)
                .lines()
                .map_while(Result::ok)
            {
                let ev = match master::parse_hook_event(&line) {
                    Some(e) => e,
                    None => continue,
                };
                let agent = match agents.iter().find(|a| a.window == ev.agent) {
                    Some(a) => a,
                    None => continue,
                };
                let paused = master::load_escalations(&repo)
                    .iter()
                    .any(|e| e.agent == ev.agent && e.kind == "conflict");
                if paused {
                    continue;
                }
                let squad_default = master::squad_mode(&repo);
                decide_and_act(&repo, &session, agent, squad_default, threshold);
            }
        }
    });
}

/// Write Claude Code hook config into an agent worktree so its prompts/stops
/// notify the master event socket. Merges into `settings.local.json`; idempotent.
fn write_agent_hooks(worktree: &Path, session: &str, window: &str) -> Result<()> {
    let dir = worktree.join(".claude");
    std::fs::create_dir_all(&dir)?;
    let gng = crate::hooks::gng_exe_for_hook();
    let cmd = |kind: &str| {
        serde_json::json!({
            "hooks": [{
                "type": "command",
                "command": format!("{gng} squad _hook --session {session} --agent {window} --kind {kind}"),
            }],
        })
    };
    let path = dir.join("settings.local.json");
    let mut settings: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    settings["hooks"] = serde_json::json!({
        "PreToolUse": [cmd("pretooluse")],
        "Notification": [cmd("notification")],
        "Stop": [cmd("stop")],
    });
    std::fs::write(&path, serde_json::to_string_pretty(&settings)?)?;
    Ok(())
}

/// Force-MCP: configure the gng MCP server in an agent worktree and auto-trust
/// it, so every member uses the `code_*` graph tools (token savings + graph
/// navigation) instead of raw file reads. Writes `<worktree>/.mcp.json` and sets
/// `enableAllProjectMcpServers` in settings.local.json (merge, no clobber).
/// The main repository root for a (possibly linked) git worktree. For a squad
/// worktree nested under `<repo>/.conductor/worktrees/<window>` this returns `<repo>`.
pub(crate) fn parent_repo_root(worktree: &Path) -> Option<std::path::PathBuf> {
    let wt = worktree.to_str()?;
    let out = Command::new("git")
        .args(["-C", wt, "rev-parse", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let common = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if common.is_empty() {
        return None;
    }
    let common_path = if Path::new(&common).is_absolute() {
        std::path::PathBuf::from(common)
    } else {
        worktree.join(common)
    };
    let canon = common_path.canonicalize().unwrap_or(common_path);
    // `--git-common-dir` points at the main repo's `.git`; its parent is the repo root.
    canon.parent().map(|r| r.to_path_buf())
}

/// Memory/config scope shared by every squad agent = the parent repo's directory name.
/// Each agent's MCP server otherwise scopes memory to its own worktree name, isolating it.
fn shared_memory_scope(worktree: &Path) -> Option<String> {
    let root = parent_repo_root(worktree)?;
    root.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
}

/// Set the agent worktree's branch to track the parent repo's current branch as
/// upstream, so each agent starts from — and can `git pull` — the latest parent
/// state. `git worktree add -b` already based the branch on the parent's current
/// HEAD; this makes the tracking relationship explicit. Non-fatal on any error.
fn set_worktree_upstream(repo: &Path, worktree: &str, branch: &str) {
    let parent_branch = match Command::new("git")
        .args([
            "-C",
            repo.to_str().unwrap_or("."),
            "rev-parse",
            "--abbrev-ref",
            "HEAD",
        ])
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => return,
    };
    if parent_branch.is_empty() || parent_branch == "HEAD" {
        return;
    }
    let _ = Command::new("git")
        .args([
            "-C",
            worktree,
            "branch",
            &format!("--set-upstream-to={parent_branch}"),
            branch,
        ])
        .output();
}

/// How many members one agent may add, from `.conductor/budget.json`
/// (`max_members_per_agent`). Default 5; 0 means unlimited.
/// Hard ceiling on total squad members, from `.conductor/budget.json`
/// (`max_members`). Default 20; 0 means unlimited. Applies to every add
/// (human and agent) as a runaway safety limit.
fn max_total_members(repo: &Path) -> u64 {
    std::fs::read_to_string(repo.join(".conductor").join("budget.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("max_members").and_then(|n| n.as_u64()))
        .unwrap_or(20)
}

fn max_members_per_agent(repo: &Path) -> u64 {
    std::fs::read_to_string(repo.join(".conductor").join("budget.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("max_members_per_agent").and_then(|n| n.as_u64()))
        .unwrap_or(5)
}

/// How many members `inviter` has already added (`.conductor/invites.json`).
fn invite_count(repo: &Path, inviter: &str) -> u64 {
    std::fs::read_to_string(repo.join(".conductor").join("invites.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get(inviter).and_then(|n| n.as_u64()))
        .unwrap_or(0)
}

/// Record that `inviter` added a member (increments its counter).
fn record_invite(repo: &Path, inviter: &str) {
    let path = repo.join(".conductor").join("invites.json");
    let mut map: serde_json::Map<String, serde_json::Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let n = map.get(inviter).and_then(|v| v.as_u64()).unwrap_or(0) + 1;
    map.insert(inviter.to_string(), serde_json::json!(n));
    let _ = std::fs::write(&path, serde_json::Value::Object(map).to_string());
}

pub fn write_force_mcp(worktree: &Path) -> Result<()> {
    let gng = crate::hooks::gng_exe_clean();
    let mut ganglia = serde_json::json!({
        "command": gng,
        "args": ["mcp", "-p", worktree.display().to_string()],
    });
    // Share gng memory + code graph across all squad agents. Memory is scoped to
    // the parent repo's *name* (GNG_MEMORY_SCOPE); the code graph is scoped to the
    // parent repo's *path* (GNG_GRAPH_SCOPE) so every agent attaches to the one
    // already-indexed base graph read-only instead of re-indexing the ~identical
    // worktree — index once, reuse across the squad (see backend::shared_graph_root).
    let mut env = serde_json::Map::new();
    if let Some(scope) = shared_memory_scope(worktree) {
        env.insert("GNG_MEMORY_SCOPE".into(), serde_json::json!(scope));
    }
    if let Some(root) = parent_repo_root(worktree) {
        env.insert(
            "GNG_GRAPH_SCOPE".into(),
            serde_json::json!(root.display().to_string()),
        );
    }
    if !env.is_empty() {
        ganglia["env"] = serde_json::Value::Object(env);
    }
    let mcp = serde_json::json!({
        "mcpServers": { "ganglia": ganglia }
    });
    std::fs::write(
        worktree.join(".mcp.json"),
        serde_json::to_string_pretty(&mcp)?,
    )?;
    let dir = worktree.join(".claude");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("settings.local.json");
    let mut settings: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    settings["enableAllProjectMcpServers"] = serde_json::Value::Bool(true);
    std::fs::write(&path, serde_json::to_string_pretty(&settings)?)?;
    // A CLAUDE.md so each agent uses the code_* MCP tools (token savings + graph
    // navigation) instead of raw file reads — same content `gng init` writes.
    let claude_md = worktree.join("CLAUDE.md");
    if !claude_md.exists() {
        let _ = std::fs::write(&claude_md, crate::get_claude_md_content());
    }
    Ok(())
}

/// Ensure `.conductor/` (squad state + the nested agent worktrees) is excluded
/// from the parent repo's git AND gng indexing — so agent worktrees living under
/// `.conductor/worktrees/` never pollute `git status` or the parent's code graph.
/// Idempotent: appends the entry only when absent. Best-effort.
pub(crate) fn ensure_conductor_ignored(repo: &Path) {
    for name in [".gitignore", ".gngignore"] {
        let path = repo.join(name);
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if current.lines().any(|l| {
            let t = l.trim();
            t == ".conductor" || t == ".conductor/"
        }) {
            continue;
        }
        let mut next = current;
        if !next.is_empty() && !next.ends_with('\n') {
            next.push('\n');
        }
        next.push_str(".conductor/\n");
        let _ = std::fs::write(&path, next);
    }
}

/// Initialize a fresh agent worktree for gng AT BIRTH: create its `.gng.json`
/// (`ProjectConfig::load_or_create`) and EAGERLY index its tree so the agent's
/// `code_*` MCP tools work immediately instead of waiting for a lazy first-call
/// index. Returns the node count. Each worktree gets its own graph (per-path via
/// `resolve_cozo_path`). Call after `write_force_mcp`. Best-effort at call sites.
pub(crate) async fn init_worktree_graph(worktree: &Path) -> Result<usize> {
    let pc = crate::project::ProjectConfig::load_or_create(worktree).await?;
    let config = crate::config::Config {
        watch_path: worktree.to_path_buf(),
        redis_host: pc.redis_host.clone(),
        redis_port: pc.redis_port,
        graph_name: pc.graph_name.clone(),
        flush_interval_ms: 1000,
        exclude_patterns: pc.exclude_paths.clone(),
    };
    // Reuse the base repo's already-built graph instead of re-parsing every file
    // in each worktree (N agents were each full-indexing the same code). Graph
    // node paths are project-relative, so the base graph is valid for a worktree;
    // we copy the base graph + its change-detection state, then quick_index only
    // reconciles the diff. Best-effort: on any failure we fall through to a full
    // index (the prior behavior), so this is a pure optimization.
    if pc.backend == "cozo" {
        seed_worktree_graph_from_base(worktree);
    }
    let store = crate::backend::open_store(&pc.backend, worktree, &config).await?;
    let n = crate::watcher::quick_index(&config, store).await?;
    Ok(n)
}

/// The main repo a linked worktree belongs to (its `git --git-common-dir` is
/// `<base>/.git`), or None if this isn't a linked worktree.
fn base_repo_of_worktree(worktree: &Path) -> Option<std::path::PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let common = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if common.is_empty() {
        return None;
    }
    let base = std::path::Path::new(&common).parent()?.to_path_buf();
    // A non-linked repo's common dir IS the worktree's own .git — skip those.
    if base == worktree {
        return None;
    }
    Some(base)
}

/// Copy the base repo's cozo graph + index_state into a fresh worktree's cache
/// dir so quick_index reconciles only the diff. No-op if the worktree already
/// has a populated graph or the base has none.
fn seed_worktree_graph_from_base(worktree: &Path) {
    let dst = crate::backend::resolve_cozo_path(worktree);
    // Already initialized? (a non-empty graph.cozo exists) → nothing to seed.
    if std::fs::metadata(&dst)
        .map(|m| m.len() > 0)
        .unwrap_or(false)
    {
        return;
    }
    let Some(base) = base_repo_of_worktree(worktree) else {
        return;
    };
    let src = crate::backend::resolve_cozo_path(&base);
    if !std::fs::metadata(&src)
        .map(|m| m.len() > 0)
        .unwrap_or(false)
    {
        return; // base has no graph to reuse
    }
    let (Some(src_dir), Some(dst_dir)) = (src.parent(), dst.parent()) else {
        return;
    };
    if copy_graph_dir(src_dir, dst_dir) {
        eprintln!("  reusing base graph (no full re-index for this worktree)");
    }
}

/// Copy graph.cozo (+ WAL/SHM sidecars) and index_state.json from one cozo cache
/// dir to another. Returns true iff the graph file itself was copied. Pure I/O —
/// no git, no env, no path resolution — so it is unit-testable in isolation.
fn copy_graph_dir(src_dir: &Path, dst_dir: &Path) -> bool {
    if std::fs::create_dir_all(dst_dir).is_err() {
        return false;
    }
    let mut copied_graph = false;
    for suffix in ["", "-wal", "-shm"] {
        let name = format!("graph.cozo{suffix}");
        let s = src_dir.join(&name);
        if s.exists() && std::fs::copy(&s, dst_dir.join(&name)).is_ok() && suffix.is_empty() {
            copied_graph = true;
        }
    }
    if !copied_graph {
        return false;
    }
    let _ = std::fs::copy(
        src_dir.join("index_state.json"),
        dst_dir.join("index_state.json"),
    );
    true
}

/// Resolve an agent spec (index | window) to its window, send `text` to its
/// pane, and clear its pending escalation. Returns the resolved window name.
fn deliver_to_agent(
    repo: &Path,
    session: &str,
    agents: &[AgentRec],
    spec: &str,
    text: &str,
) -> Result<String> {
    let w = resolve_targets(agents, spec)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no agent matched '{spec}'"))?;
    for cmd in send_keys_cmds(session, &[w.clone()], text) {
        let _ = tmux(&cmd);
    }
    let _ = super::master::resolve_escalation(repo, &w)?;
    Ok(w)
}

/// Recommend a skill (one of the shipped prompt-components) for an agent from
/// its task. PURE. Local fallback for `/skills/recommend` — keyword match so it
/// works with no memory-server running.
pub fn recommend_skill(task: &str) -> &'static str {
    let t = task.to_ascii_lowercase();
    let has = |k: &str| t.contains(k);
    if has("test") {
        "write_tests"
    } else if has("refactor") {
        "refactor_safely"
    } else if has("fix") || has("bug") || has("error") {
        "fix_bug"
    } else if has("document") || has("docs") || has("doc ") {
        "document_function"
    } else if has("review") {
        "review_diff"
    } else if has("migrate") || has("upgrade") || has("rename") {
        "migrate_callers"
    } else if has("dead") || has("unused") {
        "audit_dead_code"
    } else if has("impact") || has("pr ") {
        "summarize_pr_impact"
    } else {
        "explain_function"
    }
}

/// The skill recorded for an agent (by window) in swarm.json, if any.
fn read_agent_skill(repo: &Path, window: &str) -> Option<String> {
    let raw = std::fs::read_to_string(repo.join(".conductor").join("swarm.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    v.get("agents")?
        .as_array()?
        .iter()
        .find(|a| a.get("window").and_then(|w| w.as_str()) == Some(window))
        .and_then(|a| a.get("skill"))
        .and_then(|s| s.as_str())
        .map(str::to_string)
}

/// Record a skill for an agent (by window) into swarm.json. Best-effort merge.
fn set_agent_skill(repo: &Path, window: &str, skill: &str) -> Result<()> {
    let p = repo.join(".conductor").join("swarm.json");
    let mut v: serde_json::Value = std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .ok_or_else(|| anyhow!("no swarm.json"))?;
    if let Some(arr) = v.get_mut("agents").and_then(|a| a.as_array_mut()) {
        for a in arr.iter_mut() {
            if a.get("window").and_then(|w| w.as_str()) == Some(window) {
                a["skill"] = serde_json::Value::String(skill.to_string());
            }
        }
    }
    std::fs::write(&p, serde_json::to_string_pretty(&v)?)?;
    Ok(())
}

/// Drop an agent from swarm.json — used after a merge+retire so the roster
/// stops listing it. `window` is the identity `load_agents` exposes, i.e.
/// `slugify(title)`, so we match on that (NOT the raw `window` json field).
/// Best-effort; a no-op if swarm.json is absent.
/// Mark an agent as merged into `target`, keeping its record. The worktree and
/// branch are retired separately; this leaves a tombstone the roster can badge.
pub(crate) fn mark_merged(repo: &Path, window: &str, target: &str) -> Result<()> {
    let p = repo.join(".conductor").join("swarm.json");
    let Some(mut v) = std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
    else {
        return Ok(());
    };
    if let Some(arr) = v.get_mut("agents").and_then(|a| a.as_array_mut()) {
        for a in arr.iter_mut() {
            let title = a.get("title").and_then(|s| s.as_str()).unwrap_or("");
            if super::slugify(title) == window
                && let Some(obj) = a.as_object_mut()
            {
                obj.insert("merged_into".into(), serde_json::Value::from(target));
            }
        }
    }
    std::fs::write(&p, serde_json::to_string_pretty(&v)?)?;
    Ok(())
}

pub(crate) fn remove_agent(repo: &Path, window: &str) -> Result<()> {
    let p = repo.join(".conductor").join("swarm.json");
    let Some(mut v) = std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
    else {
        return Ok(());
    };
    if let Some(arr) = v.get_mut("agents").and_then(|a| a.as_array_mut()) {
        arr.retain(|a| {
            let title = a.get("title").and_then(|s| s.as_str()).unwrap_or("");
            super::slugify(title) != window
        });
    }
    std::fs::write(&p, serde_json::to_string_pretty(&v)?)?;
    Ok(())
}

/// Agent-facing: recommend (and optionally record) a skill for the calling
/// agent's task. `action` = "recommend" | "add".
pub fn agent_skill(worktree: &Path, action: &str, task: &str) -> Result<String> {
    let skill = recommend_skill(task);
    if action == "add"
        && let Some((main_repo, window)) = super::chat::squad_identity(worktree)
    {
        let _ = set_agent_skill(&main_repo, &window, skill);
    }
    Ok(format!("skill: {skill}"))
}

/// An agent's current task from its worktree `.conductor/status.json` (written
/// by swarm_run). None if absent/unreadable.
fn read_status_task(worktree: &str) -> Option<String> {
    let p = Path::new(worktree).join(".conductor").join("status.json");
    let raw = std::fs::read_to_string(p).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    v.get("task").and_then(|t| t.as_str()).map(str::to_string)
}

pub async fn run(cmd: SquadCmd, repo: &Path) -> Result<()> {
    // ls/merge/kill work without a multiplexer (status, git-only, cleanup);
    // everything else drives one and fails confusingly when none exists.
    match &cmd {
        SquadCmd::Ls { .. }
        | SquadCmd::Run { .. }
        | SquadCmd::Merge { .. }
        | SquadCmd::Kill { .. } => {}
        // master status/stop, inbox and mode only read/write state — no mux.
        SquadCmd::Master { .. }
        | SquadCmd::Inbox
        | SquadCmd::Mode { .. }
        | SquadCmd::Conflicts
        | SquadCmd::Post { .. }
        | SquadCmd::Broadcast { .. }
        | SquadCmd::Chat { .. }
        | SquadCmd::Roster
        | SquadCmd::Add { .. }
        | SquadCmd::Tui
        | SquadCmd::Hook { .. }
        | SquadCmd::Checkpoints { .. }
        | SquadCmd::Restore { .. } => {}
        _ => {
            require_mux()?;
        }
    }
    match cmd {
        SquadCmd::Tui => {
            return super::squad_tui::run(repo).await;
        }
        SquadCmd::New {
            feature,
            agents,
            agent,
            yolo,
            master,
            no_launch,
            base,
            yes,
        } => {
            validate_feature(&feature)?;
            // A squad whose session died (reboot, killed tmux) resumes
            // instead of being silently replaced by the new feature —
            // `gng squad kill` clears it for a genuinely fresh start.
            if let Ok((session, existing)) = load_agents(repo) {
                let alive = match detect_mux() {
                    Mux::Tmux => session_alive(&session),
                    Mux::Zellij => zellij_alive(&session),
                };
                if !existing.is_empty() && !alive {
                    let stale: Vec<std::path::PathBuf> = discover_conductor_worktrees(repo)
                        .into_iter()
                        .map(|(p, _)| p)
                        .collect();
                    if !stale.is_empty()
                        && squad_preflight::prompt_cleanup_dead_squad(repo, &stale, yes)?
                    {
                        println!(
                            "Cleaned up {} stale worktree(s) — starting fresh.",
                            stale.len()
                        );
                    } else {
                        println!(
                            "Found an existing squad ({} agent(s)) with no live session — resuming it.",
                            existing.len()
                        );
                        println!(
                            "For a fresh squad for \"{feature}\": gng squad kill, then gng squad new again."
                        );
                        return Box::pin(run(SquadCmd::Resume { yolo }, repo)).await;
                    }
                }
            }
            let preflight = match squad_preflight::preflight(
                repo,
                &squad_preflight::PreflightOpts {
                    assume_yes: yes,
                    base: base.clone(),
                },
            ) {
                Ok(pf) => pf,
                Err(e) => {
                    eprintln!("squad: cannot start here — {e}");
                    return Ok(());
                }
            };
            println!(
                "Basing agents on {} ({})",
                preflight.base_branch,
                &preflight.base_sha[..preflight.base_sha.len().min(12)]
            );
            for w in &preflight.warnings {
                println!("  warning: {w}");
            }
            let base_sha = preflight.base_sha.clone();
            prepare_yolo(yolo)?;
            require_backend(repo)?;
            println!("Decomposing \"{feature}\" into agent tasks\u{2026}");
            println!("  Indexing project\u{2026}");
            // Hide the raw reindex logs during `squad new` — the lines above are the
            // user-facing progress; the indexer's chatter is noise here.
            crate::watcher::set_quiet_progress(true);
            // "auto" → master decides the count (cap 6); else the requested number.
            let agent_cap = if agents.trim().eq_ignore_ascii_case("auto") {
                6
            } else {
                agents.trim().parse::<usize>().unwrap_or(4)
            }
            .max(1);

            // Tier agent caps — dormant behind the license enforcement flag (GL_ENFORCE_LICENSE).
            // When enforcement is OFF (the default, "free for now") the requested count is untouched.
            let agent_cap = if crate::license::enforcement_enabled() {
                let tier = crate::license::LicenseCache::load().tier;
                let cap = tier_agent_cap(&tier);
                if agent_cap > cap {
                    println!(
                        "note: your plan ({tier:?}) allows {cap} agents — capping. Upgrade for more."
                    );
                    cap
                } else {
                    agent_cap
                }
            } else {
                agent_cap
            };
            let _tty = squad_preflight::stdio_is_tty();
            let _mux_ok = bin_exists("tmux")
                || bin_exists("zellij")
                || std::env::var("TMUX")
                    .map(|v| !v.is_empty())
                    .unwrap_or(false)
                || std::env::var("ZELLIJ")
                    .map(|v| !v.is_empty())
                    .unwrap_or(false);
            if !no_launch && !_tty {
                println!("{}", squad_preflight::no_tty_notice());
            } else if !no_launch && !_mux_ok {
                println!(
                    "no tmux/zellij found — members created; install one and run `gng squad resume`."
                );
            }
            let no_launch = no_launch || !_tty || !_mux_ok;
            if no_launch {
                // Non-interactive caller (the extension): create worktrees +
                // members, no mux session — avoids a zellij/tmux TTY panic.
                let out =
                    super::swarm_run(repo, &feature, agent_cap, false, &agent, &base_sha).await?;
                println!("{out}");
                println!(
                    "\nMembers created. Start them with: gng squad run   (headless)\n\
                     or, for an interactive multiplexer session: gng squad resume"
                );
            } else {
                match detect_mux() {
                    Mux::Tmux => {
                        let out =
                            super::swarm_run(repo, &feature, agent_cap, true, &agent, &base_sha)
                                .await?;
                        println!("{out}");
                        println!(
                            "\nNext: gng squad ls · gng squad grid · gng squad send all \"continue\""
                        );
                    }
                    Mux::Zellij => {
                        // build worktrees + swarm.json without launching tmux, then open zellij
                        let out =
                            super::swarm_run(repo, &feature, agent_cap, false, &agent, &base_sha)
                                .await?;
                        println!("{out}");
                        let (session, agents) = load_agents(repo)?;
                        zellij_launch(repo, &session, &agents, false)?;
                    }
                }
            }
            if master {
                let _ = super::master::set_squad_mode(repo, super::master::Mode::Master);
                println!("Squad started in master mode — supervise with: gng squad master start");
            }
        }
        SquadCmd::Run { agent, message } => {
            let (_session, agents) = load_agents(repo)?;
            if agents.is_empty() {
                return Err(anyhow!(
                    "no squad here yet — create one with: gng squad new \"<feature>\""
                ));
            }
            let windows = resolve_targets(&agents, &agent)?;
            let mut started: Vec<String> = Vec::new();
            let mut skipped: Vec<String> = Vec::new();
            let mut failed: Vec<String> = Vec::new();
            for w in &windows {
                // A live agent cannot be messaged this way: run_agent spawns a process, so
                // "sending" to a running agent would fork a second one. Skipping is honest;
                // delivering to a live agent needs the multiplexer path.
                if squad_launch::agent_alive(repo, w) {
                    skipped.push(w.clone());
                    continue;
                }
                match squad_launch::run_agent(repo, w, message.as_deref()) {
                    Ok(()) => started.push(w.clone()),
                    Err(e) => failed.push(format!("{w}: {e}")),
                }
            }
            for f in &failed {
                eprintln!("  ✗ {f}");
            }
            if !skipped.is_empty() {
                if message.is_some() {
                    println!(
                        "Still running, NOT messaged (a live agent can only be reached from \
                         an attached session): {}",
                        skipped.join(", ")
                    );
                } else {
                    println!("Already running, left alone: {}", skipped.join(", "));
                }
            }
            // Every target was already up. That is the caller's intent satisfied,
            // not a failure — only a genuine spawn failure is an error.
            if started.is_empty() && failed.is_empty() {
                println!(
                    "Nothing to start — all {} agent(s) already running.",
                    skipped.len()
                );
                return Ok(());
            }
            if started.is_empty() {
                return Err(anyhow!(
                    "started 0 of {} agent(s): {}",
                    windows.len(),
                    failed.join("; ")
                ));
            }
            println!(
                "Started {} of {} agent(s) headlessly: {}",
                started.len(),
                windows.len(),
                started.join(", ")
            );
            println!("Logs: .conductor/agents/<window>.log — status: gng squad ls");
        }
        SquadCmd::Ls { json } => {
            let loaded = match load_agents(repo) {
                Ok(x) => x,
                Err(e) if e.to_string().starts_with("no .conductor/swarm.json") => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({"session": null, "live": false, "agents": []})
                        );
                    } else {
                        println!("No squad in this repo.");
                        println!("Start one: gng squad new \"<feature>\"");
                    }
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            let (session, agents) = loaded;
            if agents.is_empty() {
                // No squad (removed/killed, or never created) — say so instead of
                // rendering the derived session slot + resume hints.
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"session": null, "live": false, "agents": []})
                    );
                } else {
                    print!("{}", render_ls(&session, false, &[]));
                }
                return Ok(());
            }
            let alive = session_alive(&session);
            // Merge base for real work-state (merged / ahead) — the repo's true
            // default branch, not a hardcoded "main".
            let base = super::default_base_branch(repo);
            // Per-agent liveness: a session can be up while an agent's window
            // died (backend crashed or exited) — that agent is dead, not working.
            let windows = if alive && detect_mux() == Mux::Tmux {
                live_windows(&session)
            } else {
                Vec::new()
            };
            let window_dead =
                |a: &AgentRec| alive && !windows.is_empty() && !windows.contains(&a.window);
            if json {
                let rows: Vec<_> = agents
                    .iter()
                    .map(|a| {
                        serde_json::json!({
                            "branch": a.branch, "worktree": a.worktree, "title": a.title,
                            "window": a.window,
                            "live": alive && !window_dead(a),
                            "merged_into": a.merged_into,
                            "status": if a.merged_into.is_some() { "merged" }
                                      else if window_dead(a) { "dead" }
                                      else if worktree_dirty(&a.worktree) { "review" }
                                      else { "running" },
                            "git_status": worktree_status(&a.worktree, &a.branch, &base).to_string(),
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "session": session, "live": alive, "agents": rows
                    }))?
                );
            } else {
                let rows: Vec<LsRow> = agents
                    .iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let status = if a.merged_into.is_some() {
                            // its worktree is gone — liveness says nothing useful
                            "merged"
                        } else if !alive {
                            "stopped"
                        } else if window_dead(a) {
                            "dead"
                        } else if worktree_dirty(&a.worktree) {
                            "review"
                        } else {
                            "working"
                        };
                        LsRow {
                            idx: i + 1,
                            status,
                            title: a.title.clone(),
                            branch: a.branch.clone(),
                            git: worktree_status(&a.worktree, &a.branch, &base).to_string(),
                            changes: worktree_changes(&a.worktree),
                        }
                    })
                    .collect();
                print!("{}", render_ls(&session, alive, &rows));
                let pending = super::master::load_escalations(repo);
                if !pending.is_empty() {
                    println!(
                        "  \u{26a0} {} escalation(s) awaiting you — gng squad inbox",
                        pending.len()
                    );
                }
                if rows.iter().any(|r| r.status == "dead") {
                    println!("dead agent(s) detected — restore them: gng squad resume");
                } else if !alive {
                    println!("Session is down — gng squad resume brings it back.");
                }
            }
        }
        SquadCmd::Attach => {
            if !squad_preflight::stdio_is_tty() {
                println!("{}", squad_preflight::no_tty_notice());
                return Ok(());
            }
            let (session, agents) = load_agents(repo)?;
            if !session_alive(&session) {
                if detect_mux() == Mux::Zellij {
                    // zellij can't start headless — opening the layout *is* the attach
                    return zellij_launch(repo, &session, &agents, true);
                }
                ensure_running(&session, repo, &agents)?;
            }
            mux_attach(&session)?;
        }
        SquadCmd::Switch => {
            let (session, agents) = load_agents(repo)?;
            match detect_mux() {
                Mux::Tmux => {
                    // A killed tmux session resumes here just like attach/grid.
                    if ensure_running(&session, repo, &agents)? {
                        println!("Squad '{session}' was not running — started it first.");
                    }
                    tmux(&["choose-tree".into(), "-s".into(), "-t".into(), session])?;
                }
                Mux::Zellij => {
                    mux_attach(&session)?;
                }
            }
        }
        SquadCmd::Grid => {
            if !squad_preflight::stdio_is_tty() {
                println!("{}", squad_preflight::no_tty_notice());
                return Ok(());
            }
            let (session, agents) = load_agents(repo)?;
            match detect_mux() {
                Mux::Tmux => {
                    ensure_running(&session, repo, &agents)?;
                    do_grid(&session, &agents)?;
                    println!(
                        "Grid ready \u{2014} {} agents tiled in one window, broadcast typing ON.",
                        agents.len()
                    );
                    println!(
                        "Type once \u{2192} every agent gets it. Toggle off: Ctrl-b : setw synchronize-panes off"
                    );
                    if !inside_tmux() {
                        let _ = tmux(&["attach".into(), "-t".into(), session]);
                    }
                }
                Mux::Zellij => {
                    // a zellij layout already tiles every agent into one tab
                    zellij_launch(repo, &session, &agents, true)?;
                }
            }
        }
        SquadCmd::Send { targets, message } => {
            let (session, agents) = load_agents(repo)?;
            let msg = message.join(" ");
            match detect_mux() {
                Mux::Tmux => {
                    let windows = resolve_targets(&agents, &targets)?;
                    if ensure_running(&session, repo, &agents)? {
                        println!("Squad '{session}' was not running — started it first.");
                    }
                    for c in send_keys_cmds(&session, &windows, &msg) {
                        tmux(&c).map_err(|e| anyhow!("send failed (is the session up?): {e}"))?;
                    }
                    println!("Sent to {} agent(s): {}", windows.len(), windows.join(", "));
                }
                Mux::Zellij => {
                    if !targets.eq_ignore_ascii_case("all") {
                        return Err(anyhow!(
                            "zellij can only broadcast to all agents — use: gng squad send all \"{msg}\" (per-agent targeting needs tmux)"
                        ));
                    }
                    if !zellij_alive(&session) {
                        return Err(anyhow!(
                            "zellij session '{session}' isn't running — open it first: gng squad resume"
                        ));
                    }
                    zellij_send_all(&session, agents.len(), &msg)?;
                    println!("Broadcast to {} agent(s) on zellij.", agents.len());
                }
            }
        }
        SquadCmd::Resume { yolo } => {
            prepare_yolo(yolo)?;
            let (session, mut agents) = load_agents(repo)?;
            if agents.is_empty() {
                // Records lost (hard kill/crash) but the worktrees may survive on
                // disk — reconstruct the roster from them and relaunch each agent's
                // last conversation (claude --continue) in its worktree.
                let recovered = roster_from_worktrees(&discover_conductor_worktrees(repo));
                if recovered.is_empty() {
                    return Err(anyhow!(
                        "no agents in swarm.json and no worktrees under .conductor/worktrees to recover — start one: gng squad new \"<feature>\""
                    ));
                }
                println!(
                    "Recovered {} agent(s) from surviving worktrees (swarm.json had no records).",
                    recovered.len()
                );
                agents = recovered;
            }
            if session_alive(&session) {
                if detect_mux() == Mux::Tmux {
                    // The session can be up while individual agent windows died
                    // (backend crashed/exited) — restore just those.
                    let windows = live_windows(&session);
                    let missing: Vec<&AgentRec> = agents
                        .iter()
                        .filter(|a| !windows.contains(&a.window))
                        .collect();
                    if !missing.is_empty() {
                        let backend = require_backend(repo)?;
                        let base_cmd = agent_resume_cmd(&backend);
                        let mut restored = 0usize;
                        for a in &missing {
                            if a.worktree.is_empty() || !Path::new(&a.worktree).is_dir() {
                                eprintln!(
                                    "  ! cannot restore '{}' — worktree missing: {}",
                                    a.title, a.worktree
                                );
                                continue;
                            }
                            if tmux(&[
                                "new-window".into(),
                                "-t".into(),
                                session.clone(),
                                "-n".into(),
                                a.window.clone(),
                                "-c".into(),
                                a.worktree.clone(),
                                super::sandbox::wrap_shell(Path::new(&a.worktree), &base_cmd),
                            ])
                            .is_ok()
                            {
                                restored += 1;
                            }
                        }
                        println!("Restored {restored} dead agent window(s).");
                    } else {
                        println!("Squad '{session}' already running — attaching.");
                    }
                } else {
                    println!("Squad '{session}' already running — attaching.");
                }
                return mux_attach(&session);
            }
            match detect_mux() {
                Mux::Tmux => {
                    let launched = start_agents(&session, repo, &agents)?;
                    println!(
                        "Resumed squad '{session}' — {launched} agent(s) relaunched in their worktrees."
                    );
                    if !inside_tmux() {
                        let _ = tmux(&["attach".into(), "-t".into(), session]);
                    }
                }
                Mux::Zellij => {
                    zellij_launch(repo, &session, &agents, true)?;
                }
            }
        }
        SquadCmd::Merge { base, yes } => {
            let base = base.unwrap_or_else(|| super::default_base_branch(repo));
            let out = super::swarm_merge(repo, &base, super::Severity::High, yes).await?;
            println!("{out}");
        }
        SquadCmd::Kill { force } => {
            let (session, agents) = load_agents(repo)?;
            let base = super::default_base_branch(repo);
            let repo_str = repo.to_str().unwrap_or(".");
            // Worktree cleanup runs BEFORE kill-session: when this command is
            // typed inside the very session being killed, kill-session ends
            // this shell too — anything after it would never run.
            let mut removed = 0usize;
            let mut kept: Vec<String> = Vec::new();
            let mut branches_deleted = 0usize;
            let mut branches_kept: Vec<String> = Vec::new();
            for a in &agents {
                if a.worktree.is_empty() {
                    continue;
                }
                let exists = std::path::Path::new(&a.worktree).is_dir();
                let status = worktree_status(&a.worktree, &a.branch, &base);
                let mut gone = !exists; // already-missing dir → nothing to remove
                if exists {
                    // Untracked-only changes (e.g. .conductor/ metadata) are
                    // disposable, so force their removal even without --force;
                    // real uncommitted work (Dirty) is kept unless --force.
                    let safe_force = force || !matches!(status, WorktreeStatus::Dirty(_));
                    let mut args = vec!["-C", repo_str, "worktree", "remove"];
                    if safe_force {
                        args.push("--force");
                    }
                    args.push(&a.worktree);
                    match Command::new("git").args(&args).output() {
                        Ok(o) if o.status.success() => {
                            removed += 1;
                            gone = true;
                        }
                        Ok(o) => kept.push(format!(
                            "{} — {}",
                            a.worktree,
                            String::from_utf8_lossy(&o.stderr)
                                .trim()
                                .lines()
                                .next()
                                .unwrap_or("git refused")
                        )),
                        Err(e) => kept.push(format!("{} — {e}", a.worktree)),
                    }
                }
                // Branch cleanup — only once the worktree is gone AND the branch
                // has no unmerged commits vs base (safe; never drops work).
                if gone && !a.branch.is_empty() {
                    let (ahead, _) = cherry_counts(repo_str, &base, &a.branch);
                    if ahead == 0 {
                        if Command::new("git")
                            .args(["-C", repo_str, "branch", "-D", &a.branch])
                            .output()
                            .map(|o| o.status.success())
                            .unwrap_or(false)
                        {
                            branches_deleted += 1;
                        }
                    } else {
                        branches_kept.push(format!("{} ({ahead} unmerged commit(s))", a.branch));
                    }
                }
            }
            // Reap stale worktree admin entries (dirs deleted out-of-band, etc.).
            let _ = Command::new("git")
                .args(["-C", repo_str, "worktree", "prune"])
                .output();
            if kept.is_empty() {
                let _ = std::fs::remove_file(repo.join(".conductor").join("swarm.json"));
                println!("Squad '{session}' killed — {removed} worktree(s) removed.");
            } else {
                println!(
                    "Squad '{session}' killed — {removed} worktree(s) removed, {} kept:",
                    kept.len()
                );
                for k in &kept {
                    println!("  ! {k}");
                }
                println!("Uncommitted work blocks removal — commit it, or: gng squad kill --force");
                println!(
                    "(swarm.json kept so the remaining worktrees stay attached to this squad)"
                );
            }
            if branches_deleted > 0 {
                println!("Deleted {branches_deleted} merged branch(es).");
            }
            for b in &branches_kept {
                println!("  \u{21b3} kept branch {b} — unmerged work, delete manually if intended");
            }
            if session_alive(&session) {
                if current_session().as_deref() == Some(session.as_str()) {
                    println!("Killing the session you are inside — this terminal closes now.");
                }
                mux_kill_session(&session);
            }
        }
        SquadCmd::Clean { yes } => {
            // Detect an unverifiable roster (corrupt swarm.json) BEFORE load_agents —
            // which would back it up and return an EMPTY active set, making a live
            // squad's worktrees look stale. In that case we never honour --yes.
            let swarm_path = repo.join(".conductor").join("swarm.json");
            let roster_unverifiable = swarm_path.exists()
                && std::fs::read_to_string(&swarm_path)
                    .ok()
                    .and_then(|r| serde_json::from_str::<serde_json::Value>(&r).ok())
                    .is_none();
            let active: std::collections::HashSet<String> = load_agents(repo)
                .map(|(_, ag)| {
                    ag.into_iter()
                        .map(|a| a.worktree)
                        .filter(|w| !w.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let cw = repo.join(".conductor").join("worktrees");
            let targets = find_stale_worktrees(&cw, Path::new("/tmp"), &active);
            let repo_str = repo.to_str().unwrap_or(".");
            if targets.is_empty() {
                println!("Nothing to clean \u{2014} no stale squad/conductor worktrees found.");
                let _ = Command::new("git")
                    .args(["-C", repo_str, "worktree", "prune"])
                    .status();
                return Ok(());
            }
            println!(
                "\u{26a0} These {} stale worktree(s) will be REMOVED (rm -rf):",
                targets.len()
            );
            for t in &targets {
                println!("    {}", t.display());
            }
            println!("  Active squad worktrees and the main repo are left untouched.");
            if roster_unverifiable {
                println!(
                    "  \u{26a0} swarm.json is unreadable — cannot verify which worktrees are active; requiring confirmation."
                );
            }
            if !yes || roster_unverifiable {
                use std::io::Write;
                print!("  Proceed? [y/N] ");
                let _ = std::io::stdout().flush();
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
                if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    println!("Aborted \u{2014} nothing removed.");
                    return Ok(());
                }
            }
            let mut removed = 0usize;
            for t in &targets {
                match std::fs::remove_dir_all(t) {
                    Ok(_) => removed += 1,
                    Err(e) => eprintln!("    ! failed to remove {}: {e}", t.display()),
                }
            }
            let _ = Command::new("git")
                .args(["-C", repo_str, "worktree", "prune"])
                .status();
            println!("Cleaned {removed} stale worktree(s); ran git worktree prune.");
        }
        SquadCmd::Master { action } => {
            let (session, agents) = load_agents(repo)?;
            let pidf = master_pidfile(&session);
            match action.trim() {
                "stop" => {
                    if let Ok(pid) = std::fs::read_to_string(&pidf) {
                        let pid = pid.trim().to_string();
                        let _ = Command::new("kill").arg(&pid).status();
                        let _ = std::fs::remove_file(&pidf);
                        println!("Master supervisor stopped (pid {pid}).");
                    } else {
                        println!("No master supervisor running for '{session}'.");
                    }
                }
                "status" => {
                    let running = master_running(&pidf);
                    let mode = super::master::squad_mode(repo);
                    let esc = super::master::load_escalations(repo);
                    println!(
                        "Master supervisor: {}",
                        if running { "running" } else { "stopped" }
                    );
                    println!("Squad mode: {}", mode.as_str());
                    println!("Pending escalations: {}", esc.len());
                    for e in &esc {
                        println!("  [{}] {} — {}", e.agent, e.kind, e.question);
                    }
                    if !esc.is_empty() {
                        println!("Answer with: gng squad answer <agent> \"<text>\"");
                    }
                }
                "start" | "" => {
                    if master_running(&pidf) {
                        println!("Master supervisor already running for '{session}'.");
                        return Ok(());
                    }
                    if agents.is_empty() {
                        return Err(anyhow!(
                            "no agents — start a squad first: gng squad new \"<feature>\""
                        ));
                    }
                    require_mux()?;
                    if let Some(parent) = pidf.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&pidf, std::process::id().to_string());
                    // Install hook config in each agent worktree and start the
                    // structured event channel alongside the tmux poll loop.
                    for a in &agents {
                        if !a.worktree.is_empty() {
                            let _ = write_agent_hooks(
                                std::path::Path::new(&a.worktree),
                                &session,
                                &a.window,
                            );
                        }
                    }
                    spawn_event_server(repo.to_path_buf(), session.clone(), agents.clone());
                    let interval = std::time::Duration::from_secs(
                        std::env::var("GNG_MASTER_POLL_SECS")
                            .ok()
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(5),
                    );
                    println!(
                        "Master supervisor watching {} agent(s) in '{session}' (mode: {}). Ctrl-C to stop.",
                        agents.len(),
                        super::master::squad_mode(repo).as_str()
                    );
                    loop {
                        supervise_pass(repo, &session, &agents);
                        std::thread::sleep(interval);
                    }
                }
                other => {
                    return Err(anyhow!(
                        "unknown master action '{other}' — use start | stop | status"
                    ));
                }
            }
        }
        SquadCmd::Inbox => {
            let esc = super::master::load_escalations(repo);
            if esc.is_empty() {
                println!("No open escalations.");
            } else {
                println!("Open escalations ({}):", esc.len());
                for e in &esc {
                    println!("  [{}] {} — {}", e.agent, e.kind, e.question);
                    if let Some(s) = &e.suggested {
                        println!(
                            "        master suggests: {}  (confidence {:.2})",
                            s,
                            e.confidence.unwrap_or(0.0)
                        );
                    }
                }
                println!("\nReply:  gng squad answer <agent> \"...\"   ·   approve/deny <agent>");
            }
        }
        SquadCmd::Answer { agent, message } => {
            let (session, agents) = load_agents(repo)?;
            let text = message.join(" ");
            let w = deliver_to_agent(repo, &session, &agents, &agent, &text)?;
            super::master::log_decision(repo, &format!("human-answer [{w}] {text}"));
            println!("Answered '{w}'.");
        }
        SquadCmd::Approve { agent } => {
            let (session, agents) = load_agents(repo)?;
            let w = deliver_to_agent(repo, &session, &agents, &agent, "1")?;
            super::master::log_decision(repo, &format!("human-approve [{w}]"));
            println!("Approved '{w}'.");
        }
        SquadCmd::Deny { agent } => {
            let (session, agents) = load_agents(repo)?;
            let w = deliver_to_agent(repo, &session, &agents, &agent, "2")?;
            super::master::log_decision(repo, &format!("human-deny [{w}]"));
            println!("Denied '{w}'.");
        }
        SquadCmd::Mode { mode, agent } => {
            // Mode::parse maps unknown→manual silently; reject typos explicitly
            // so `gng squad mode mater` doesn't quietly disable the master.
            let normalized = mode.trim().to_ascii_lowercase();
            if normalized != "master" && normalized != "manual" {
                return Err(anyhow!("mode must be 'master' or 'manual', got '{mode}'"));
            }
            let m = super::master::Mode::parse(&normalized);
            match agent {
                Some(spec) => {
                    let (_session, agents) = load_agents(repo)?;
                    let w = resolve_targets(&agents, &spec)?
                        .into_iter()
                        .next()
                        .ok_or_else(|| anyhow!("no agent matched '{spec}'"))?;
                    super::master::set_agent_mode(repo, &w, Some(m))?;
                    println!("Agent '{w}' mode → {}", m.as_str());
                }
                None => {
                    ensure_conductor(repo)?;
                    super::master::set_squad_mode(repo, m)?;
                    println!("Squad mode → {}", m.as_str());
                }
            }
        }
        SquadCmd::Conflicts => {
            let (_session, agents) = load_agents(repo)?;
            if agents.is_empty() {
                println!("No squad in this repo. Start one: gng squad new \"<feature>\"");
                return Ok(());
            }
            let conflicts = conflict_scan(repo, &agents);
            if conflicts.is_empty() {
                println!("No conflicts — agents are working on disjoint files.");
            } else {
                println!("{} conflict(s) detected:", conflicts.len());
                for c in &conflicts {
                    println!(
                        "  {} \u{2a2f} {} — {}",
                        c.agents.0,
                        c.agents.1,
                        c.files.join(", ")
                    );
                }
                println!(
                    "\nInvolved agents are paused. Resolve, then reassign or: gng squad answer <agent> \"...\""
                );
            }
        }
        SquadCmd::Post { from, to, message } => {
            let text = message.join(" ");
            let (session, agents) = load_agents(repo)?;
            let recipient = super::chat::route(&text, to.as_deref());
            let kind = if recipient == "all" {
                "message"
            } else {
                "mention"
            };
            let msg = super::chat::new_message(&from, &recipient, kind, &text, None);
            super::chat::append_message(repo, &msg)?;
            // Single delivery path: a message addressed to one agent is typed
            // into that agent's pane, only when the session is live.
            if recipient != "all"
                && recipient != "human"
                && recipient != "master"
                && session_alive(&session)
                && let Ok(windows) = resolve_targets(&agents, &recipient)
                && let Some(w) = windows.first()
            {
                let line = format!("[chat from {from}] {text}");
                for cmd in send_keys_cmds(&session, &[w.clone()], &line) {
                    let _ = tmux(&cmd);
                }
            }
            println!("\u{2192} {recipient}: {text}");
        }
        SquadCmd::Broadcast { message } => {
            let text = message.join(" ");
            let (session, agents) = load_agents(repo)?;
            let msg = super::chat::new_message("human", "all", "broadcast", &text, None);
            super::chat::append_message(repo, &msg)?;
            if session_alive(&session) {
                for a in &agents {
                    let line = format!("[BROADCAST] {text}");
                    for cmd in send_keys_cmds(&session, &[a.window.clone()], &line) {
                        let _ = tmux(&cmd);
                    }
                }
            }
            println!("Broadcast to {} agent(s): {text}", agents.len());
        }
        SquadCmd::Chat { since } => {
            let msgs = super::chat::tail_since(repo, since);
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "schema_version": super::chat::CHAT_SCHEMA_VERSION,
                    "messages": msgs,
                }))?
            );
        }
        SquadCmd::Roster => {
            let (session, agents) = load_agents(repo)?;
            let base = super::default_base_branch(repo);
            let escalations = super::master::load_escalations(repo);
            let squad_default = super::master::squad_mode(repo);
            let alive = session_alive(&session);
            let live = if alive {
                live_windows(&session)
            } else {
                Vec::new()
            };
            let members: Vec<_> = agents
                .iter()
                .map(|a| {
                    let pending = escalations.iter().find(|e| e.agent == a.window);
                    let presence = if !live.contains(&a.window) {
                        "offline"
                    } else if pending
                        .map(|e| e.kind == "conflict" || e.kind == "broadcast")
                        .unwrap_or(false)
                    {
                        "paused"
                    } else if pending.is_some() {
                        "escalated"
                    } else {
                        "working"
                    };
                    serde_json::json!({
                        "window": a.window,
                        "title": a.title,
                        "branch": a.branch,
                        "worktree": a.worktree,
                        "work": worktree_status(&a.worktree, &a.branch, &base).to_string(),
                        "mode": super::master::effective_mode(
                            squad_default,
                            super::master::agent_mode(repo, &a.window),
                        ).as_str(),
                        "presence": presence,
                        "task": read_status_task(&a.worktree),
                        "skill": read_agent_skill(repo, &a.window),
                        "pending": pending.map(|e| serde_json::json!({
                            "kind": e.kind, "question": e.question
                        })),
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "session": session,
                    "live": alive,
                    "mode": squad_default.as_str(),
                    "members": members,
                }))?
            );
        }
        SquadCmd::Add { task } => {
            let (_session, agents) = load_agents(repo)?;

            // Per-agent invite cap: an agent (identified by GNG_SQUAD_WINDOW,
            // set at launch) may add only so many members. Human/TUI adds have
            // no inviter env and are unlimited.
            let inviter = std::env::var("GNG_SQUAD_WINDOW")
                .ok()
                .filter(|s| !s.is_empty());
            if let Some(ref who) = inviter {
                let cap = max_members_per_agent(repo);
                if cap > 0 && invite_count(repo, who) >= cap {
                    return Err(anyhow!(
                        "invite cap reached: @{who} has already added {cap} member(s) \
                         (raise max_members_per_agent in .conductor/budget.json)"
                    ));
                }
            }
            // Global squad-size ceiling: a hard runaway limit on total members,
            // enforced for every add (human and agent alike).
            let total_cap = max_total_members(repo);
            if total_cap > 0 && agents.len() as u64 >= total_cap {
                return Err(anyhow!(
                    "squad is full: {} member(s), ceiling is {total_cap} \
                     (raise max_members in .conductor/budget.json)",
                    agents.len()
                ));
            }

            let mut task_str = task.join(" ").trim().to_string();
            if task_str.is_empty() {
                // Master decides: derive a task from the group's feature.
                let feature = std::fs::read_to_string(repo.join(".conductor").join("swarm.json"))
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .and_then(|v| {
                        v.get("feature")
                            .and_then(|f| f.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                task_str = if feature.is_empty() {
                    "assist the group".to_string()
                } else {
                    format!("assist with: {feature}")
                };
            }
            let window = super::slugify(&task_str);
            if agents.iter().any(|a| a.window == window) {
                return Err(anyhow!(
                    "a member '{window}' already exists — use a more specific task"
                ));
            }
            let branch = format!("agent/{window}");
            // Organized layout: nest under .conductor/worktrees/<window>.
            ensure_conductor_ignored(repo);
            let worktree = repo.join(".conductor").join("worktrees").join(&window);
            let wt_str = worktree.display().to_string();
            match Command::new("git")
                .args([
                    "-C",
                    repo.to_str().unwrap_or("."),
                    "worktree",
                    "add",
                    "-b",
                    &branch,
                    &wt_str,
                ])
                .output()
            {
                Ok(o) if o.status.success() => {}
                Ok(o) => {
                    return Err(anyhow!(
                        "git worktree add failed: {}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    ));
                }
                Err(e) => return Err(anyhow!("git worktree add: {e}")),
            }
            set_worktree_upstream(repo, &wt_str, &branch);

            let cdir = worktree.join(".conductor");
            let _ = std::fs::create_dir_all(&cdir);
            let _ = std::fs::write(
                cdir.join("status.json"),
                serde_json::to_string_pretty(&serde_json::json!({
                    "stage": "todo", "task": task_str, "todos": []
                }))
                .unwrap_or_default(),
            );
            let _ = write_force_mcp(&worktree);
            let skill = recommend_skill(&task_str);
            // Persist the member to swarm.json BEFORE the (potentially slow) graph
            // index below. The roster — and the `squad tui` sidebar, which polls
            // swarm.json on its idle tick — reads this file, so writing it first
            // makes a newly added agent appear immediately instead of only after a
            // large worktree finishes indexing (which looked like "add does nothing").
            // Ensure the repo's .conductor/ exists first — on a fresh squad (no prior
            // `squad new`) it doesn't yet, so this write would otherwise fail silently
            // and the member would never persist to the roster.
            let _ = std::fs::create_dir_all(repo.join(".conductor"));
            let swarm_path = repo.join(".conductor").join("swarm.json");
            let mut v: serde_json::Value = std::fs::read_to_string(&swarm_path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| serde_json::json!({ "agents": [] }));
            if let Some(arr) = v.get_mut("agents").and_then(|a| a.as_array_mut()) {
                arr.push(serde_json::json!({
                    "branch": branch, "worktree": wt_str, "title": task_str,
                    "window": window, "skill": skill, "status": "todo"
                }));
            }
            let _ = std::fs::write(
                &swarm_path,
                serde_json::to_string_pretty(&v).unwrap_or_default(),
            );
            if let Some(ref who) = inviter {
                record_invite(repo, who);
            }
            let _ = super::chat::append_message(
                repo,
                &super::chat::new_message(
                    "system",
                    "all",
                    "system",
                    &format!("added member @{window} ({skill}) — {task_str}"),
                    None,
                ),
            );
            // Now eagerly index the new worktree so its gng MCP is warm. The member
            // is already on the roster, so this is only a pre-warm — a failure is
            // non-fatal (the agent's own MCP indexes on demand when it launches).
            match init_worktree_graph(&worktree).await {
                Ok(n) => println!("  ✓ gng ready in {window} ({n} nodes indexed)"),
                Err(e) => eprintln!("  note: graph index deferred for {window}: {e}"),
            }
            println!("Added member @{window} ({skill}). Start it with: gng squad run {window}");
        }
        SquadCmd::Hook {
            session,
            agent,
            kind,
        } => {
            // Drain stdin (Claude Code's hook payload) so the hook returns
            // promptly; we only need to nudge the master to look at this agent.
            use std::io::Read;
            let mut _buf = String::new();
            let _ = std::io::stdin().read_to_string(&mut _buf);
            // Snapshot before the agent acts (pretooluse) and once it settles
            // (stop). Best-effort: a failed snapshot must never block the tool
            // call the agent is waiting on, so failures are reported and
            // dropped rather than propagated.
            if matches!(kind.as_str(), "pretooluse" | "stop") {
                if let Ok(cwd) = std::env::current_dir() {
                    if let Err(e) = super::checkpoint::snapshot(&cwd, &agent, &kind) {
                        eprintln!("  ! checkpoint skipped: {e}");
                    }
                }
            }
            let ev = serde_json::json!({ "agent": agent, "kind": kind });
            if let Ok(mut s) =
                std::os::unix::net::UnixStream::connect(super::master::event_socket(&session))
            {
                use std::io::Write;
                let _ = writeln!(s, "{ev}");
            }
            // Always succeed — a hook must never block the agent.
        }
        SquadCmd::Checkpoints { agent, limit } => {
            let (_session, agents) = load_agents(repo)?;
            let wanted: Vec<AgentRec> = match &agent {
                Some(a) => agents.into_iter().filter(|x| &x.window == a).collect(),
                None => agents,
            };
            if wanted.is_empty() {
                println!("No matching agents. See: gng squad ls");
                return Ok(());
            }
            for a in &wanted {
                let wt = Path::new(&a.worktree);
                if !wt.is_dir() {
                    continue;
                }
                let entries = super::checkpoint::list(wt, &a.window, limit).unwrap_or_default();
                println!("@{} ({})", a.window, a.title);
                if entries.is_empty() {
                    println!("  no checkpoints yet");
                    continue;
                }
                for e in entries {
                    println!("  {}  {}  {}", &e.sha[..e.sha.len().min(10)], e.when, e.label);
                }
            }
            println!("\nRecover one into a fresh worktree: gng squad restore <sha>");
        }
        SquadCmd::Restore { sha, into } => {
            let dest = match into {
                Some(p) => std::path::PathBuf::from(p),
                None => repo.join(format!("../recovered-{}", &sha[..sha.len().min(8)])),
            };
            let at = super::checkpoint::restore(repo, &sha, &dest)?;
            println!("Restored {sha} -> {}", at.display());
            println!("Inspect it, then remove with: git worktree remove {}", at.display());
        }
    }
    Ok(())
}

/// Per-tier squad agent caps — dormant until license enforcement is enabled
/// (GL_ENFORCE_LICENSE). Free 2, Pro 5, Team unlimited. Pure so it's unit-testable.
fn tier_agent_cap(tier: &crate::license::Tier) -> usize {
    match tier {
        crate::license::Tier::Free => 2,
        crate::license::Tier::Pro => 5,
        crate::license::Tier::Team => usize::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_graph_dir_seeds_graph_and_state() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("graph.cozo"), b"BASEGRAPH").unwrap();
        std::fs::write(src.join("graph.cozo-wal"), b"WAL").unwrap();
        std::fs::write(src.join("index_state.json"), b"{}").unwrap();

        assert!(copy_graph_dir(&src, &dst), "graph present -> copied");
        assert_eq!(std::fs::read(dst.join("graph.cozo")).unwrap(), b"BASEGRAPH");
        assert!(dst.join("graph.cozo-wal").exists(), "WAL sidecar copied");
        assert!(dst.join("index_state.json").exists(), "change-state copied");
    }

    #[test]
    fn copy_graph_dir_noop_when_no_base_graph() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        // src has state but NO graph.cozo -> must not claim a copy
        std::fs::write(src.join("index_state.json"), b"{}").unwrap();
        assert!(!copy_graph_dir(&src, &dst), "no graph -> no seed");
    }

    #[test]
    fn base_repo_resolves_from_linked_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir_all(&base).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&base)
                .args(args)
                .output()
                .unwrap();
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(base.join("f.txt"), "hi").unwrap();
        git(&["add", "-A"]);
        git(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"]);
        let wt = base.join(".conductor").join("worktrees").join("agent-x");
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(&base)
            .args(["worktree", "add", "-q", "-b", "agent/x"])
            .arg(&wt)
            .output()
            .unwrap();

        let got = base_repo_of_worktree(&wt).expect("linked worktree -> base");
        // canonicalize both sides (macOS /private, tmp symlinks)
        assert_eq!(
            got.canonicalize().unwrap(),
            base.canonicalize().unwrap(),
            "base repo resolved from the worktree"
        );
        // A plain repo (not a linked worktree) resolves to None.
        assert!(
            base_repo_of_worktree(&base).is_none(),
            "base itself is not a linked worktree"
        );
    }

    #[test]
    fn tier_agent_cap_maps_each_tier() {
        assert_eq!(tier_agent_cap(&crate::license::Tier::Free), 2);
        assert_eq!(tier_agent_cap(&crate::license::Tier::Pro), 5);
        assert!(tier_agent_cap(&crate::license::Tier::Team) >= 1_000_000);
    }

    #[test]
    fn enforcement_off_leaves_requested_cap_unchanged() {
        // Mirrors the New handler's off-path: enforcement disabled means no clamp.
        let requested = 6usize;
        let enforced = false;
        let effective = if enforced {
            requested.min(tier_agent_cap(&crate::license::Tier::Free))
        } else {
            requested
        };
        assert_eq!(effective, 6);
    }

    fn agents() -> Vec<AgentRec> {
        ["Fix auth", "Add cache", "Rename API"]
            .iter()
            .map(|t| AgentRec {
                branch: format!("squad/{}", super::super::slugify(t)),
                worktree: format!("/tmp/wt-{}", super::super::slugify(t)),
                window: super::super::slugify(t),
                title: t.to_string(),
                merged_into: None,
            })
            .collect()
    }

    #[test]
    fn session_name_matches_swarm_convention() {
        assert_eq!(
            session_name(Path::new("/home/u/demo")),
            "conductor-demo"
        );
    }

    #[test]
    fn resolve_all() {
        let a = agents();
        let t = resolve_targets(&a, "all").unwrap();
        assert_eq!(t.len(), 3);
        assert_eq!(t[0], super::super::slugify("Fix auth"));
    }

    #[test]
    fn resolve_indices() {
        let a = agents();
        let t = resolve_targets(&a, "1,3").unwrap();
        assert_eq!(t, vec![a[0].window.clone(), a[2].window.clone()]);
    }

    #[test]
    fn resolve_by_name() {
        let a = agents();
        let name = a[1].window.clone();
        let t = resolve_targets(&a, &name).unwrap();
        assert_eq!(t, vec![name]);
    }

    #[test]
    fn resolve_out_of_range_errors() {
        assert!(resolve_targets(&agents(), "9").is_err());
        assert!(resolve_targets(&agents(), "nope").is_err());
    }

    #[test]
    fn send_keys_one_per_target_with_enter() {
        let cmds = send_keys_cmds("conductor-x", &["w1".into(), "w2".into()], "continue");
        assert_eq!(cmds.len(), 2);
        assert_eq!(
            cmds[0],
            vec!["send-keys", "-t", "conductor-x:w1", "continue", "Enter"]
        );
        assert_eq!(cmds[1][2], "conductor-x:w2");
    }

    #[test]
    fn pane_for_matches_window_to_pane_id() {
        let listing = "a\t%0\nb\t%1\ngrid\t%2";
        assert_eq!(pane_for(listing, "a"), Some("%0".to_string()));
        assert_eq!(pane_for(listing, "b"), Some("%1".to_string()));
        assert_eq!(pane_for(listing, "nope"), None);
    }
    #[test]
    fn render_ls_empty_shows_no_squad() {
        let out = render_ls("conductor-x", false, &[]);
        assert!(out.contains("No squad in this repo"), "got: {out}");
        assert!(
            !out.contains("Squad  conductor-x"),
            "no phantom slot: {out}"
        );
    }

    #[test]
    fn render_ls_is_human_not_json() {
        let rows = vec![LsRow {
            idx: 1,
            status: "working",
            title: "Fix auth".into(),
            branch: "squad/fix-auth".into(),
            git: "ahead 2".into(),
            changes: 3,
        }];
        let out = render_ls("conductor-x", true, &rows);
        assert!(out.contains("Fix auth"));
        assert!(out.contains("STATUS"));
        assert!(out.contains("WORK"));
        assert!(out.contains("squad/fix-auth"));
        assert!(out.contains("ahead 2"));
        assert!(out.contains("3 file(s)"));
        assert!(!out.contains('{'), "must not look like JSON");
    }

    #[test]
    fn classify_worktree_priority_and_display() {
        use WorktreeStatus::*;
        // Priority: missing > detached > dirty > ahead > merged > clean.
        assert_eq!(classify_worktree(false, false, 9, 9, true), Missing);
        assert_eq!(classify_worktree(true, false, 9, 9, true), Detached);
        assert_eq!(classify_worktree(true, true, 3, 2, true), Dirty(3));
        assert_eq!(classify_worktree(true, true, 0, 2, true), Ahead(2));
        assert_eq!(classify_worktree(true, true, 0, 0, true), Merged);
        assert_eq!(classify_worktree(true, true, 0, 0, false), Clean);
        // Display strings are stable (used in ls + json output).
        assert_eq!(Dirty(3).to_string(), "dirty 3");
        assert_eq!(Ahead(2).to_string(), "ahead 2");
        assert_eq!(Merged.to_string(), "merged");
        assert_eq!(Clean.to_string(), "clean");
        assert_eq!(Missing.to_string(), "missing");
        assert_eq!(Detached.to_string(), "detached");
    }
    #[test]
    fn branch_from_ref_keeps_agent_prefix() {
        assert_eq!(
            branch_from_ref("refs/heads/agent/add-auth"),
            "agent/add-auth"
        );
        assert_eq!(branch_from_ref("refs/heads/main"), "main");
        assert_eq!(branch_from_ref("detached"), "detached");
    }

    #[test]
    fn roster_from_worktrees_reconstructs_agents() {
        let entries = vec![
            (
                std::path::PathBuf::from("/repo/.conductor/worktrees/add-auth"),
                "add-auth".to_string(),
            ),
            (
                std::path::PathBuf::from("/repo/.conductor/worktrees/fix-bug"),
                "fix-bug".to_string(),
            ),
        ];
        let roster = roster_from_worktrees(&entries);
        assert_eq!(roster.len(), 2);
        assert_eq!(roster[0].title, "add-auth");
        assert_eq!(roster[0].worktree, "/repo/.conductor/worktrees/add-auth");
        assert_eq!(roster[0].branch, "add-auth");
        assert!(!roster[0].window.is_empty());
    }

    #[test]
    fn find_stale_worktrees_excludes_active_and_unrelated() {
        let dir = tempfile::tempdir().unwrap();
        let cw = dir.path().join("cw");
        std::fs::create_dir_all(cw.join("agentA")).unwrap();
        let active_wt = cw.join("agentB");
        std::fs::create_dir_all(&active_wt).unwrap();
        let tmp = dir.path().join("tmp");
        std::fs::create_dir_all(tmp.join("gng-conductor-123-1-branchA")).unwrap();
        std::fs::create_dir_all(tmp.join("unrelated")).unwrap();
        let mut active = std::collections::HashSet::new();
        active.insert(active_wt.to_string_lossy().to_string());
        let got = find_stale_worktrees(&cw, &tmp, &active);
        let names: Vec<String> = got
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert!(names.contains(&"agentA".to_string()));
        assert!(names.contains(&"gng-conductor-123-1-branchA".to_string()));
        assert!(!names.contains(&"agentB".to_string()), "active protected");
        assert!(
            !names.contains(&"unrelated".to_string()),
            "non-conductor tmp dir skipped"
        );
    }

    #[test]
    fn rejects_empty_feature() {
        assert!(validate_feature("").is_err());
        assert!(validate_feature("   ").is_err());
        assert!(validate_feature("\t\n").is_err());
        assert!(validate_feature("add dark mode").is_ok());
    }

    #[test]
    fn resume_cmds_new_session_then_windows() {
        let a = vec![
            (
                "w1".to_string(),
                "/wt/a".to_string(),
                "claude --continue".to_string(),
            ),
            (
                "w2".to_string(),
                "/wt/b".to_string(),
                "claude --continue".to_string(),
            ),
        ];
        let cmds = resume_cmds("conductor-x", &a);
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0][0], "new-session");
        assert_eq!(cmds[1][0], "new-window");
        assert!(cmds[0].contains(&"/wt/a".to_string()));
        assert!(cmds[0].contains(&"claude --continue".to_string()));
    }
    #[test]
    fn session_name_sanitizes_tmux_illegal_chars() {
        // a dot would otherwise be parsed by tmux as window.pane
        assert_eq!(session_name(Path::new("/x/tmp.AbC")), "conductor-tmp_AbC");
        assert_eq!(
            session_name(Path::new("/x/.cg-source")),
            "conductor-_cg-source"
        );
    }
    #[test]
    fn strip_ansi_removes_color() {
        assert_eq!(strip_ansi("\u{1b}[32;1mname\u{1b}[m rest"), "name rest");
    }

    #[test]
    fn zellij_parts_resume_vs_new() {
        assert_eq!(
            zellij_parts("claude", "Fix auth", true),
            ("claude".to_string(), vec!["--continue".to_string()])
        );
        assert_eq!(
            zellij_parts("claude", "Fix auth", false),
            ("claude".to_string(), vec!["Fix auth".to_string()])
        );
        assert_eq!(
            zellij_parts("bash", "x", true),
            ("bash".to_string(), vec![])
        );
    }

    #[test]
    fn zellij_layout_writes_pane_per_agent() {
        let dir = std::env::temp_dir().join(format!("sqtest-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".conductor")).unwrap();
        std::fs::write(
            dir.join(".conductor/swarm.json"),
            r#"{"backend":"bash","agents":[]}"#,
        )
        .unwrap();
        let agents = vec![
            AgentRec {
                branch: "b1".into(),
                worktree: "/wt/a".into(),
                title: "A".into(),
                window: "a".into(),
                merged_into: None,
            },
            AgentRec {
                branch: "b2".into(),
                worktree: "/wt/b".into(),
                title: "B".into(),
                window: "b".into(),
                merged_into: None,
            },
        ];
        let path = zellij_layout(&dir, "sess", &agents, true).unwrap();
        let kdl = std::fs::read_to_string(&path).unwrap();
        assert!(kdl.contains("tab name=\"squad\""));
        assert!(kdl.contains("/wt/a") && kdl.contains("/wt/b"));
        assert!(kdl.contains("command=\"bash\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_agents_missing_swarm_returns_empty() {
        let dir = std::env::temp_dir().join(format!("sqtest-miss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (session, agents) = load_agents(&dir).unwrap();
        assert!(
            agents.is_empty(),
            "missing swarm.json must yield an empty squad, not an error"
        );
        assert!(session.starts_with("conductor-"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_agents_corrupt_swarm_backs_up_and_returns_empty() {
        let dir = std::env::temp_dir().join(format!("sqtest-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".conductor")).unwrap();
        std::fs::write(dir.join(".conductor/swarm.json"), "{ this is not json").unwrap();
        let (_session, agents) = load_agents(&dir).unwrap();
        assert!(agents.is_empty());
        assert!(
            dir.join(".conductor/swarm.json.bak").exists(),
            "corrupt file must be backed up to .bak"
        );
        assert!(
            !dir.join(".conductor/swarm.json").exists(),
            "corrupt swarm.json must be moved aside"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_conductor_scaffolds_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("sqtest-ensure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cdir = ensure_conductor(&dir).unwrap();
        assert_eq!(cdir, dir.join(".conductor"));
        let (_s, agents) = load_agents(&dir).unwrap();
        assert!(agents.is_empty(), "fresh scaffold has no agents");
        // Idempotent: a second call must not clobber an existing swarm.json.
        std::fs::write(
            dir.join(".conductor/swarm.json"),
            r#"{"agents":[{"title":"X","branch":"b","worktree":"/w"}]}"#,
        )
        .unwrap();
        ensure_conductor(&dir).unwrap();
        let (_s2, agents2) = load_agents(&dir).unwrap();
        assert_eq!(
            agents2.len(),
            1,
            "ensure_conductor must not overwrite an existing swarm.json"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_force_mcp_writes_server_and_trust() {
        let d = std::env::temp_dir().join(format!("forcemcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        write_force_mcp(&d).unwrap();
        // .mcp.json points the ganglia server at this worktree.
        let mcp: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(d.join(".mcp.json")).unwrap()).unwrap();
        assert_eq!(mcp["mcpServers"]["ganglia"]["args"][0], "mcp");
        assert_eq!(
            mcp["mcpServers"]["ganglia"]["args"][2],
            d.display().to_string()
        );
        // settings auto-trust the project MCP server.
        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(d.join(".claude/settings.local.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["enableAllProjectMcpServers"], true);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn invite_cap_counters_track_per_inviter() {
        let root = std::env::temp_dir().join(format!("invcap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".conductor")).unwrap();
        // default cap is 5 with no budget.json
        assert_eq!(max_members_per_agent(&root), 5);
        // global ceiling default is 20; configurable via max_members
        assert_eq!(max_total_members(&root), 20);
        // configured cap is read from budget.json
        std::fs::write(
            root.join(".conductor").join("budget.json"),
            r#"{"max_members_per_agent": 2}"#,
        )
        .unwrap();
        assert_eq!(max_members_per_agent(&root), 2);
        std::fs::write(
            root.join(".conductor").join("budget.json"),
            r#"{"max_members_per_agent": 2, "max_members": 3}"#,
        )
        .unwrap();
        assert_eq!(max_total_members(&root), 3);
        assert_eq!(invite_count(&root, "alpha"), 0);
        record_invite(&root, "alpha");
        record_invite(&root, "alpha");
        record_invite(&root, "bravo");
        assert_eq!(invite_count(&root, "alpha"), 2);
        assert_eq!(invite_count(&root, "bravo"), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn set_worktree_upstream_tracks_parent_branch() {
        let root = std::env::temp_dir().join(format!("swu-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git(&root, &["init", "-q"]).status.success());
        let _ = git(&root, &["config", "user.email", "t@t.t"]);
        let _ = git(&root, &["config", "user.name", "t"]);
        let _ = git(&root, &["checkout", "-q", "-b", "master"]);
        std::fs::write(root.join("s.txt"), "x").unwrap();
        let _ = git(&root, &["add", "."]);
        assert!(git(&root, &["commit", "-q", "-m", "seed"]).status.success());
        let wt = root.join("wt");
        let branch = "agent/x";
        assert!(
            git(
                &root,
                &["worktree", "add", "-q", "-b", branch, wt.to_str().unwrap()]
            )
            .status
            .success()
        );

        set_worktree_upstream(&root, &wt.display().to_string(), branch);

        let out = git(&wt, &["rev-parse", "--abbrev-ref", "agent/x@{upstream}"]);
        let up = String::from_utf8_lossy(&out.stdout);
        assert!(up.trim().ends_with("master"), "upstream not set: {up:?}");

        let _ = Command::new("git")
            .args([
                "-C",
                root.to_str().unwrap(),
                "worktree",
                "remove",
                "--force",
            ])
            .arg(wt.to_str().unwrap())
            .output();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_force_mcp_shares_memory_and_graph_scope_with_parent_repo() {
        // A squad worktree is a linked git worktree of the parent repo; its MCP server
        // must be scoped to the parent repo's name so memory is shared, not isolated.
        let root = std::env::temp_dir().join(format!("msmcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(["-C", root.to_str().unwrap()])
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        let _ = git(&["config", "user.email", "t@t.t"]);
        let _ = git(&["config", "user.name", "t"]);
        std::fs::write(root.join("seed.txt"), "x").unwrap();
        let _ = git(&["add", "."]);
        assert!(git(&["commit", "-q", "-m", "seed"]).status.success());
        let wt = root.join("wt");
        assert!(
            git(&[
                "worktree",
                "add",
                "-q",
                "-b",
                "agent/x",
                wt.to_str().unwrap()
            ])
            .status
            .success()
        );

        let scope = shared_memory_scope(&wt).expect("scope resolves inside a git worktree");
        assert_eq!(scope, root.file_name().unwrap().to_string_lossy());

        write_force_mcp(&wt).unwrap();
        let mcp: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(wt.join(".mcp.json")).unwrap()).unwrap();
        assert_eq!(
            mcp["mcpServers"]["ganglia"]["env"]["GNG_MEMORY_SCOPE"],
            scope
        );
        // The code graph is shared by *path*: every agent resolves its cozo path
        // to the parent repo's graph (index once, not once per worktree).
        let repo_root = parent_repo_root(&wt).expect("repo root resolves in a worktree");
        assert_eq!(
            mcp["mcpServers"]["ganglia"]["env"]["GNG_GRAPH_SCOPE"],
            serde_json::json!(repo_root.display().to_string()),
        );

        let _ = std::process::Command::new("git")
            .args([
                "-C",
                root.to_str().unwrap(),
                "worktree",
                "remove",
                "--force",
            ])
            .arg(wt.to_str().unwrap())
            .output();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recommend_skill_maps_task_keywords() {
        assert_eq!(recommend_skill("Write tests for auth"), "write_tests");
        assert_eq!(recommend_skill("Refactor the parser"), "refactor_safely");
        assert_eq!(recommend_skill("Fix the login bug"), "fix_bug");
        assert_eq!(recommend_skill("Migrate to the v2 API"), "migrate_callers");
        assert_eq!(
            recommend_skill("Document the public API"),
            "document_function"
        );
        assert_eq!(recommend_skill("Build the dashboard"), "explain_function");
    }

    #[test]
    fn remove_agent_drops_only_the_named_window() {
        let dir = tempfile::tempdir().unwrap();
        let cdir = dir.path().join(".conductor");
        std::fs::create_dir_all(&cdir).unwrap();
        let swarm = serde_json::json!({
            "session": "conductor-x",
            "agents": [
                { "branch": "agent/alpha", "worktree": "/w/a", "title": "Alpha" },
                { "branch": "agent/bravo", "worktree": "/w/b", "title": "Bravo" },
            ]
        });
        std::fs::write(
            cdir.join("swarm.json"),
            serde_json::to_string_pretty(&swarm).unwrap(),
        )
        .unwrap();

        // The TUI identifies an agent by `slugify(title)` — remove_agent must
        // match that, not the raw json.
        remove_agent(dir.path(), &crate::conductor::slugify("Alpha")).unwrap();

        let (_, agents) = load_agents(dir.path()).unwrap();
        let branches: Vec<&str> = agents.iter().map(|a| a.branch.as_str()).collect();
        assert_eq!(branches, vec!["agent/bravo"], "only bravo should remain");

        // Removing a non-existent agent is a harmless no-op.
        remove_agent(dir.path(), "ghost").unwrap();
        assert_eq!(load_agents(dir.path()).unwrap().1.len(), 1);
    }

    #[test]
    fn gng_scaffolding_is_not_agent_work() {
        // Every squad worktree gets these, so treating them as touched made each pair of
        // agents look like it was fighting over the same files, and paused both.
        for p in [
            ".gng.json",
            ".gngignore",
            ".mcp.json",
            "CLAUDE.md",
            ".gng/cache.db",
            ".claude/settings.local.json",
            ".conductor/status.json",
            "./CLAUDE.md",
        ] {
            assert!(is_gng_scaffolding(p), "{p} should be excluded");
        }

        // Build artifacts: two agents that both ran the code both make __pycache__/.
        for p in [
            "__pycache__/x.pyc",
            "node_modules/a",
            "target/debug/x",
            ".DS_Store",
        ] {
            assert!(is_gng_scaffolding(p), "{p} is an artifact, not agent work");
        }

        // Real work must still be reported, including untracked new files — filtering
        // untracked wholesale would have hidden these and under-reported conflicts.
        for p in [
            "alpha.py",
            "gamma.py",
            "src/main.rs",
            "docs/CLAUDE_GUIDE.md",
        ] {
            assert!(!is_gng_scaffolding(p), "{p} is real work, must be reported");
        }
    }

    #[test]
    fn run_subcommand_parses_and_defaults_to_all() {
        #[derive(clap::Parser)]
        struct Wrap {
            #[command(subcommand)]
            cmd: SquadCmd,
        }

        let w = <Wrap as clap::Parser>::try_parse_from(["squad", "run"])
            .expect("`squad run` should parse");
        match w.cmd {
            SquadCmd::Run { agent, message } => {
                assert_eq!(agent, "all", "no AGENT means every agent");
                assert_eq!(message, None, "no --message means resume the original task");
            }
            other => panic!("expected Run, got {other:?}"),
        }

        let w = <Wrap as clap::Parser>::try_parse_from(["squad", "run", "alpha"])
            .expect("`squad run alpha` should parse");
        match w.cmd {
            SquadCmd::Run { agent, .. } => assert_eq!(agent, "alpha"),
            other => panic!("expected Run, got {other:?}"),
        }

        let w = <Wrap as clap::Parser>::try_parse_from(["squad", "run", "alpha", "-m", "ping"])
            .expect("`squad run alpha -m ping` should parse");
        match w.cmd {
            SquadCmd::Run { agent, message } => {
                assert_eq!(agent, "alpha");
                assert_eq!(message.as_deref(), Some("ping"));
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    /// Inserting a variant between a doc comment and the variant it documented
    /// silently transplants the help text. That happened to `run`/`send` once;
    /// clap surfaces it only in `--help`, which no other test reads.
    #[test]
    fn run_and_send_keep_their_own_help() {
        #[derive(clap::Parser)]
        struct Wrap {
            #[command(subcommand)]
            cmd: SquadCmd,
        }

        let cmd = <Wrap as clap::CommandFactory>::command();
        let about = |name: &str| {
            cmd.find_subcommand(name)
                .unwrap_or_else(|| panic!("no `{name}` subcommand"))
                .get_about()
                .map(|s| s.to_string())
                .unwrap_or_default()
        };

        let run = about("run");
        assert!(run.contains("headlessly"), "run lost its own help: {run}");
        assert!(
            !run.contains("Broadcast"),
            "run inherited send's doc comment: {run}"
        );

        let send = about("send");
        assert!(send.contains("Broadcast"), "send lost its help: {send}");
    }

    #[test]
    fn mark_merged_keeps_the_record_and_records_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let cdir = dir.path().join(".conductor");
        std::fs::create_dir_all(&cdir).unwrap();
        let swarm = serde_json::json!({
            "session": "conductor-x",
            "agents": [
                { "branch": "agent/alpha", "worktree": "/w/a", "title": "Alpha" },
                { "branch": "agent/bravo", "worktree": "/w/b", "title": "Bravo" },
            ]
        });
        std::fs::write(
            cdir.join("swarm.json"),
            serde_json::to_string_pretty(&swarm).unwrap(),
        )
        .unwrap();

        mark_merged(dir.path(), &crate::conductor::slugify("Alpha"), "master").unwrap();

        let (_, agents) = load_agents(dir.path()).unwrap();
        assert_eq!(agents.len(), 2, "the merged agent stays on the roster");
        let alpha = agents.iter().find(|a| a.window == "alpha").unwrap();
        assert_eq!(alpha.merged_into.as_deref(), Some("master"));
        let bravo = agents.iter().find(|a| a.window == "bravo").unwrap();
        assert_eq!(bravo.merged_into, None, "only the named agent is marked");

        // Marking a non-existent agent is a harmless no-op.
        mark_merged(dir.path(), "ghost", "master").unwrap();
        assert_eq!(load_agents(dir.path()).unwrap().1.len(), 2);
    }
}
