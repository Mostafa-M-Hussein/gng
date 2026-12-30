use std::path::Path;

use crate::plan::{PlanStatus, SubPlanStatus, list_plans};

fn ms_to_iso(ms: u64) -> String {
    let secs = ms / 1000;
    let rem_ms = ms % 1000;
    // chrono is available; use it for proper ISO-8601 formatting.
    use chrono::{DateTime, Utc};
    let dt = DateTime::<Utc>::from_timestamp(secs as i64, (rem_ms * 1_000_000) as u32)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap());
    dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn write_state(repo: &Path) -> std::io::Result<()> {
    let gng_dir = repo.join(".gng");
    std::fs::create_dir_all(&gng_dir)?;

    let plans = list_plans(repo).unwrap_or_default();

    let active_plans: Vec<serde_json::Value> = plans
        .into_iter()
        .filter(|p| !matches!(p.status, PlanStatus::Completed))
        .map(|p| {
            let sub_plans: Vec<serde_json::Value> = p
                .sub_plans
                .iter()
                .map(|sp| {
                    let status_str = match sp.status {
                        SubPlanStatus::Pending => "pending",
                        SubPlanStatus::InProgress => "in_progress",
                        SubPlanStatus::Dispatched => "dispatched",
                        SubPlanStatus::Completed => "completed",
                        SubPlanStatus::Merged => "merged",
                        SubPlanStatus::Failed => "failed",
                    };
                    serde_json::json!({
                        "name": sp.name,
                        "status": status_str,
                        "dispatch_pid": sp.dispatch_pid,
                        "dispatched_at": null,
                        "exit_code": null,
                        "exited_at": null,
                        "log_path": sp.dispatch_log,
                        "worktree": sp.worktree_path
                    })
                })
                .collect();

            serde_json::json!({
                "plan_id": p.id,
                "title": p.title,
                "created_at": ms_to_iso(p.created_at),
                "sub_plans": sub_plans
            })
        })
        .collect();

    // Preserve any pending_notifications already in state.json — the sidecar
    // appends to this array and write_state must not reset it.
    let dest = gng_dir.join("state.json");
    let existing_notifications: serde_json::Value = std::fs::read_to_string(&dest)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("pending_notifications").cloned())
        .unwrap_or_else(|| serde_json::json!([]));

    let now_ms = crate::plan::now_ms();
    let state = serde_json::json!({
        "schema_version": 1,
        "updated_at": ms_to_iso(now_ms),
        "active_plans": active_plans,
        "pending_notifications": existing_notifications
    });

    let data = serde_json::to_string_pretty(&state).map_err(std::io::Error::other)?;

    let tmp = gng_dir.join("state.json.tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, &dest)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{PlanStatus, new_plan, save_plan};
    use std::path::Path;

    fn tmp_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn read_state(dir: &Path) -> serde_json::Value {
        let s = std::fs::read_to_string(dir.join(".gng").join("state.json")).unwrap();
        serde_json::from_str(&s).unwrap()
    }

    // ── ms_to_iso ─────────────────────────────────────────────────────────────

    #[test]
    fn ms_to_iso_epoch_zero_is_unix_epoch() {
        assert_eq!(ms_to_iso(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn ms_to_iso_known_timestamp() {
        // 2024-01-01T00:00:00Z = 1704067200 seconds
        assert_eq!(ms_to_iso(1_704_067_200_000), "2024-01-01T00:00:00Z");
    }

    #[test]
    fn ms_to_iso_output_ends_with_z() {
        assert!(ms_to_iso(1_700_000_000_000).ends_with('Z'));
    }

    #[test]
    fn ms_to_iso_format_matches_iso8601() {
        let s = ms_to_iso(1_700_000_000_000);
        // Should be exactly "YYYY-MM-DDTHH:MM:SSZ" — 20 chars
        assert_eq!(s.len(), 20, "unexpected length: {}", s);
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[7..8], "-");
        assert_eq!(&s[10..11], "T");
        assert_eq!(&s[13..14], ":");
        assert_eq!(&s[16..17], ":");
    }

    // ── write_state ───────────────────────────────────────────────────────────

    #[test]
    fn write_state_creates_state_json() {
        let dir = tmp_dir("gng_sw_creates");
        write_state(&dir).unwrap();
        assert!(dir.join(".gng").join("state.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_state_schema_version_is_one() {
        let dir = tmp_dir("gng_sw_schema");
        write_state(&dir).unwrap();
        let v = read_state(&dir);
        assert_eq!(v["schema_version"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_state_active_plans_empty_when_no_plans() {
        let dir = tmp_dir("gng_sw_empty");
        write_state(&dir).unwrap();
        let v = read_state(&dir);
        assert!(v["active_plans"].as_array().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_state_includes_pending_plan() {
        let dir = tmp_dir("gng_sw_pending");
        let plan = new_plan("My Plan", "desc");
        save_plan(&dir, &plan).unwrap();
        write_state(&dir).unwrap();
        let v = read_state(&dir);
        let plans = v["active_plans"].as_array().unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0]["title"], "My Plan");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_state_excludes_completed_plan() {
        let dir = tmp_dir("gng_sw_completed");
        let mut plan = new_plan("Done", "desc");
        plan.status = PlanStatus::Completed;
        save_plan(&dir, &plan).unwrap();
        write_state(&dir).unwrap();
        let v = read_state(&dir);
        assert!(v["active_plans"].as_array().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_state_sub_plan_status_string_matches() {
        use crate::plan::{SubPlanStatus, new_sub_plan};
        let dir = tmp_dir("gng_sw_substatus");
        let mut plan = new_plan("P", "d");
        let mut sp = new_sub_plan(&plan.id, "api", "d", vec![], vec![]);
        sp.status = SubPlanStatus::Dispatched;
        plan.sub_plans.push(sp);
        save_plan(&dir, &plan).unwrap();
        write_state(&dir).unwrap();
        let v = read_state(&dir);
        let sub = &v["active_plans"][0]["sub_plans"][0];
        assert_eq!(sub["name"], "api");
        assert_eq!(sub["status"], "dispatched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_state_preserves_existing_pending_notifications() {
        let dir = tmp_dir("gng_sw_notifs");
        // Pre-populate state.json with a pending_notifications entry.
        let gng = dir.join(".gng");
        std::fs::create_dir_all(&gng).unwrap();
        let existing = serde_json::json!({
            "schema_version": 1,
            "pending_notifications": [{"msg": "hello"}]
        });
        std::fs::write(
            gng.join("state.json"),
            serde_json::to_string(&existing).unwrap(),
        )
        .unwrap();
        write_state(&dir).unwrap();
        let v = read_state(&dir);
        let notifs = v["pending_notifications"].as_array().unwrap();
        assert_eq!(notifs.len(), 1);
        assert_eq!(notifs[0]["msg"], "hello");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_state_pending_notifications_empty_when_no_prior_state() {
        let dir = tmp_dir("gng_sw_notifs_empty");
        write_state(&dir).unwrap();
        let v = read_state(&dir);
        assert!(v["pending_notifications"].as_array().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_state_leaves_no_tmp_file() {
        let dir = tmp_dir("gng_sw_notmp");
        write_state(&dir).unwrap();
        assert!(!dir.join(".gng").join("state.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_state_updated_at_is_iso8601() {
        let dir = tmp_dir("gng_sw_updated");
        write_state(&dir).unwrap();
        let v = read_state(&dir);
        let updated = v["updated_at"].as_str().unwrap();
        assert!(updated.ends_with('Z'));
        assert_eq!(updated.len(), 20);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_state_drops_archived_plan() {
        // Regression: archiving a plan must remove it from state.json so the
        // statusline can't keep rendering a stale entry.
        use crate::plan::archive_plan;
        let dir = tmp_dir("gng_sw_archived");
        let plan = new_plan("Archive Me", "desc");
        save_plan(&dir, &plan).unwrap();
        write_state(&dir).unwrap();
        assert_eq!(
            read_state(&dir)["active_plans"].as_array().unwrap().len(),
            1
        );

        archive_plan(&dir, &plan.id, Some("superseded")).unwrap();
        write_state(&dir).unwrap();
        assert!(
            read_state(&dir)["active_plans"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
