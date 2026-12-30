// gng doctor — diagnose broken MCP wiring across every supported client.
//
// One line per check, PASS/WARN/FAIL/SKIP, plain and grep-able. Exit code
// is non-zero when any check FAILs. Read-only: never repairs anything —
// every failing line carries the one command that fixes it.
//
// Failure modes covered (the top support-ticket generators):
//   1. gng binary missing from PATH (client configs invoke bare `gng`)
//   2. per-client MCP config entry missing / malformed (all 9 clients)
//   3. index missing or empty for the current project
//   4. stale session pidfile (.gng/gng.pid pointing at a dead process)
//   5. stale daemon socket (~/.gng/run/<hash>.sock with no listener)
//   6. duplicate ganglia registration across Claude Code scopes
//      (user ~/.claude.json, project .mcp.json, local projects.<path>)
//   7. node missing from PATH (breaks the npm-shim install path)

use std::path::{Path, PathBuf};

use crate::install::{self, ConfigState};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Status {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::Warn => "WARN",
            Status::Fail => "FAIL",
            Status::Skip => "SKIP",
        }
    }
}

struct Check {
    status: Status,
    area: &'static str,
    detail: String,
    fix: Option<String>,
}

impl Check {
    fn new(status: Status, area: &'static str, detail: impl Into<String>) -> Self {
        Check {
            status,
            area,
            detail: detail.into(),
            fix: None,
        }
    }

