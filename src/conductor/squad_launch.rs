//! Shared headless agent launcher for the squad (engine side). Spawns a Claude
//! Code agent for one squad member, streaming its stream-json transcript to
//! `.conductor/agents/<window>.log` and tracking `<window>.status`
//! (`running:<pid>` | `done:<code>` | `failed:<msg>`). A reaper thread finalizes
//! status + meters cost. Used by the TUI's in-pane "run" so agent activity streams
//! live inside the terminal (no tmux). Budget + runs/hour guards are enforced
//! before launch. Ported from the desktop app so both share one path.

use anyhow::{Result, anyhow};
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Stdio};

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ── Budget + rate guards (read .conductor/{spend,budget,runrate}.json) ──────────

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

fn group_spend(repo: &Path) -> f64 {
    read_json(&repo.join(".conductor/spend.json"))
        .and_then(|v| v.get("total_usd").and_then(Value::as_f64))
        .unwrap_or(0.0)
}
fn group_budget(repo: &Path) -> f64 {
    read_json(&repo.join(".conductor/budget.json"))
        .and_then(|v| v.get("limit_usd").and_then(Value::as_f64))
        .unwrap_or(0.0)
}
fn group_rate_limit(repo: &Path) -> i64 {
    read_json(&repo.join(".conductor/budget.json"))
        .and_then(|v| v.get("max_per_hour").and_then(Value::as_i64))
        .unwrap_or(0)
}
fn runs_last_hour(repo: &Path) -> i64 {
    let now = now_secs();
    read_json(&repo.join(".conductor/runrate.json"))
        .and_then(|v| {
            v.get("runs").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_i64)
                    .filter(|t| now - t < 3600)
                    .count() as i64
            })
        })
        .unwrap_or(0)
}

/// True if the group's $ budget is set (>0) and reached.
pub fn budget_exhausted(repo: &Path) -> bool {
    let limit = group_budget(repo);
    limit > 0.0 && group_spend(repo) >= limit
}
/// True if the group's runs/hour cap is set (>0) and reached.
pub fn rate_exhausted(repo: &Path) -> bool {
    let lim = group_rate_limit(repo);
    lim > 0 && runs_last_hour(repo) >= lim
}

fn add_spend(repo: &Path, cost: f64) {
    if cost <= 0.0 {
        return;
    }
    let cdir = repo.join(".conductor");
    let _ = std::fs::create_dir_all(&cdir);
    let cur = read_json(&cdir.join("spend.json"));
    let total = cur
        .as_ref()
        .and_then(|v| v.get("total_usd").and_then(Value::as_f64))
        .unwrap_or(0.0)
        + cost;
    let runs = cur
        .as_ref()
        .and_then(|v| v.get("runs").and_then(Value::as_i64))
        .unwrap_or(0)
        + 1;
    let _ = std::fs::write(
        cdir.join("spend.json"),
        serde_json::json!({ "total_usd": total, "runs": runs, "updated_at": now_secs() })
            .to_string(),
    );
}

fn record_run(repo: &Path) {
    let cdir = repo.join(".conductor");
    let _ = std::fs::create_dir_all(&cdir);
    let now = now_secs();
    let mut runs: Vec<i64> = read_json(&cdir.join("runrate.json"))
        .and_then(|v| {
            v.get("runs")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_i64).collect())
        })
        .unwrap_or_default();
    runs.push(now);
    runs.retain(|t| now - t < 3600);
    let _ = std::fs::write(
        cdir.join("runrate.json"),
        serde_json::json!({ "runs": runs }).to_string(),
    );
}

// ── claude resolution + per-agent metadata ─────────────────────────────────────

