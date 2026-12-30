//! MCP-side squad cap enforcement.
//!
//! When an agent's squad group is over its budget or runs/hour cap (set by the
//! desktop in the group's `.conductor/`), the gng MCP refuses the agent's tool
//! calls so it stops — through the very MCP link it's already using, with no API
//! key and no proxy. Fail-open: any non-squad project or read error → allowed,
//! so normal gng usage is never affected.

use serde_json::Value;
use std::path::Path;

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Pure cap check over a group's `.conductor/` dir. Some(stop-message) when a
/// configured cap is exceeded; None otherwise. (Separated for unit testing.)
pub fn over_cap_at(conductor: &Path) -> Option<String> {
    // No budget.json → caps not configured → never enforce.
    let budget = read_json(&conductor.join("budget.json"))?;

    let limit = budget
        .get("limit_usd")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if limit > 0.0 {
        let spend = read_json(&conductor.join("spend.json"))
            .and_then(|v| v.get("total_usd").and_then(Value::as_f64))
            .unwrap_or(0.0);
        if spend >= limit {
            return Some(format!(
                "Ganglia: this squad has reached its spend budget (${spend:.2} of ${limit:.2}). \
Stop work now and post a brief status to the human with squad_say(to='human', text='...'). \
Do not call other tools until the budget is raised."
            ));
        }
    }

    let max_per_hour = budget
        .get("max_per_hour")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if max_per_hour > 0 {
        let now = now_secs();
        let runs = read_json(&conductor.join("runrate.json"))
            .and_then(|v| {
                v.get("runs").and_then(Value::as_array).map(|a| {
                    a.iter()
                        .filter_map(Value::as_i64)
                        .filter(|t| now - t < 3600)
                        .count() as i64
                })
            })
            .unwrap_or(0);
        if runs >= max_per_hour {
            return Some(format!(
                "Ganglia: this squad hit its run-rate limit ({runs} runs in the last hour). \
Stop now and post a short status to the human with squad_say(to='human', text='...'). \
Do not call other tools until the limit resets or is raised."
            ));
        }
    }
    None
}

/// Cap check for an agent MCP scoped to `project_root` (its worktree). Returns
/// None for non-squad projects or any error (fail-open) so only real squad
/// agents over a real cap are ever stopped.
pub fn over_cap(project_root: &Path) -> Option<String> {
    let (main_repo, _window) = crate::conductor::chat::squad_identity(project_root)?;
    over_cap_at(&main_repo.join(".conductor"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn tmp_conductor() -> std::path::PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir()
            .join(format!("capgate-{}-{n}", std::process::id()))
            .join(".conductor");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn over_cap_end_to_end_via_worktree() {
        use std::process::Command;
        let base = std::env::temp_dir().join(format!(
            "capgate-e2e-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let main = base.join("group");
        std::fs::create_dir_all(&main).unwrap();
        let g = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(&main)
                .output()
                .unwrap();
        };
        g(&["init", "-q"]);
        g(&["config", "user.email", "t@t"]);
        g(&["config", "user.name", "t"]);
        std::fs::write(main.join("f.txt"), "x").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-qm", "init"]);
        // Register agent "alice" as a real git worktree.
        let wt = base.join("wt_alice");
        g(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent/alice",
            wt.to_str().unwrap(),
        ]);
        let cd = main.join(".conductor");
        std::fs::create_dir_all(&cd).unwrap();
        let wt_canon = wt.canonicalize().unwrap();
        std::fs::write(
            cd.join("swarm.json"),
            format!(
                r#"{{"agents":[{{"window":"alice","worktree":"{}"}}]}}"#,
                wt_canon.display()
            ),
        )
        .unwrap();

        // No budget configured → agent is allowed.
        assert!(over_cap(&wt).is_none(), "no budget = allowed");
        // Over budget → the agent's own worktree resolves the group + blocks.
        std::fs::write(cd.join("budget.json"), r#"{"limit_usd":1.0}"#).unwrap();
        std::fs::write(cd.join("spend.json"), r#"{"total_usd":2.0}"#).unwrap();
        assert!(
            over_cap(&wt).unwrap().contains("spend budget"),
            "over-budget agent halted via worktree resolution"
        );
        // The main repo is NOT a registered agent worktree → never blocked.
        assert!(over_cap(&main).is_none(), "non-agent path fail-open");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn no_budget_file_never_enforces() {
        let c = tmp_conductor();
        assert!(over_cap_at(&c).is_none());
        let _ = std::fs::remove_dir_all(c.parent().unwrap());
    }

    #[test]
    fn over_budget_blocks() {
        let c = tmp_conductor();
        std::fs::write(c.join("budget.json"), r#"{"limit_usd":1.0}"#).unwrap();
        std::fs::write(c.join("spend.json"), r#"{"total_usd":0.5}"#).unwrap();
        assert!(over_cap_at(&c).is_none(), "under budget");
        std::fs::write(c.join("spend.json"), r#"{"total_usd":1.5}"#).unwrap();
        assert!(over_cap_at(&c).unwrap().contains("spend budget"));
        let _ = std::fs::remove_dir_all(c.parent().unwrap());
    }

    #[test]
    fn over_rate_blocks() {
        let c = tmp_conductor();
        let now = now_secs();
        std::fs::write(c.join("budget.json"), r#"{"max_per_hour":2}"#).unwrap();
        std::fs::write(
            c.join("runrate.json"),
            format!("{{\"runs\":[{},{},{}]}}", now - 10, now - 20, now - 30),
        )
        .unwrap();
        assert!(over_cap_at(&c).unwrap().contains("run-rate"));
        // old runs (>1h) don't count
        std::fs::write(
            c.join("runrate.json"),
            format!("{{\"runs\":[{},{}]}}", now - 7200, now - 5),
        )
        .unwrap();
        assert!(over_cap_at(&c).is_none(), "only 1 run in the last hour");
        let _ = std::fs::remove_dir_all(c.parent().unwrap());
    }
}