    fn with_fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

/// Run every check against `project_root`. Returns the process exit code:
/// 0 when nothing FAILed, 1 otherwise.
pub fn run(project_root: &Path) -> i32 {
    let root = std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    println!(
        "gng doctor v{} -- project {}",
        env!("CARGO_PKG_VERSION"),
        root.display()
    );
    println!();

    let mut checks: Vec<Check> = Vec::new();
    checks.push(check_binary());
    if let Some(c) = check_update_cache() {
        checks.push(c);
    }
    checks.push(check_node());
    checks.extend(check_clients(&root));
    checks.push(check_index(&root));
    checks.push(check_session(&root));
    checks.push(check_daemon(&root));
    if let Some(c) = check_mcp_portable(&root) {
        checks.push(c);
    }
    if let Some(c) = check_claude_scopes(&root) {
        checks.push(c);
    }

    let width = checks.iter().map(|c| c.area.len()).max().unwrap_or(8);
    let (mut pass, mut warn, mut fail, mut skip) = (0u32, 0u32, 0u32, 0u32);
    for c in &checks {
        match c.status {
            Status::Pass => pass += 1,
            Status::Warn => warn += 1,
            Status::Fail => fail += 1,
            Status::Skip => skip += 1,
        }
        match &c.fix {
            Some(fix) => println!(
                "{} {:<width$}  {} -- fix: {}",
                c.status.label(),
                c.area,
                c.detail,
                fix,
                width = width
            ),
            None => println!(
                "{} {:<width$}  {}",
                c.status.label(),
                c.area,
                c.detail,
                width = width
            ),
        }
    }
    println!();
    println!(
        "summary: {} pass, {} warn, {} fail, {} skip",
        pass, warn, fail, skip
    );
    if fail > 0 { 1 } else { 0 }
}

// ── individual checks ────────────────────────────────────────────────────

/// 1. Every client config invokes bare `gng` — it must resolve on PATH.
fn check_binary() -> Check {
    match which("gng") {
        Some(p) => Check::new(
            Status::Pass,
            "binary",
            format!(
                "gng on PATH ({}) v{}",
                p.display(),
                env!("CARGO_PKG_VERSION")
            ),
        ),
        None => Check::new(
            Status::Fail,
            "binary",
            "gng not found on PATH (client configs invoke bare `gng`)",
        )
        .with_fix("npx @ganglia/cli@latest install --global, or add the gng install dir to PATH"),
    }
}

/// Newer version already known from the 24h update-check cache? No network.
fn check_update_cache() -> Option<Check> {
    let path = dirs::home_dir()?.join(".gng").join("version_check.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = raw.parse().ok()?;
    let latest = v.get("latest_seen")?.as_str()?.trim().to_string();
    if !latest.is_empty() && version_newer(env!("CARGO_PKG_VERSION"), &latest) {
        Some(
            Check::new(
                Status::Warn,
                "update",
                format!(
                    "v{} available (you have v{})",
                    latest,
                    env!("CARGO_PKG_VERSION")
                ),
            )
            .with_fix("gng update"),
        )
    } else {
        None
    }
}

/// 7. The npm shim (`npx @ganglia/cli`) needs node at runtime.
fn check_node() -> Check {
    match which("node") {
        Some(p) => Check::new(
            Status::Pass,
            "runtime",
            format!("node on PATH ({})", p.display()),
        ),
        None => Check::new(
            Status::Warn,
            "runtime",
            "node not on PATH -- the npm shim (npx @ganglia/cli) cannot run",
        )
        .with_fix("install Node 18+, or use: curl -fsSL https://ganglia.dev/install.sh | bash"),
    }
}

/// 2. Per-client MCP wiring — one line per supported client.
fn check_clients(root: &Path) -> Vec<Check> {
    let mut out = Vec::new();
    let mut detected = 0usize;
    let mut configured = 0usize;
    for w in install::all_writers() {
        let name = w.name();
        if !w.is_installed() {
            out.push(Check::new(
                Status::Skip,
                "client",
                format!("{}: not detected", name),
            ));
            continue;
        }
        detected += 1;
        let cfg = w
            .config_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unknown path>".into());
        let mut state = w.check_ganglia();
        // Claude Code local/project-scope registrations live outside the
        // top-level mcpServers key the writer checks.
        if !matches!(state, ConfigState::Configured)
            && name == "Claude Code"
            && !claude_scopes_for(root).is_empty()
        {
            state = ConfigState::Configured;
        }
        match state {
            ConfigState::Configured => {
                configured += 1;
                out.push(Check::new(
                    Status::Pass,
                    "client",
                    format!("{}: ganglia entry present ({})", name, cfg),
                ));
            }
            ConfigState::MissingEntry => out.push(
                Check::new(
                    Status::Warn,
                    "client",
                    format!("{}: no ganglia entry in {}", name, cfg),
                )
                .with_fix("gng register"),
            ),
            ConfigState::NoConfigFile => out.push(
                Check::new(
                    Status::Warn,
                    "client",
                    format!("{}: config file not created yet ({})", name, cfg),
                )
                .with_fix("gng register"),
            ),
            ConfigState::Malformed(e) => out.push(
                Check::new(
                    Status::Fail,
                    "client",
                    format!("{}: config unreadable ({}): {}", name, cfg, e),
                )
                .with_fix(format!(
                    "repair the syntax in {} then rerun: gng register",
                    cfg
                )),
            ),
        }
    }
    if detected > 0 && configured == 0 {
        out.push(
            Check::new(
                Status::Fail,
                "client",
                "no detected client has a ganglia MCP entry",
            )
            .with_fix("gng register (writes the entry into every detected client)"),
        );
    }
    out
}

/// 3. Does this project have a built, non-empty graph?
fn check_index(root: &Path) -> Check {
    let graph = crate::backend::resolve_cozo_path(root);
    if !graph.exists() {
        return Check::new(
            Status::Warn,
            "index",
            format!("no graph for this project yet ({})", graph.display()),
        )
        .with_fix("connect an MCP client (indexes automatically) or run: gng watch");
    }
    let state = crate::change_detector::IndexState::load(root);
    if state.node_count == 0 && state.last_index_at.is_empty() {
        Check::new(
            Status::Warn,
            "index",
            "graph file exists but no completed index recorded -- first index may still be running",
        )
        .with_fix("wait for indexing to finish, or run: gng watch")
    } else {
        Check::new(
            Status::Pass,
            "index",
            format!(
                "graph present ({} nodes, {} edges at last index)",
                state.node_count, state.edge_count
            ),
        )
    }
}

/// 4. A pidfile pointing at a dead process makes the daemon watchdog think
/// a session is attached (or the opposite) — flag it for removal.
fn check_session(root: &Path) -> Check {
    let pid_path = root.join(".gng").join("gng.pid");
    if !pid_path.exists() {
        return Check::new(Status::Pass, "session", "no session pidfile (ok)");
    }
    let raw = std::fs::read_to_string(&pid_path).unwrap_or_default();
    let recorded = raw.trim().parse::<u32>().ok();
    match (recorded, crate::mcp::read_pid_file(root)) {
        (_, Some(live)) => Check::new(
            Status::Pass,
            "session",
            format!("live MCP session (pid {})", live),
        ),
        (Some(dead), None) => Check::new(
            Status::Fail,
            "session",
            format!(
                "stale pidfile {} (pid {} is dead)",
                pid_path.display(),
                dead
            ),
        )
        .with_fix(format!("rm {}", pid_path.display())),
        (None, None) => Check::new(
            Status::Fail,
            "session",
            format!("unreadable pidfile {}", pid_path.display()),
        )
        .with_fix(format!("rm {}", pid_path.display())),
    }
}

/// 5. A socket file with no listener makes clients hang on connect.
fn check_daemon(root: &Path) -> Check {
    let sock = crate::daemon::socket_path(root);
    if !sock.exists() {
        Check::new(Status::Pass, "daemon", "no daemon socket (ok)")
    } else if crate::daemon::is_alive(&sock) {
        Check::new(
            Status::Pass,
            "daemon",
            format!("daemon alive ({})", sock.display()),
        )
    } else {
        Check::new(
            Status::Warn,
            "daemon",
            format!(
                "stale daemon socket {} -- clients hang trying to connect",
                sock.display()
            ),
        )
        .with_fix(format!("rm {}", sock.display()))
    }
}

/// 6. The same server registered in several Claude Code scopes at once is a
/// known real incident — tools show "Connected" but become uncallable.
/// `.mcp.json` must stay portable. It's normally committed, so an absolute
/// project path in it follows the repo into every `git worktree` (which then
/// attaches to the wrong graph) and into every teammate's clone (where the
/// path doesn't exist). Repairs in place rather than only complaining.
fn check_mcp_portable(root: &Path) -> Option<Check> {
    use crate::mcp_config::Heal;
    match crate::mcp_config::heal_file(root) {
        Heal::NotPresent => None,
        Heal::AlreadyPortable => Some(Check::new(
            Status::Pass,
            "mcp.json",
            "portable -- cwd-relative project path",
        )),
        Heal::SquadManaged => Some(Check::new(
            Status::Pass,
            "mcp.json",
            "squad worktree -- absolute path is deliberate (GNG_GRAPH_SCOPE)",
        )),
        Heal::Healed { was } => Some(
            Check::new(
                Status::Warn,
                "mcp.json",
                format!("repaired: absolute path {was} breaks other worktrees and clones"),
            )
            .with_fix("rewritten to `gng mcp .` -- restart your AI client to pick it up"),
        ),
    }
}

fn check_claude_scopes(root: &Path) -> Option<Check> {
    let scopes = claude_scopes_for(root);
    match scopes.len() {
        0 => None,
        1 => Some(Check::new(
            Status::Pass,
            "scopes",
            format!("ganglia in one Claude Code scope ({})", scopes[0]),
        )),
        n => Some(
            Check::new(
                Status::Warn,
                "scopes",
                format!(
                    "ganglia registered in {} Claude Code scopes: {} -- duplicates can make tools uncallable",
                    n,
                    scopes.join(", ")
                ),
            )
            .with_fix("keep one scope, e.g. `claude mcp remove ganglia -s user` or drop the entry from .mcp.json"),
        ),
    }
}

fn claude_scopes_for(root: &Path) -> Vec<&'static str> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let user_cfg: Option<serde_json::Value> = std::fs::read_to_string(home.join(".claude.json"))
        .ok()
        .and_then(|s| s.parse().ok());
    let project_cfg: Option<serde_json::Value> = std::fs::read_to_string(root.join(".mcp.json"))
        .ok()
        .and_then(|s| s.parse().ok());
    let scopes = claude_scopes(
        user_cfg.as_ref(),
        project_cfg.as_ref(),
        &root.to_string_lossy(),
    );
    scopes
    // covered by the per-client check
}

// ── pure helpers (unit-tested) ───────────────────────────────────────────

/// Which Claude Code scopes carry a ganglia server entry?
/// user  = ~/.claude.json         mcpServers.ganglia
/// local = ~/.claude.json         projects.<abs-path>.mcpServers.ganglia
/// project = <project>/.mcp.json  mcpServers.ganglia
fn claude_scopes(
    user_cfg: Option<&serde_json::Value>,
    project_mcp: Option<&serde_json::Value>,
    project_abs: &str,
) -> Vec<&'static str> {
    let mut out = Vec::new();
    if let Some(v) = user_cfg {
        if v.get("mcpServers").and_then(|m| m.get("ganglia")).is_some() {
            out.push("user");
        }
        if v.get("projects")
            .and_then(|p| p.get(project_abs))
            .and_then(|p| p.get("mcpServers"))
            .and_then(|m| m.get("ganglia"))
            .is_some()
        {
            out.push("local");
        }
    }
    if let Some(v) = project_mcp
        && v.get("mcpServers").and_then(|m| m.get("ganglia")).is_some()
    {
        out.push("project");
    }
    out
}

