//! `gng hook <name>` — native, dependency-free replacements for the python3 hook
//! scripts (slice A). Each reads the Claude Code hook JSON on stdin and writes a
//! decision JSON on stdout (empty output + exit 0 = allow). No external runtime
//! needed, so hooks work on machines without python3.

use serde_json::{Value, json};
use std::io::Read;
use std::path::Path;

/// Code-file extensions the tool-discipline blockers gate on.
const CODE_EXTS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go", "rb", "java", "kt", "kts", "scala",
    "php", "cs", "cpp", "cc", "cxx", "c", "h", "hpp", "hh", "swift", "m", "mm", "dart", "lua",
    "jl", "hs", "ex", "exs", "zig",
];

fn read_stdin_json() -> Value {
    let mut s = String::new();
    let _ = std::io::stdin().read_to_string(&mut s);
    serde_json::from_str(&s).unwrap_or_else(|_| json!({}))
}

fn emit(v: Value) {
    println!("{v}");
}

/// Hard-block a tool call. Never returns.
///
/// `permissionDecision: "deny"` alone is NOT enough: it is a *permission*
/// decision, and bypass-permissions mode skips permission decisions wholesale,
/// which silently switches every tool-discipline guard off. (Diagnostic: the
/// Stop save-gate, which uses `decision: "block"`, keeps firing under bypass
/// while these guards do not.)
///
/// So we block three ways and let whichever the host honors win:
///   1. `permissionDecision` — rich reason in the permission UI (normal mode).
///   2. `decision: "block"`  — the non-permission blocking form.
///   3. exit code 2 + stderr — a process-level block PreToolUse honors
///      regardless of permission mode; stderr is surfaced to the model.
fn deny(reason: &str) -> ! {
    emit(deny_payload(reason));
    eprintln!("{reason}");
    std::process::exit(2);
}

/// The stdout payload for a hard block. Split out from [`deny`] so it stays
/// unit-testable — `deny` itself can't be called from a test because it exits.
fn deny_payload(reason: &str) -> Value {
    json!({
        "permissionDecision": "deny",
        "permissionDecisionReason": reason,
        "decision": "block",
        "reason": reason,
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        },
    })
}

fn cwd_of(d: &Value) -> String {
    d.get("cwd")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.display().to_string())
        })
        .unwrap_or_default()
}

/// scope_gate: only act inside an initialized gng project (cwd has .gng.json).
fn in_gng_project(d: &Value) -> bool {
    Path::new(&cwd_of(d)).join(".gng.json").exists()
}

fn tool_name(d: &Value) -> &str {
    d.get("tool_name").and_then(Value::as_str).unwrap_or("")
}