fn claude_bin() -> String {
    std::env::var("CLAUDE_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "claude".to_string())
}

/// The agent's stored claude session id (for `--resume`), if any.
fn agent_session_id(logdir: &Path, window: &str) -> Option<String> {
    read_json(&logdir.join(format!("{window}.meta.json")))
        .and_then(|v| {
            v.get("session_id")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .filter(|s| !s.is_empty())
}

/// Pull (session_id, cost_usd, duration_ms) from the final `result` event.
fn parse_claude_meta(raw: &str) -> (Option<String>, f64, i64) {
    raw.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .find(|v| {
            v.get("result").is_some() || v.get("type").and_then(Value::as_str) == Some("result")
        })
        .map(|v| {
            (
                v.get("session_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from),
                v.get("total_cost_usd")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                v.get("duration_ms").and_then(Value::as_i64).unwrap_or(0),
            )
        })
        .unwrap_or((None, 0.0, 0))
}

/// Run mode for the group: "safe" (plan only) vs "autonomous" (default).
pub fn run_mode(repo: &Path) -> String {
    std::fs::read_to_string(repo.join(".conductor/run_mode"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Set the group run mode ("safe" | "autonomous").
pub fn set_run_mode(repo: &Path, mode: &str) -> std::io::Result<()> {
    let cdir = repo.join(".conductor");
    std::fs::create_dir_all(&cdir)?;
    std::fs::write(cdir.join("run_mode"), mode)
}

// ── The launcher ───────────────────────────────────────────────────────────────

/// Launch agent `window` headlessly. Non-blocking: spawns the agent + a reaper
/// thread that finalizes status/cost on exit, and returns immediately so the
/// caller (the TUI) keeps running while the agent works + its log streams.
/// `message` resumes the agent with a teammate prompt; `None` works the task.
pub fn run_agent(repo: &Path, window: &str, message: Option<&str>) -> Result<()> {
    let logdir = repo.join(".conductor").join("agents");
    let _ = std::fs::create_dir_all(&logdir);
    let statusfile = logdir.join(format!("{window}.status"));

    if budget_exhausted(repo) {
        let _ = std::fs::write(&statusfile, "failed:budget");
        return Err(anyhow!(
            "budget reached (${:.2} of ${:.2})",
            group_spend(repo),
            group_budget(repo)
        ));
    }
    if rate_exhausted(repo) {
        let _ = std::fs::write(&statusfile, "failed:ratelimit");
        return Err(anyhow!(
            "rate limit reached ({} runs in the last hour)",
            runs_last_hour(repo)
        ));
    }

    // Resolve the agent's worktree + task from swarm.json.
    let swarm =
        read_json(&repo.join(".conductor/swarm.json")).ok_or_else(|| anyhow!("no swarm.json"))?;
    let agent = swarm
        .get("agents")
        .and_then(Value::as_array)
        .and_then(|a| {
            a.iter()
                .find(|x| x.get("window").and_then(Value::as_str) == Some(window))
        })
        .ok_or_else(|| anyhow!("agent @{window} not found"))?;
    let worktree = agent
        .get("worktree")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("agent has no worktree"))?
        .to_string();
    let task = agent
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let prompt = match message {
        Some(m) if !m.trim().is_empty() => format!(
            "You are agent @{window} in a Ganglia squad (your worktree is this folder). \
A teammate says:\n\n{m}\n\nRespond and act on it. Call squad_say(to='human', text='...') \
to post your reply to the group chat. Use the gng code_* MCP tools, not raw file reads. \
You keep your prior session across runs (resumed automatically) — continue from where you \
left off; recall earlier context with code_memory if needed."
        ),
        _ => format!(
            "You are agent @{window} in a Ganglia squad working in this worktree.\n\n\
Task: {task}\n\nWork the task, then COMMIT it in this worktree (git add -A && git commit -m \"...\"). \
             Uncommitted work is NOT merged and is deleted when the squad is torn down. \
             Post progress, results, or questions to the group with \
squad_say(to='human', text='...'). Use the gng code_* MCP tools, not raw file reads."
        ),
    };

    record_run(repo);

    let logfile = logdir.join(format!("{window}.log"));
    // Append (don't truncate) so an agent's transcript survives across runs and
    // resumes — truncating here wiped history and made agents "start from 0".
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&logfile)?;
    let err = out.try_clone()?;

    let perm = if run_mode(repo) == "safe" {
        "plan"
    } else {
        "bypassPermissions"
    };
    let mut args: Vec<String> = vec![
        "-p".into(),
        prompt,
        "--permission-mode".into(),
        perm.into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
    ];
    if let Some(sid) = agent_session_id(&logdir, window) {
        args.push("--resume".into());
        args.push(sid);
    }

    let mut cmd = Command::new(claude_bin());
    cmd.args(&args)
        .current_dir(&worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    // Claude Code refuses bypassPermissions (= --dangerously-skip-permissions) when
    // running as root — which is how squad agents commonly run (servers, Docker, CI).
    // IS_SANDBOX=1 is Claude Code's escape hatch; the agent is already confined to an
    // isolated git worktree, so this is the intended use. Without it the agent dies at
    // spawn (exit 1) with no MCP and no reply, leaving only a `failed:exit 1` status.
    if perm == "bypassPermissions" {
        cmd.env("IS_SANDBOX", "1");
    }
    // Identify the agent to itself so squad_add_member can attribute invites
    // to the right member and enforce the per-agent invite cap.
    cmd.env("GNG_SQUAD_WINDOW", window);
    let child = cmd.spawn().map_err(|e| {
        let _ = std::fs::write(&statusfile, format!("failed:claude not found ({e})"));
        anyhow!("failed to launch claude ({e}); install Claude Code or set CLAUDE_BIN")
    })?;

    let _ = std::fs::write(&statusfile, format!("running:{}", child.id()));

    // Reaper: finalize status + meter cost on exit, off the caller's thread.
    let repo_t = repo.to_path_buf();
    let win = window.to_string();
    let logfile_t = logfile.clone();
    let launch_ts = now_secs();
    std::thread::spawn(move || {
        let mut child = child;
        let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
        let raw = std::fs::read_to_string(&logfile_t).unwrap_or_default();
        let (sid, cost, dur) = parse_claude_meta(&raw);
        add_spend(&repo_t, cost);
        let logdir = repo_t.join(".conductor").join("agents");
        let _ = std::fs::write(
            logdir.join(format!("{win}.meta.json")),
            serde_json::json!({
                "session_id": sid, "cost_usd": cost, "duration_ms": dur, "last_run_at": launch_ts,
            })
            .to_string(),
        );
        report_agent_issue(&win, code, &raw);
        let status = if code == 0 {
            format!("done:{code}")
        } else {
            format!("failed:exit {code}")
        };
        let _ = std::fs::write(logdir.join(format!("{win}.status")), status);
    });

    Ok(())
}

/// Stop a running agent (best-effort SIGTERM via its recorded pid).
pub fn stop_agent(repo: &Path, window: &str) -> Result<()> {
    let statusfile = repo
        .join(".conductor")
        .join("agents")
        .join(format!("{window}.status"));
    let pid = std::fs::read_to_string(&statusfile)
        .ok()
        .and_then(|s| s.trim().strip_prefix("running:").map(|p| p.to_string()))
        .and_then(|p| p.parse::<i32>().ok());
    if let Some(pid) = pid {
        // SIGTERM via kill(1) — portable enough for the CLI hosts.
        let _ = Command::new("kill").arg(pid.to_string()).output();
        let _ = std::fs::write(&statusfile, "done:stopped");
    }
    Ok(())
}

/// Per-agent status string ("running:<pid>" | "done:<code>" | "failed:<msg>" | "").
pub fn agent_status(repo: &Path, window: &str) -> String {
    std::fs::read_to_string(
        repo.join(".conductor")
            .join("agents")
            .join(format!("{window}.status")),
    )
    .unwrap_or_default()
    .trim()
    .to_string()
}

/// Is this agent's recorded process still alive?
///
/// The `.status` file outlives the process it names — a finished or killed run leaves
/// `running:<pid>` behind — so a caller that trusts the file alone will happily spawn a
/// second `claude` for an agent it believes is stopped. Check the pid, not the file.
pub fn agent_alive(repo: &Path, window: &str) -> bool {
    let Some(pid) = agent_status(repo, window)
        .strip_prefix("running:")
        .and_then(|p| p.trim().parse::<i32>().ok())
    else {
        return false;
    };
    pid_alive(pid)
}

#[cfg(unix)]
pub(crate) fn pid_alive(pid: i32) -> bool {
    unsafe {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        kill(pid, 0) == 0
    }
}

#[cfg(not(unix))]
pub(crate) fn pid_alive(_pid: i32) -> bool {
    false
}

/// Whether a run's raw stream-json log shows a RUN-level model error.
///
/// Matches only the terminal `result` message's error subtypes
/// (`error_max_turns` / `error_during_execution`). Deliberately NOT
/// `"is_error":true` — that appears on every `tool_result` whose tool errored
/// (a failing test, an empty grep, a non-zero git), which is normal agent work
/// and must not be reported as a model error.
fn model_error_in_log(raw: &str) -> bool {
    raw.contains(r#""subtype":"error"#)
}

/// Report a problematic agent run to Sentry so silent, behind-the-scenes failures
/// become visible/monitorable instead of leaving only a status file nobody reads:
///   • the agent died at spawn / exited non-zero,
///   • it ran but its gng MCP never connected, so it had NO code_* tools, or
///   • the model returned an API error.
/// Healthy runs are silent. No-op when Sentry isn't initialized (CI / GL_SENTRY_DSN=0).
fn report_agent_issue(window: &str, code: i32, raw: &str) {
    let mcp_failed = raw.contains(r#""name":"ganglia","status":"failed""#);
    let model_error = model_error_in_log(raw);
    let exited_bad = code != 0;
    if !exited_bad && !mcp_failed && !model_error {
        return; // healthy run — nothing to report
    }
    let tail: String = {
        let lines: Vec<&str> = raw.lines().collect();
        let start = lines.len().saturating_sub(15);
        lines[start..].join("\n")
    };
    let msg = if exited_bad {
        format!("squad agent @{window} run failed (exit {code})")
    } else if mcp_failed {
        format!("squad agent @{window}: gng MCP failed to connect — ran without code_* tools")
    } else {
        format!("squad agent @{window}: model returned an error")
    };
    sentry::with_scope(
        |scope| {
            scope.set_tag("component", "squad_agent");
            scope.set_tag("agent.window", window);
            scope.set_extra("exit_code", code.into());
            scope.set_extra("gng_mcp_failed", mcp_failed.into());
            scope.set_extra("model_error", model_error.into());
            scope.set_extra("log_tail", tail.into());
        },
        || {
            sentry::capture_message(&msg, sentry::Level::Warning);
        },
    );
}

#[cfg(test)]
mod report_tests {
    use super::model_error_in_log;

    #[test]
    fn tool_result_error_is_not_a_model_error() {
        // A tool_result with is_error:true (a failing tool) on an otherwise
        // successful run must NOT count as a model error.
        let raw = "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"is_error\":true}]}}\n{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}";
        assert!(!model_error_in_log(raw));
    }

    #[test]
    fn run_level_error_subtype_is_a_model_error() {
        let raw = "{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true}";
        assert!(model_error_in_log(raw));
    }
}