/// Is `latest` strictly newer than `current`? Dotted numeric versions,
/// optional leading `v`. Unparseable input is never "newer".
fn version_newer(current: &str, latest: &str) -> bool {
    fn parse(v: &str) -> Option<Vec<u64>> {
        v.trim()
            .trim_start_matches('v')
            .split('.')
            .map(|p| p.parse::<u64>().ok())
            .collect()
    }
    match (parse(current), parse(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

/// First hit for `bin` on PATH, for display in check output.
fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").ok()?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare_basics() {
        assert!(version_newer("0.9.9", "0.9.10"));
        assert!(version_newer("0.9.162", "0.10.0"));
        assert!(version_newer("v0.9.9", "1.0.0"));
        assert!(version_newer("0.9", "0.9.1"));
        assert!(!version_newer("0.9.162", "0.9.162"));
        assert!(!version_newer("0.9.162", "0.9.161"));
        assert!(!version_newer("garbage", "1.0.0"));
        assert!(!version_newer("1.0.0", "garbage"));
        assert!(!version_newer("1.0.0", ""));
    }

    #[test]
    fn scope_detection_all_three() {
        let user: serde_json::Value = serde_json::json!({
            "mcpServers": { "ganglia": { "command": "gng" } },
            "projects": {
                "/work/repo": {
                    "mcpServers": { "ganglia": { "command": "gng" } }
                }
            }
        });
        let project: serde_json::Value = serde_json::json!({
            "mcpServers": { "ganglia": { "command": "gng" } }
        });
        assert_eq!(
            claude_scopes(Some(&user), Some(&project), "/work/repo"),
            vec!["user", "local", "project"]
        );
    }

    #[test]
    fn scope_detection_single_and_none() {
        let user: serde_json::Value = serde_json::json!({
            "mcpServers": { "ganglia": { "command": "gng" } }
        });
        assert_eq!(claude_scopes(Some(&user), None, "/work/repo"), vec!["user"]);
        // Different project path -> local scope for another repo doesn't count.
        let user2: serde_json::Value = serde_json::json!({
            "projects": {
                "/other/repo": { "mcpServers": { "ganglia": {} } }
            }
        });
        assert!(claude_scopes(Some(&user2), None, "/work/repo").is_empty());
        assert!(claude_scopes(None, None, "/work/repo").is_empty());
        // Unrelated servers don't count either.
        let project: serde_json::Value = serde_json::json!({
            "mcpServers": { "other": {} }
        });
        assert!(claude_scopes(None, Some(&project), "/work/repo").is_empty());
    }
}