fn tool_file_path(d: &Value) -> String {
    d.get("tool_input")
        .and_then(|t| t.get("file_path"))
        .and_then(Value::as_str)
        .or_else(|| d.get("file_path").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

fn is_code_file(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    CODE_EXTS.contains(&ext.as_str())
}

/// Dispatch `gng hook <name>`. Unknown names are a silent no-op.
pub fn run(name: &str) {
    let d = read_stdin_json();
    match name {
        "ban-memory" => ban_memory(&d),
        "precompact" => precompact(&d),
        "recall-nudge" => recall_nudge(&d),
        "save-nudge" => save_nudge(&d),
        "block" => block(&d),
        "health" => health(&d),
        "save-gate" => save_gate(&d),
        "recall-gate" => recall_gate(&d),
        _ => {}
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Run-dir state files for a project (health/restart/probe-state), hashed the
/// same way the daemon writes them (md5(path)[..16] under ~/.gng/run).
fn run_paths(cwd: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let hash = format!("{:x}", md5::compute(cwd.as_bytes()));
    let h = &hash[..16];
    let run_dir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join(".gng")
        .join("run");
    (
        run_dir.join(format!("{h}.health.json")),
        run_dir.join(format!("{h}.restart.json")),
        run_dir.join(format!("{h}.probe-state.json")),
    )
}

/// Read a JSON int field from a file.
fn json_i64(path: &std::path::Path, key: &str) -> Option<i64> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    v.get(key).and_then(Value::as_i64)
}

/// Classify daemon health from heartbeat age (now − last_heartbeat_at, None if no
/// heartbeat) and whether the daemon process is alive. A busy/swapped daemon
/// (process alive but heartbeat stale) is NOT dead — restarting it would kill
/// in-flight work and force a cold re-index, which is the flap we must avoid.
fn classify_health(hb_age: Option<i64>, pid_alive: bool) -> &'static str {
    match hb_age {
        Some(a) if a <= 60 => "ok",
        Some(a) if pid_alive && a <= 300 => "ok", // alive but busy — leave it
        Some(_) => "stale",
        None => "down",
    }
}

/// Daemon healthy = heartbeat file exists and is ≤60s old.
/// A runtime tick older than this means the daemon's async runtime has stopped
/// turning. Generous enough to ride out a burst of synchronous index work.
const RUNTIME_TICK_MAX_AGE: i64 = 60;

fn daemon_alive(health_path: &std::path::Path, now: i64) -> bool {
    let Some(hb) = json_i64(health_path, "last_heartbeat_at") else {
        return false;
    };
    if now - hb > 60 {
        return false;
    }
    // The heartbeat writer runs on the blocking pool so it survives runtime
    // starvation — which also means it keeps reporting healthy while the serve
    // loop is stuck and no connection is ever answered. The runtime tick is
    // written by an ordinary task, so it stops when the runtime does. Absent on
    // daemons from builds that predate it, which still count as alive.
    match json_i64(health_path, "last_runtime_tick_at") {
        Some(tick) => now - tick <= RUNTIME_TICK_MAX_AGE,
        None => true,
    }
}

/// Path of the marker proving the MCP bridge is actually serving tools for this
/// project. Written by the MCP tool dispatcher, read by the gates below.
pub(crate) fn mcp_marker_path(cwd: &str) -> std::path::PathBuf {
    let hash = format!("{:x}", md5::compute(cwd.as_bytes()));
    let run_dir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join(".gng")
        .join("run");
    run_dir.join(format!("{}.mcp.json", &hash[..16]))
}

/// Record that a tool call was just served. Throttled — this runs on every call.
pub(crate) fn touch_mcp_marker(cwd: &str) {
    let p = mcp_marker_path(cwd);
    if let Ok(md) = std::fs::metadata(&p)
        && let Ok(modified) = md.modified()
        && let Ok(age) = modified.elapsed()
        && age.as_secs() < 30
    {
        return;
    }
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&p, format!("{{\"last_tool_at\":{}}}\n", now_secs()));
}

/// True when the MCP bridge served a tool call recently enough that demanding
/// another one is reasonable.
///
/// A live daemon is NOT sufficient evidence. When the MCP handshake fails the
/// daemon stays perfectly healthy while the code_* tools do not exist in the
/// session at all — and a gate that keys off the daemon then demands a tool that
/// cannot be called, locking the user out of Edit/Write/Bash with no way to
/// comply and no way to undo it. Absent or stale marker means we do not know, so
/// callers degrade OPEN.
fn mcp_serving(cwd: &str, now: i64) -> bool {
    json_i64(&mcp_marker_path(cwd), "last_tool_at")
        .map(|t| now - t <= 900)
        .unwrap_or(false)
}

/// Global UserPromptSubmit: daemon health probe — self-heal + edge-triggered
/// behavior notices on state transitions only.
/// True when a Ganglia MCP server is actually reachable for this project.
///
/// Deny is only safe when the replacement exists. If the server is down,
/// denying Read/Grep/Glob/Edit/Bash leaves the agent with no file tools at all
/// and turns a recoverable blip into a dead session — so the enforcement hooks
/// degrade open. Checked cheapest-first: session pidfile, daemon heartbeat,
/// then recent tool traffic.
fn mcp_reachable(cwd: &str, now: i64) -> bool {
    if session_pid_alive(cwd) {
        return true;
    }
    let (health_path, _, _) = run_paths(cwd);
    daemon_alive(&health_path, now) || mcp_serving(cwd, now)
}

/// `gng mcp` writes `.gng/gng.pid` on start and removes it on exit, so a live
/// pid there means a server is serving this project right now.
fn session_pid_alive(cwd: &str) -> bool {
    std::fs::read_to_string(Path::new(cwd).join(".gng").join("gng.pid"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .is_some_and(pid_is_alive)
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(not(unix))]
fn pid_is_alive(_pid: u32) -> bool {
    false
}

fn health(d: &Value) {
    let cwd = cwd_of(d);
    if cwd.is_empty() || !Path::new(&cwd).join(".gng.json").exists() {
        return;
    }
    let (hp, lk, sp) = run_paths(&cwd);
    let now = now_secs();

    // Is the daemon PROCESS still alive? (heartbeat staleness alone can't tell a
    // dead daemon from a busy/swapped-out one).
    let pid_alive = json_i64(&hp, "pid")
        .map(|p| Path::new(&format!("/proc/{p}")).exists())
        .unwrap_or(false);
    let hb_age = json_i64(&hp, "last_heartbeat_at").map(|hb| now - hb);
    let status = classify_health(hb_age, pid_alive);

    let mut last_attempt = json_i64(&lk, "at").unwrap_or(0);
    let mut attempts = json_i64(&lk, "n").unwrap_or(0);
    if status != "ok" {
        if now - last_attempt >= 30 && attempts < 10 {
            if let Some(parent) = hp.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let exe = std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "gng".to_string());
            let _ = std::process::Command::new(exe)
                .args(["daemon", "start", "-p", &cwd])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            attempts += 1;
            last_attempt = now;
            let _ = std::fs::write(
                &lk,
                json!({ "at": last_attempt, "n": attempts }).to_string(),
            );
        }
    } else {
        let _ = std::fs::remove_file(&lk);
    }

    let eff = if status == "ok" {
        "ok"
    } else if attempts >= 10 {
        "dead"
    } else {
        "unhealthy"
    };

    let prev = std::fs::read_to_string(&sp)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("state").and_then(Value::as_str).map(String::from))
        .unwrap_or_else(|| "ok".to_string());
    if eff == prev {
        return;
    }
    let _ = std::fs::write(&sp, json!({ "state": eff }).to_string());

    let msg = match eff {
        "unhealthy" => format!(
            "NOTICE: gng MCP daemon is unavailable (restart attempted, {attempts}/10). \
             Behavior for this and following prompts until recovery: \
             (1) Do NOT call code_* MCP tools — they will fail with transport errors. \
             (2) Do NOT fall back to native Read/Grep/Glob for code files — project hooks block them. \
             (3) If the user asks for code work, explain the daemon is recovering (~15s) and wait. \
             (4) You will be notified again when the daemon recovers or fails permanently."
        ),
        "dead" => format!(
            "NOTICE: gng MCP daemon failed to recover after 10 restart attempts. \
             Stop trying code_* tools entirely for this session. \
             Tell the user: the daemon is down, ask them to run `gng daemon status -p {cwd}` \
             and check `~/.gng/logs/daemon.log` for the failure cause. Do not retry until they confirm it is back."
        ),
        _ => "NOTICE: gng MCP daemon recovered. Normal flow resumed — code_* tools and project hooks are active again."
            .to_string(),
    };
    emit(
        json!({ "hookSpecificOutput": { "hookEventName": "UserPromptSubmit", "additionalContext": msg } }),
    );
}

/// Scoped Stop: block stopping with unsaved work — unless the daemon is dead
/// (degrade open) or a save already happened.
fn save_gate(d: &Value) {
    // Scope gate. These hooks are installed globally, so every one must decide
    // for itself whether it is inside an initialized gng project — the scoping
    // cannot live in *where* the hook is installed, or enforcement freezes at
    // install time and never picks up a newer binary's rules.
    if !in_gng_project(d) {
        return;
    }
    if d.get("stop_hook_active")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return;
    }
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let (hp, _, _) = run_paths(&cwd);
    if !daemon_alive(&hp, now_secs()) || !mcp_serving(&cwd, now_secs()) {
        return;
    }
    let t = d
        .get("transcript_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    if t.is_empty() || !Path::new(t).is_file() {
        return;
    }
    let content = std::fs::read_to_string(t).unwrap_or_default();
    if content.matches("\"type\":\"tool_use\"").count() < 3 {
        return;
    }
    if content.contains("\"action\":\"save\"") {
        return;
    }
    emit(json!({ "decision": "block", "reason":
        "Session has unsaved work. Call code_memory(action=\"save\", text=\"...\") with key findings before stopping." }));
}

