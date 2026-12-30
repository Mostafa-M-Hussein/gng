use std::path::{Path, PathBuf};

use crate::plan::{SubPlanStatus, dispatch_exit_code, is_pid_alive, list_plans, save_plan};
use crate::state_writer::write_state;

/// Append failure notifications to the state.json pending_notifications array.
fn append_notifications(repo: &Path, new_notes: Vec<serde_json::Value>) {
    if new_notes.is_empty() {
        return;
    }
    let state_path = repo.join(".gng").join("state.json");
    let mut state: serde_json::Value = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| {
            serde_json::json!({
                "schema_version": 1,
                "updated_at": "",
                "active_plans": [],
                "pending_notifications": []
            })
        });

    if let Some(arr) = state
        .get_mut("pending_notifications")
        .and_then(|v| v.as_array_mut())
    {
        arr.extend(new_notes);
    }

    if let Ok(data) = serde_json::to_string_pretty(&state) {
        let tmp = repo.join(".gng").join("state.json.tmp");
        let _ = std::fs::write(&tmp, data);
        let _ = std::fs::rename(&tmp, &state_path);
    }
}

fn check_once(repo: &Path) -> bool {
    let plans = match list_plans(repo) {
        Ok(p) => p,
        Err(_) => return false,
    };

    let mut found_dispatched = false;
    let mut notifications: Vec<serde_json::Value> = Vec::new();

    for mut plan in plans {
        let mut changed = false;

        for sp in &mut plan.sub_plans {
            if sp.status != SubPlanStatus::Dispatched {
                continue;
            }
            found_dispatched = true;

            let pid = match sp.dispatch_pid {
                Some(p) => p,
                None => continue,
            };

            // Layer 1: exit file with accurate exit code.
            if let Some(log) = &sp.dispatch_log.clone()
                && let Some(code) = dispatch_exit_code(log)
            {
                let new_status = if code == 0 {
                    SubPlanStatus::Completed
                } else {
                    SubPlanStatus::Failed
                };
                if new_status == SubPlanStatus::Failed {
                    notifications.push(serde_json::json!({
                        "plan_id": plan.id,
                        "sub_plan": sp.name,
                        "event": "failed",
                        "exit_code": code,
                        "log_path": log
                    }));
                }
                sp.status = new_status;
                sp.updated_at = crate::plan::now_ms();
                changed = true;
                continue;
            }

            // Layer 2: PID dead, no exit file — treat as failed (unknown exit).
            if !is_pid_alive(pid) {
                sp.status = SubPlanStatus::Failed;
                sp.updated_at = crate::plan::now_ms();
                changed = true;
                notifications.push(serde_json::json!({
                    "plan_id": plan.id,
                    "sub_plan": sp.name,
                    "event": "stranded",
                    "exit_code": null,
                    "log_path": sp.dispatch_log
                }));
            }
        }

        if changed {
            let _ = save_plan(repo, &plan);
        }
    }

    if !notifications.is_empty() {
        let _ = write_state(repo);
        append_notifications(repo, notifications);
    } else if found_dispatched {
        // Periodic refresh so state.json stays current.
        let _ = write_state(repo);
    }

    found_dispatched
}

/// Runs the dispatch watcher loop in the current thread.
/// Intended to be called from `std::thread::spawn`.
pub fn run_watcher(repo: PathBuf) {
    loop {
        let has_dispatched = check_once(&repo);
        let sleep_secs = if has_dispatched { 2 } else { 5 };
        std::thread::sleep(std::time::Duration::from_secs(sleep_secs));
    }
}

/// Spawn the dispatch watcher as a background thread.
pub fn spawn(repo: PathBuf) {
    std::thread::Builder::new()
        .name("dispatch-watcher".to_string())
        .spawn(move || run_watcher(repo))
        .ok();
}