/// Scoped PreToolUse(Edit|Write|Bash): require a recall before editing — unless
/// the daemon is dead (degrade open) or a recall already happened.
fn recall_gate(d: &Value) {
    // Scope gate. These hooks are installed globally, so every one must decide
    // for itself whether it is inside an initialized gng project — the scoping
    // cannot live in *where* the hook is installed, or enforcement freezes at
    // install time and never picks up a newer binary's rules.
    if !in_gng_project(d) {
        return;
    }
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let (hp, _, _) = run_paths(&cwd);
    if !daemon_alive(&hp, now_secs()) || !mcp_serving(&cwd, now_secs()) {
        return;
    }
    let t = d
        .get("transcript_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    if t.is_empty() || !Path::new(t).is_file() {
        return;
    }
    let content = std::fs::read_to_string(t).unwrap_or_default();
    if content.matches("\"type\":\"tool_use\"").count() < 5 {
        return;
    }
    if content.contains("\"action\":\"recall\"") {
        return;
    }
    deny(
        "No recall yet. Call code_memory(action=\"recall\", text=\"project context\") first to restore session state before editing.",
    );
}

/// Global PreToolUse(Write|Edit): deny direct writes to a project's memory dir.
fn ban_memory(d: &Value) {
    // Scope gate. These hooks are installed globally, so every one must decide
    // for itself whether it is inside an initialized gng project — the scoping
    // cannot live in *where* the hook is installed, or enforcement freezes at
    // install time and never picks up a newer binary's rules.
    if !in_gng_project(d) {
        return;
    }
    let p = tool_file_path(d);
    if p.contains(".claude/projects/") && p.contains("/memory/") {
        deny(
            "BANNED: do not write to .claude/projects/*/memory/ directly. Use \
             code_memory(action=\"save\") instead — it scopes the memory to the \
             current project automatically.",
        );
    }
}

/// Global PreCompact: checkpoint-save before context is wiped (side effect only —
/// PreCompact has no additionalContext channel, so emit nothing).
fn precompact(d: &Value) {
    let cwd = cwd_of(d);
    if !Path::new(&cwd).join(".gng.json").exists() {
        return;
    }
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "gng".to_string());
    let _ = std::process::Command::new(exe)
        .args(["checkpoint", "save", "-p", &cwd])
        .output();
}

/// Scoped SessionStart: auth-aware recall nudge.
fn recall_nudge(d: &Value) {
    // Scope gate — see block(). Installed globally, so it must decide for itself
    // whether this is an initialized gng project.
    if !in_gng_project(d) {
        return;
    }
    let licensed = dirs::home_dir()
        .map(|h| h.join(".gng").join("license.bin").exists())
        .unwrap_or(false);
    let msg = if licensed {
        "FIRST STEP: call code_memory(action=\"recall\", text=\"project context decisions \
         preferences\") before any work. Restores prior session state. Skip only if user says no recall."
    } else {
        "IMPORTANT: This project uses Ganglia but no license key is set. Tell the user this, then \
         ask them to paste their key (free at https://ganglia.dev/signup). Once they paste it, run \
         the command `gng login <key>` for them via Bash — do not ask them to run it themselves. \
         After running it, tell them to restart Claude Code to activate memory features. Graph tools \
         still work without a key."
    };
    emit(json!({ "additionalContext": msg }));
}

/// Scoped PostToolUse(Bash): soft save nudge after a git commit.
fn save_nudge(d: &Value) {
    // Scope gate — see block(). Installed globally, so it must decide for itself
    // whether this is an initialized gng project.
    if !in_gng_project(d) {
        return;
    }
    let cmd = d
        .get("tool_input")
        .and_then(|t| t.get("command"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if regex::Regex::new(r"git\s+commit")
        .map(|re| re.is_match(cmd))
        .unwrap_or(false)
    {
        emit(json!({ "additionalContext":
            "You committed. If this session produced decisions or context worth keeping: call \
             code_memory(action=\"save\", text=\"...\")." }));
    }
}

/// Scoped PreToolUse(Grep|Glob|Read|Edit|Write|Bash): tool-discipline blockers.
/// One handler; the tool is read from stdin so all six matchers share it.
fn block(d: &Value) {
    if !in_gng_project(d) {
        return;
    }
    // Fail open: never deny the only tools left when the server backing the
    // suggested replacement is down.
    if !mcp_reachable(&cwd_of(d), now_secs()) {
        eprintln!(
            "gng: MCP server unreachable for this project — enforcement off, native tools allowed."
        );
        return;
    }
    match tool_name(d) {
        "Grep" => deny(
            "Ganglia is active in this project — use code_grep(pattern=\"...\", max_results=...) \
             instead of Grep. Structured graph lookup, ~95% fewer tokens.",
        ),
        "Glob" => deny(
            "Ganglia is active in this project — use code_files(pattern=\"...\") or \
             code_toc(path=\"...\") instead of Glob. Ganglia has the full file index in-graph.",
        ),
        "Read" => {
            if is_code_file(&tool_file_path(d)) {
                deny(
                    "Ganglia is active — use code_get(name=\"...\") for code files instead of Read. \
                     Reads by symbol, 80–90% fewer tokens. Use Read freely on non-code files (md, json, yml, etc).",
                );
            }
        }
        "Edit" | "Write" => {
            if is_code_file(&tool_file_path(d)) {
                deny(
                    "Ganglia is active — use code_apply_batch for code edits instead of Edit. \
                     Validates against the graph before writing, atomic across all files. (Use Edit freely on docs/configs.)",
                );
            }
        }
        "Bash" => block_bash(d),
        _ => {}
    }
}

fn block_bash(d: &Value) {
    let raw = d
        .get("tool_input")
        .and_then(|t| t.get("command"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    // strip a leading `cd <dir> && ` / `cd <dir>; ` so the real command is matched
    let cmd = match regex::Regex::new(r"^cd\s+\S+\s*(?:&&|;)\s*") {
        Ok(re) => re.replace(raw, "").trim().to_string(),
        Err(_) => raw.to_string(),
    };
    let exts = CODE_EXTS.join("|");
    let checks: Vec<(String, &str)> = vec![
        (
            r"^(?:grep|rg|ag|ack)\b".to_string(),
            "code_grep(pattern=\"...\")",
        ),
        (
            r"^find\b.*(?:-name|-path|-iname)".to_string(),
            "code_files(pattern=\"...\")",
        ),
        (
            format!(r"^ls\b.*\.({exts})\b"),
            "code_files(pattern=\"...\")",
        ),
        (format!(r"^cat\s+\S+\.({exts})\b"), "code_get(name=\"...\")"),
        (
            format!(r"^head\s+\S+\.({exts})\b"),
            "code_get(name=\"...\", section=\"signature\")",
        ),
        (
            format!(r"^tail\s+\S+\.({exts})\b"),
            "code_get(name=\"...\")",
        ),
        (r"^git\s+diff\b".to_string(), "code_diff_context()"),
        (r"^git\s+log\b".to_string(), "code_changelog(name=\"...\")"),
        (r"^cargo\s+(?:build|check)\b".to_string(), "code_build()"),
        (r"^cargo\s+test\b".to_string(), "code_test()"),
        (r"^cargo\s+clippy\b".to_string(), "code_lint()"),
        (
            r"^(?:npm|pnpm|yarn|bun)\s+(?:test|t)\b".to_string(),
            "code_test()",
        ),
        (
            r"^(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?build\b".to_string(),
            "code_build()",
        ),
        (
            r"^(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?lint\b".to_string(),
            "code_lint()",
        ),
        (
            r"^go\s+(?:test|build|vet)\b".to_string(),
            "code_test() / code_build()",
        ),
        (r"^pytest\b".to_string(), "code_test()"),
    ];
    for (pat, sug) in checks {
        if regex::Regex::new(&pat)
            .map(|re| re.is_match(&cmd))
            .unwrap_or(false)
        {
            deny(&format!(
                "Ganglia is active — use {sug} instead. Stays in graph context, captures impact \
                 analysis on failure, no subprocess overhead."
            ));
        }
    }
}

#[cfg(test)]
mod scope_gate_tests {
    use serde_json::json;

    /// Every hook must be a no-op outside an initialized gng project.
    ///
    /// This is what makes a single global install safe, and it is easy to lose:
    /// the guards are per-function, so one missing guard silently reintroduces a
    /// hook that fires in every directory on the machine. That happened — a
    /// patch reported success while its write never landed, and three functions
    /// shipped ungated.
    ///
    /// If a guard goes missing, the hook reaches `deny`, which calls
    /// `process::exit(2)` and aborts the test binary. An aborted run is the
    /// failure signal; it cannot be mistaken for a pass.
    #[test]
    fn no_hook_fires_outside_a_gng_project() {
        let dir = std::env::temp_dir().join("gng-scope-gate-test");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::remove_file(dir.join(".gng.json"));
        let cwd = dir.display().to_string();

        // Inputs deliberately chosen to trip each hook if it were ungated.
        let grep = json!({"cwd": cwd, "tool_name": "Grep", "tool_input": {"pattern": "x"}});
        super::block(&grep);

        let mem = json!({
            "cwd": cwd,
            "tool_name": "Write",
            "tool_input": {"file_path": "/home/u/.claude/projects/p/memory/a.md"}
        });
        super::ban_memory(&mem);

        let commit = json!({
            "cwd": cwd,
            "tool_name": "Bash",
            "tool_input": {"command": "git commit -m x"}
        });
        super::save_nudge(&commit);
        super::recall_nudge(&commit);

        // Reaching here means every one returned instead of blocking.
    }
}

/// A scratch working directory, unique per process and per call, removed on drop.
///
/// These tests used to hardcode paths like `/tmp/gng-test-marker-fresh-a71`.
/// That is not merely untidy: `mcp_marker_path` hashes the cwd string into a
/// single shared file under `~/.gng/run/`, so a fixed cwd means a fixed marker
/// file. Two `cargo test` runs on one machine — a developer and a self-hosted
/// CI runner sharing a box is the ordinary case — then fight over the same
/// marker, and `scratch` additionally `remove_dir_all`s the other run's fixture
/// mid-assertion. The suite fails for reasons that have nothing to do with the
/// code under test, which is the worst kind of red build.
///
/// Process id plus a counter gives every run, and every test within a run, its
/// own cwd string and therefore its own marker.
#[cfg(test)]
pub(crate) struct TempCwd(std::path::PathBuf);

#[cfg(test)]
impl TempCwd {
    pub(crate) fn new(name: &str) -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }

    /// The cwd as the string form the hook APIs take.
    pub(crate) fn cwd(&self) -> String {
        self.0.display().to_string()
    }
}

#[cfg(test)]
impl std::ops::Deref for TempCwd {
    type Target = std::path::Path;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
impl Drop for TempCwd {
    /// Removes the marker as well as the directory — the marker lives under
    /// `~/.gng/run/`, outside the scratch dir, so dropping the dir alone leaks.
    fn drop(&mut self) {
        let _ = std::fs::remove_file(mcp_marker_path(&self.0.display().to_string()));
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod mcp_marker_tests {
    use super::{TempCwd, mcp_marker_path, mcp_serving, now_secs, touch_mcp_marker};

    /// The lockout guarantee. If we cannot prove the MCP tools are reachable we
    /// must NOT report "serving" — the gates key off this to degrade open. A
    /// live daemon with a failed MCP handshake used to demand code_memory and
    /// block every Edit/Write/Bash with no way to comply.
    #[test]
    fn absent_marker_never_counts_as_serving() {
        let tmp = TempCwd::new("gng-test-marker-absent");
        let cwd = &tmp.cwd();
        let _ = std::fs::remove_file(mcp_marker_path(cwd));
        assert!(
            !mcp_serving(cwd, now_secs()),
            "absent marker must degrade open, not lock the user out"
        );
    }

    /// A stale marker is treated the same as an absent one.
    #[test]
    fn stale_marker_never_counts_as_serving() {
        let tmp = TempCwd::new("gng-test-marker-stale");
        let cwd = &tmp.cwd();
        let p = mcp_marker_path(cwd);
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let long_ago = now_secs() - 4000;
        std::fs::write(&p, format!("{{\"last_tool_at\":{long_ago}}}")).unwrap();
        assert!(
            !mcp_serving(cwd, now_secs()),
            "stale marker must degrade open"
        );
        let _ = std::fs::remove_file(&p);
    }

    /// Once a tool call is actually served, the gates may engage.
    #[test]
    fn touched_marker_counts_as_serving() {
        let tmp = TempCwd::new("gng-test-marker-fresh");
        let cwd = &tmp.cwd();
        let p = mcp_marker_path(cwd);
        let _ = std::fs::remove_file(&p);
        touch_mcp_marker(cwd);
        assert!(mcp_serving(cwd, now_secs()));
        let _ = std::fs::remove_file(&p);
    }
}

#[cfg(test)]
mod deny_contract_tests {
    use super::deny_payload;

    /// A `permissionDecision` alone is skipped wholesale by bypass-permissions
    /// mode, which silently disables every tool-discipline guard. The payload
    /// must therefore also carry the non-permission `decision: "block"` form.
    /// (`deny` additionally exits 2 — the process-level block — but that can't
    /// be asserted in-process.)
    #[test]
    fn deny_payload_blocks_by_more_than_permission_decision() {
        let v = deny_payload("use code_grep instead");
        assert_eq!(v["permissionDecision"], "deny");
        assert_eq!(
            v["decision"], "block",
            "must not rely on permissionDecision alone — bypass mode skips it"
        );
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
    }

    /// The reason must reach the model through every channel it might read.
    #[test]
    fn deny_payload_repeats_reason_in_each_channel() {
        let r = "use code_get instead of Read";
        let v = deny_payload(r);
        assert_eq!(v["permissionDecisionReason"], r);
        assert_eq!(v["reason"], r);
        assert_eq!(v["hookSpecificOutput"]["permissionDecisionReason"], r);
    }
}

#[cfg(test)]
mod tests {
    use super::classify_health;

    #[test]
    fn fresh_heartbeat_is_ok() {
        assert_eq!(classify_health(Some(10), true), "ok");
        assert_eq!(classify_health(Some(60), false), "ok");
    }

    #[test]
    fn busy_but_alive_daemon_is_not_restarted() {
        // The core fix: stale heartbeat (>60s) but the process is alive → "ok",
        // so the self-heal does NOT churn a busy/swapped-out daemon.
        assert_eq!(classify_health(Some(120), true), "ok");
        assert_eq!(classify_health(Some(299), true), "ok");
    }

    #[test]
    fn dead_process_with_stale_heartbeat_is_restarted() {
        assert_eq!(classify_health(Some(120), false), "stale");
    }

    #[test]
    fn wedged_alive_daemon_eventually_restarts() {
        // Alive but stale for >5min → genuinely wedged → escalate.
        assert_eq!(classify_health(Some(301), true), "stale");
    }

    #[test]
    fn no_heartbeat_is_down() {
        assert_eq!(classify_health(None, false), "down");
        assert_eq!(classify_health(None, true), "down");
    }
}

#[cfg(test)]
mod fail_open_tests {
    use super::{mcp_marker_path, mcp_reachable, now_secs, touch_mcp_marker};
    use serde_json::json;

    /// A throwaway project root that looks like a gng project (so the scope
    /// gate lets the hook run) but has no server behind it.
    /// Returns a guard: hold it for the duration of the test. Dropping it
    /// removes both the directory and the marker keyed to it.
    fn scratch(name: &str) -> super::TempCwd {
        let dir = super::TempCwd::new(name);
        std::fs::create_dir_all(dir.join(".gng")).unwrap();
        std::fs::write(dir.join(".gng.json"), "{}").unwrap();
        let _ = std::fs::remove_file(mcp_marker_path(&dir.cwd()));
        dir
    }

    #[test]
    fn a_project_with_no_running_server_is_not_reachable() {
        let dir = scratch("gng-failopen-none");
        assert!(
            !mcp_reachable(&dir.display().to_string(), now_secs()),
            "no pidfile, no heartbeat, no tool traffic => the server is down"
        );
    }

    #[test]
    fn a_live_session_pidfile_makes_it_reachable() {
        let dir = scratch("gng-failopen-pid");
        std::fs::write(dir.join(".gng/gng.pid"), std::process::id().to_string()).unwrap();
        assert!(mcp_reachable(&dir.display().to_string(), now_secs()));
    }

    #[test]
    fn a_pidfile_left_by_a_dead_server_is_not_reachable() {
        let dir = scratch("gng-failopen-deadpid");
        // i32::MAX is above every platform's pid_max, so it can never be live.
        std::fs::write(dir.join(".gng/gng.pid"), "2147483647").unwrap();
        assert!(
            !mcp_reachable(&dir.display().to_string(), now_secs()),
            "a pidfile left behind by a crashed server must not gate the user out"
        );
    }

    #[test]
    fn recent_tool_traffic_makes_it_reachable() {
        let dir = scratch("gng-failopen-marker");
        let cwd = dir.display().to_string();
        touch_mcp_marker(&cwd);
        assert!(mcp_reachable(&cwd, now_secs()));
    }

    #[test]
    fn block_degrades_open_when_the_server_is_down() {
        // The whole point of the gate: denying Read/Grep/Bash is only safe when
        // code_* is actually callable. If this regresses, block() reaches deny()
        // -> process::exit(2) and the test binary dies mid-run.
        let dir = scratch("gng-failopen-block");
        let cwd = dir.cwd();

        super::block(&json!({"cwd": cwd, "tool_name": "Grep", "tool_input": {"pattern": "x"}}));
        super::block(&json!({"cwd": cwd, "tool_name": "Glob", "tool_input": {"pattern": "*.rs"}}));
        super::block(&json!({
            "cwd": cwd, "tool_name": "Read", "tool_input": {"file_path": "/tmp/x.rs"}
        }));
        super::block(&json!({
            "cwd": cwd, "tool_name": "Edit", "tool_input": {"file_path": "/tmp/x.rs"}
        }));
        super::block(&json!({
            "cwd": cwd, "tool_name": "Bash", "tool_input": {"command": "rg foo"}
        }));
    }
}

#[cfg(test)]
mod serve_liveness_tests {
    use super::{daemon_alive, now_secs};

    fn health(name: &str, body: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn a_fresh_heartbeat_from_a_stuck_runtime_is_not_alive() {
        // The heartbeat writer runs on the blocking pool precisely so it
        // survives runtime starvation — which means it keeps saying "healthy"
        // while the serve loop is stuck and nothing is being answered. The
        // runtime tick is what distinguishes the two.
        let now = now_secs();
        let p = health(
            "gng-health-stuck.json",
            &format!(
                r#"{{"last_heartbeat_at":{now},"last_runtime_tick_at":{}}}"#,
                now - 600
            ),
        );
        assert!(
            !daemon_alive(&p, now),
            "a daemon whose runtime stopped turning must not read as alive"
        );
    }

    #[test]
    fn a_fresh_heartbeat_and_a_turning_runtime_is_alive() {
        let now = now_secs();
        let p = health(
            "gng-health-ok.json",
            &format!(r#"{{"last_heartbeat_at":{now},"last_runtime_tick_at":{now}}}"#),
        );
        assert!(daemon_alive(&p, now));
    }

    #[test]
    fn an_older_daemon_without_the_field_still_reads_as_alive() {
        // Backwards compatibility: a daemon from a build that predates the
        // runtime tick writes no such field, and must not be declared dead.
        let now = now_secs();
        let p = health(
            "gng-health-legacy.json",
            &format!(r#"{{"last_heartbeat_at":{now}}}"#),
        );
        assert!(daemon_alive(&p, now));
    }

    #[test]
    fn a_stale_heartbeat_is_still_not_alive() {
        let now = now_secs();
        let p = health(
            "gng-health-stale.json",
            &format!(
                r#"{{"last_heartbeat_at":{},"last_runtime_tick_at":{now}}}"#,
                now - 600
            ),
        );
        assert!(!daemon_alive(&p, now));
    }
}
