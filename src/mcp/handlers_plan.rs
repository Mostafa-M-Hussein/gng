use super::*;
use serde_json::Value;

impl McpServer {
    pub(super) async fn tool_plan(&self, arguments: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let title = arguments
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("untitled");
        let description = arguments
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let adopt_existing = arguments
            .get("adopt_existing")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let worktree_root_str = arguments.get("worktree_root").and_then(|v| v.as_str());
        let worktree_root_path: Option<std::path::PathBuf> =
            worktree_root_str.map(std::path::PathBuf::from);
        let worktree_root: Option<&std::path::Path> = worktree_root_path.as_deref();
        let project_root = self.project_root.clone();

        let sub_plan_defs = arguments
            .get("sub_plans")
            .and_then(|v| v.as_array())
            .ok_or("Missing 'sub_plans' array")?;

        // Collect requested sub-plan names for adopt check.
        let requested_names: Vec<&str> = sub_plan_defs
            .iter()
            .filter_map(|v| v.get("name").and_then(|n| n.as_str()))
            .collect();

        // adopt_existing: if an active plan has the same set of sub-plan names, return it.
        if adopt_existing {
            let existing = crate::plan::list_plans(&project_root)?;
            for p in existing {
                let plan_names: Vec<&str> = p.sub_plans.iter().map(|sp| sp.name.as_str()).collect();
                if plan_names == requested_names {
                    let mut out = format!("Adopted existing plan: {}\n", p.id);
                    out.push_str(&format!("Title: {}\n", p.title));
                    for sp in &p.sub_plans {
                        out.push_str(&format!(
                            "  {} — {:?}  worktree: {}\n",
                            sp.name,
                            sp.status,
                            sp.worktree_path.as_deref().unwrap_or("(none)")
                        ));
                    }
                    return Ok(out);
                }
            }
        }

        let mut plan = crate::plan::new_plan(title, description);

        for sp_val in sub_plan_defs {
            let name = sp_val
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("sub_plan missing 'name'")?;
            crate::plan::validate_name(name)?;
            let desc = sp_val
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let raw_files: Vec<String> = sp_val
                .get("claimed_files")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            // Expand globs in claimed_files (#9).
            let mut claimed_files: Vec<String> = Vec::new();
            for pat in &raw_files {
                let expanded = crate::plan::expand_glob(&project_root, pat)?;
                claimed_files.extend(expanded);
            }
            let depends_on: Vec<String> = sp_val
                .get("depends_on")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let sp = crate::plan::new_sub_plan(&plan.id, name, desc, claimed_files, depends_on);
            plan.sub_plans.push(sp);
        }

        crate::plan::validate_no_overlaps(&plan.sub_plans)?;
        crate::plan::topo_sort(&plan.sub_plans)?;

        crate::plan::create_worktrees(&project_root, &mut plan, worktree_root)?;
        plan.status = crate::plan::PlanStatus::InProgress;
        plan.updated_at = crate::plan::now_ms();
        crate::plan::save_plan(&project_root, &plan)?;
        let _ = crate::state_writer::write_state(&project_root);

        crate::notifications::info(format!(
            "▶ Plan created: {} sub-plans — {}",
            plan.sub_plans.len(),
            plan.title
        ));
        for sp in &plan.sub_plans {
            crate::notifications::info(format!(
                "▶ Sub-plan [{}] dispatched → branch {}",
                sp.name, sp.branch
            ));
        }

        let mut out = format!("Plan created: {}\n", plan.id);
        out.push_str(&format!("Title: {}\n", plan.title));
        out.push_str(&format!("Sub-plans ({}):\n", plan.sub_plans.len()));
        for sp in &plan.sub_plans {
            out.push_str(&format!(
                "  {} — branch: {}  worktree: {}\n",
                sp.name,
                sp.branch,
                sp.worktree_path.as_deref().unwrap_or("(none)")
            ));
        }
        out.push_str(&format!("\nNext: run code_plan_complete(plan_id=\"{}\", sub_plan=\"<name>\") when each sub-plan is done, then code_plan_merge(plan_id=\"{}\").\n", plan.id, plan.id));
        Ok(out)
    }

    pub(super) async fn tool_plan_status(&self, arguments: &Value) -> Result<String, String> {
        let project_root = self.project_root.clone();
        let plan_id = arguments.get("plan_id").and_then(|v| v.as_str());
        let include_archived = arguments
            .get("include_archived")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let json_format = arguments.get("format").and_then(|v| v.as_str()) == Some("json");

        if let Some(id) = plan_id {
            // Reconcile dispatched sub-plans before reporting (reads .exit file).
            let _ = crate::plan::reconcile_dispatched_sub_plans(&project_root, id);

            // Check active first, then archived.
            let active = crate::plan::load_plan(&project_root, id)?;
            let (plan, is_archived) = if let Some(p) = active {
                (p, false)
            } else {
                let archived = crate::plan::list_archived_plans(&project_root)?;
                let p = archived.into_iter().find(|p| p.id == id).ok_or_else(|| {
                    format!("Plan '{}' not found (checked active and archived)", id)
                })?;
                (p, true)
            };

            if json_format {
                return Ok(serde_json::to_string_pretty(&plan).unwrap_or_default());
            }

            // Human-readable summary with dispatch state per sub-plan.
            let archive_tag = if is_archived { "  [ARCHIVED]" } else { "" };
            let mut out = format!(
                "Plan: {}  [{:?}]{}\nTitle: {}\nSub-plans ({}):\n",
                plan.id,
                plan.status,
                archive_tag,
                plan.title,
                plan.sub_plans.len()
            );
            for sp in &plan.sub_plans {
                let pid_info = if let Some(pid) = sp.dispatch_pid {
                    let alive = crate::plan::is_pid_alive(pid);
                    let exit_str = sp
                        .dispatch_log
                        .as_deref()
                        .and_then(crate::plan::dispatch_exit_code)
                        .map(|c| format!(", exit={}", c))
                        .unwrap_or_default();
                    format!(
                        "  pid={} ({}{})",
                        pid,
                        if alive { "running" } else { "exited" },
                        exit_str
                    )
                } else {
                    String::new()
                };
                let duration_str = match (sp.dispatched_at_ms, sp.completed_at_ms) {
                    (Some(start), Some(end)) => {
                        let secs = end.saturating_sub(start) / 1000;
                        if secs < 60 {
                            format!("  Duration: {}s", secs)
                        } else {
                            format!("  Duration: {}m {}s", secs / 60, secs % 60)
                        }
                    }
                    (Some(start), None) => {
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64;
                        let secs = now_ms.saturating_sub(start) / 1000;
                        format!("  Running: {}s", secs)
                    }
                    _ => String::new(),
                };
                out.push_str(&format!(
                    "  {} [{:?}]{}{}\n",
                    sp.name, sp.status, pid_info, duration_str
                ));
                if let Some(log) = &sp.dispatch_log {
                    out.push_str(&format!("    log: {}\n", log));
                }
            }
            return Ok(out);
        }

        let plans = crate::plan::list_plans(&project_root)?;
        let archived = if include_archived {
            crate::plan::list_archived_plans(&project_root)?
        } else {
            Vec::new()
        };

        if plans.is_empty() && archived.is_empty() {
            if json_format {
                return Ok("{\"active\":[],\"archived\":[]}".to_string());
            }
            return Ok("No plans found. Use code_plan to create one.".to_string());
        }

        if json_format {
            let obj = serde_json::json!({
                "active": plans,
                "archived": archived
            });
            return Ok(serde_json::to_string_pretty(&obj).unwrap_or_default());
        }

        let mut out = String::from("ACTIVE PLANS\n");
        if plans.is_empty() {
            out.push_str("  (none)\n");
        }
        for p in &plans {
            let done = p
                .sub_plans
                .iter()
                .filter(|sp| sp.status == crate::plan::SubPlanStatus::Merged)
                .count();
            out.push_str(&format!(
                "  {}  {:?}  {}/{}  \"{}\"\n",
                p.id,
                p.status,
                done,
                p.sub_plans.len(),
                p.title
            ));
        }

        if include_archived {
            out.push_str("\nARCHIVED PLANS\n");
            if archived.is_empty() {
                out.push_str("  (none)\n");
            }
            for p in &archived {
                let done = p
                    .sub_plans
                    .iter()
                    .filter(|sp| sp.status == crate::plan::SubPlanStatus::Merged)
                    .count();
                out.push_str(&format!(
                    "  {}  {:?}  {}/{}  \"{}\"  [archived]\n",
                    p.id,
                    p.status,
                    done,
                    p.sub_plans.len(),
                    p.title
                ));
            }
        }

        Ok(out)
    }

    pub(super) async fn tool_plan_claim(&self, arguments: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let plan_id = arguments
            .get("plan_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'plan_id'")?;
        let sub_plan = arguments
            .get("sub_plan")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'sub_plan'")?;
        let project_root = self.project_root.clone();

        // Accept "files" (array) or legacy "file" (single string).
        let files: Vec<String> =
            if let Some(arr) = arguments.get("files").and_then(|v| v.as_array()) {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            } else if let Some(f) = arguments.get("file").and_then(|v| v.as_str()) {
                vec![f.to_string()]
            } else {
                return Err("Missing 'files' (array) or 'file' (string)".to_string());
            };
        if files.is_empty() {
            return Err("'files' array must not be empty".to_string());
        }

        let mut plan = crate::plan::load_plan(&project_root, plan_id)?
            .ok_or_else(|| format!("Plan '{}' not found", plan_id))?;
        for f in &files {
            crate::plan::add_claim(&mut plan, sub_plan, f)?;
        }
        plan.updated_at = crate::plan::now_ms();
        crate::plan::save_plan(&project_root, &plan)?;
        let _ = crate::state_writer::write_state(&project_root);
        let joined = files.join(", ");
        Ok(format!(
            "{} file(s) claimed by sub-plan '{}': {}",
            files.len(),
            sub_plan,
            joined
        ))
    }

    pub(super) async fn tool_plan_complete(&self, arguments: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let plan_id = arguments
            .get("plan_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'plan_id'")?;
        let sub_plan_name = arguments
            .get("sub_plan")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'sub_plan'")?;
        let project_root = self.project_root.clone();

        let mut plan = crate::plan::load_plan(&project_root, plan_id)?
            .ok_or_else(|| format!("Plan '{}' not found", plan_id))?;

        // Enforce depends_on: all dependencies must be Merged before completing.
        let deps: Vec<String> = plan
            .sub_plans
            .iter()
            .find(|sp| sp.name == sub_plan_name)
            .ok_or_else(|| format!("Sub-plan '{}' not found", sub_plan_name))?
            .depends_on
            .clone();

        let blocking: Vec<&str> = deps
            .iter()
            .filter(|dep| {
                plan.sub_plans
                    .iter()
                    .find(|sp| &sp.name == *dep)
                    .map(|sp| sp.status != crate::plan::SubPlanStatus::Merged)
                    .unwrap_or(false)
            })
            .map(|s| s.as_str())
            .collect();

        if !blocking.is_empty() {
            return Err(format!(
                "Cannot complete '{}' — depends_on not yet merged: {}. Complete and merge those first.",
                sub_plan_name,
                blocking.join(", ")
            ));
        }

        let sp = crate::plan::find_sub_plan_mut(&mut plan, sub_plan_name).unwrap();
        sp.status = crate::plan::SubPlanStatus::Completed;
        if sp.completed_at_ms.is_none() {
            sp.completed_at_ms = Some(crate::plan::now_ms());
        }
        sp.updated_at = crate::plan::now_ms();
        plan.updated_at = crate::plan::now_ms();
        crate::plan::save_plan(&project_root, &plan)?;
        let _ = crate::state_writer::write_state(&project_root);
        crate::notifications::info(format!(
            "▶ Sub-plan [{}] complete — ready to merge",
            sub_plan_name
        ));
        Ok(format!(
            "Sub-plan '{}' marked as completed. Run code_plan_merge(plan_id=\"{}\") to merge all completed sub-plans.",
            sub_plan_name, plan_id
        ))
    }

    pub(super) async fn tool_plan_set_status(&self, arguments: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let plan_id = arguments
            .get("plan_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'plan_id'")?;
        let sub_plan_name = arguments
            .get("sub_plan")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'sub_plan'")?;
        let status_str = arguments
            .get("status")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'status'")?;
        let project_root = self.project_root.clone();

        let new_status = match status_str {
            "pending" => crate::plan::SubPlanStatus::Pending,
            "in_progress" => crate::plan::SubPlanStatus::InProgress,
            "dispatched" => crate::plan::SubPlanStatus::Dispatched,
            "completed" => crate::plan::SubPlanStatus::Completed,
            "failed" => crate::plan::SubPlanStatus::Failed,
            other => {
                return Err(format!(
                    "Invalid status '{}'. Valid: pending, in_progress, dispatched, completed, failed",
                    other
                ));
            }
        };

        let mut plan = crate::plan::load_plan(&project_root, plan_id)?
            .ok_or_else(|| format!("Plan '{}' not found", plan_id))?;
        let sp = crate::plan::find_sub_plan_mut(&mut plan, sub_plan_name)
            .ok_or_else(|| format!("Sub-plan '{}' not found", sub_plan_name))?;
        let old_status = format!("{:?}", sp.status);
        sp.status = new_status;
        sp.updated_at = crate::plan::now_ms();
        plan.updated_at = crate::plan::now_ms();
        crate::plan::save_plan(&project_root, &plan)?;
        let _ = crate::state_writer::write_state(&project_root);
        Ok(format!(
            "Sub-plan '{}' status changed: {} → {}",
            sub_plan_name, old_status, status_str
        ))
    }

    pub(super) async fn tool_plan_merge(&self, arguments: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let plan_id = arguments
            .get("plan_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'plan_id'")?;
        let commit_author = arguments.get("commit_author").and_then(|v| v.as_str());
        let project_root = self.project_root.clone();

        let mut plan = crate::plan::load_plan(&project_root, plan_id)?
            .ok_or_else(|| format!("Plan '{}' not found", plan_id))?;

        let order = crate::plan::topo_sort(&plan.sub_plans)?;
        let mut merged = Vec::new();
        let mut skipped = Vec::new();

        for name in &order {
            let status = plan
                .sub_plans
                .iter()
                .find(|sp| &sp.name == name)
                .map(|sp| sp.status.clone())
                .unwrap_or(crate::plan::SubPlanStatus::Pending);

            if !matches!(
                status,
                crate::plan::SubPlanStatus::Completed | crate::plan::SubPlanStatus::InProgress
            ) {
                skipped.push(name.clone());
                continue;
            }

            let sp = plan
                .sub_plans
                .iter()
                .find(|sp| &sp.name == name)
                .cloned()
                .unwrap();

            crate::notifications::info(format!("▶ Merging sub-plan [{}]...", name));
            crate::plan::merge_sub_plan(&project_root, plan_id, &sp, commit_author)?;
            crate::plan::remove_worktree(&project_root, &sp)?;

            if let Some(sp_mut) = crate::plan::find_sub_plan_mut(&mut plan, name) {
                sp_mut.status = crate::plan::SubPlanStatus::Merged;
                sp_mut.worktree_path = None;
                sp_mut.updated_at = crate::plan::now_ms();
            }
            merged.push(name.clone());
        }

        let all_merged = plan
            .sub_plans
            .iter()
            .all(|sp| sp.status == crate::plan::SubPlanStatus::Merged);
        if all_merged {
            plan.status = crate::plan::PlanStatus::Completed;
        }
        plan.updated_at = crate::plan::now_ms();
        crate::plan::save_plan(&project_root, &plan)?;
        let _ = crate::state_writer::write_state(&project_root);

        let mut out = String::new();
        if !merged.is_empty() {
            out.push_str(&format!("Merged: {}\n", merged.join(", ")));
        }
        if !skipped.is_empty() {
            out.push_str(&format!(
                "Skipped (not completed): {}\n",
                skipped.join(", ")
            ));
        }
        if all_merged {
            out.push_str("Plan fully merged and complete.\n");
        } else {
            out.push_str(
                "Run code_plan_complete for remaining sub-plans, then code_plan_merge again.\n",
            );
        }
        Ok(out)
    }

    pub(super) async fn tool_plan_delete(&self, arguments: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let plan_id = arguments
            .get("plan_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'plan_id'")?;
        let project_root = self.project_root.clone();

        let warnings = crate::plan::delete_plan(&project_root, plan_id)?;

        let mut out = format!("Plan '{}' deleted.\n", plan_id);
        if !warnings.is_empty() {
            out.push_str("Warnings (manual cleanup may be needed):\n");
            for w in &warnings {
                out.push_str(&format!("  {}\n", w));
            }
        }
        Ok(out)
    }

    pub(super) async fn tool_plan_archive(&self, arguments: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let plan_id = arguments
            .get("plan_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'plan_id'")?;
        let reason = arguments.get("reason").and_then(|v| v.as_str());
        let project_root = self.project_root.clone();

        crate::plan::archive_plan(&project_root, plan_id, reason)?;
        let _ = crate::state_writer::write_state(&project_root);
        let reason_note = reason
            .map(|r| format!(" Reason: {}", r))
            .unwrap_or_default();
        Ok(format!(
            "Plan '{}' archived to .gng/plans/archived/{}.json. Worktrees and branches are untouched.{}",
            plan_id, plan_id, reason_note
        ))
    }

    pub(super) async fn tool_plan_update(&self, arguments: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let plan_id = arguments
            .get("plan_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'plan_id'")?;
        let worktree_root_str = arguments.get("worktree_root").and_then(|v| v.as_str());
        let worktree_root_path: Option<std::path::PathBuf> =
            worktree_root_str.map(std::path::PathBuf::from);
        let worktree_root: Option<&std::path::Path> = worktree_root_path.as_deref();
        let project_root = self.project_root.clone();

        let sub_plan_defs_raw = arguments
            .get("sub_plans")
            .and_then(|v| v.as_array())
            .ok_or("Missing 'sub_plans' array")?;

        let mut sub_plan_defs: Vec<(String, String, Vec<String>, Vec<String>)> = Vec::new();
        for sp_val in sub_plan_defs_raw {
            let name = sp_val
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("sub_plan missing 'name'")?
                .to_string();
            crate::plan::validate_name(&name)?;
            let desc = sp_val
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let raw_files: Vec<String> = sp_val
                .get("claimed_files")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let mut claimed_files: Vec<String> = Vec::new();
            for pat in &raw_files {
                let expanded = crate::plan::expand_glob(&project_root, pat)?;
                claimed_files.extend(expanded);
            }
            let depends_on: Vec<String> = sp_val
                .get("depends_on")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            sub_plan_defs.push((name, desc, claimed_files, depends_on));
        }

        let log = crate::plan::update_plan(&project_root, plan_id, &sub_plan_defs, worktree_root)?;

        let mut out = format!("Plan '{}' updated:\n", plan_id);
        for line in log.lines() {
            out.push_str(&format!("  {}\n", line));
        }
        Ok(out)
    }

    pub(super) async fn tool_plan_dry_merge(&self, arguments: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let plan_id = arguments
            .get("plan_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'plan_id'")?;
        let project_root = self.project_root.clone();
        crate::plan::dry_merge_plan(&project_root, plan_id)
    }

    pub(super) async fn tool_plan_dispatch(&self, arguments: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let plan_id = arguments
            .get("plan_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'plan_id'")?;
        let sub_plan = arguments
            .get("sub_plan")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'sub_plan'")?;
        let prompt = arguments
            .get("prompt")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'prompt'")?;
        let wait = arguments
            .get("wait")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let agent_args: Vec<String> = arguments
            .get("agent_args")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        let plan_id = plan_id.to_string();
        let sub_plan = sub_plan.to_string();
        let prompt = prompt.to_string();
        let project_root = self.project_root.clone();

        let result = tokio::task::spawn_blocking({
            let project_root = project_root.clone();
            move || {
                crate::plan::dispatch_sub_plan(
                    &project_root,
                    &plan_id,
                    &sub_plan,
                    &prompt,
                    wait,
                    &agent_args,
                )
            }
        })
        .await
        .map_err(|e| e.to_string())??;
        let _ = crate::state_writer::write_state(&project_root);

        let mut msg = format!(
            "Dispatched agent into sub-plan '{}'\n  Worktree: {}\n  Log: {}",
            result.sub_plan,
            result.worktree.display(),
            result.log_file.display()
        );
        if let Some(pid) = result.pid {
            msg.push_str(&format!("\n  PID: {pid} (running in background)"));
            msg.push_str("\n\nThe agent is working. Check progress with: code_plan_status()");
            msg.push_str("\nWhen done, run: code_plan_merge(plan_id, sub_plan) to merge the work.");
            msg.push_str("\n\nNote: each dispatch spawns one claude agent session. Typical cost: $0.05–$0.50 depending on sub-plan file count and complexity.");
        }
        if let Some(output) = result.output {
            msg.push_str(&format!("\n\nAgent output:\n{output}"));
        }
        if let Some(code) = result.exit_code {
            msg.push_str(&format!("\n\nExit code: {code}"));
        }
        Ok(msg)
    }

    pub(super) async fn tool_plan_reconcile(&self, arguments: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let project_root = self.project_root.clone();
        let plan_id = arguments
            .get("plan_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let entries = tokio::task::spawn_blocking({
            let project_root = project_root.clone();
            move || -> Result<Vec<crate::plan::ReconcileEntry>, String> {
                if let Some(id) = plan_id {
                    crate::plan::reconcile_plan_single(&project_root, &id)
                        .map(|opt| opt.map_or_else(Vec::new, |e| vec![e]))
                } else {
                    crate::plan::reconcile_all_plans(&project_root)
                }
            }
        })
        .await
        .map_err(|e| e.to_string())??;
        let _ = crate::state_writer::write_state(&project_root);

        if entries.is_empty() {
            return Ok(
                "No stranded sub-plans found — all dispatched agents are accounted for."
                    .to_string(),
            );
        }

        let total: usize = entries.iter().map(|e| e.changes.len()).sum();
        let mut out = format!(
            "RECONCILE — {} sub-plan(s) updated across {} plan(s)\n{}\n",
            total,
            entries.len(),
            "─".repeat(50)
        );
        for entry in &entries {
            out.push_str(&format!("  Plan {}  \"{}\"\n", entry.plan_id, entry.title));
            for (name, status) in &entry.changes {
                out.push_str(&format!("    {} → {}\n", name, status));
            }
        }
        out.push_str("\nRun code_plan_status() to review the updated state.");
        Ok(out)
    }

    pub(super) async fn tool_plan_wait(&self, args: &Value) -> Result<String, String> {
        let plan_id = args["plan_id"].as_str().ok_or("Missing 'plan_id'")?;
        let sub_plan_filter = args["sub_plan"].as_str();
        let timeout_secs = args["timeout_secs"].as_f64().unwrap_or(300.0).min(600.0);
        let poll_secs = args["poll_secs"].as_f64().unwrap_or(5.0).max(2.0);
        let project_root = self.project_root.clone();

        let start = std::time::Instant::now();
        let mut last_statuses: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();

        loop {
            let _ = crate::plan::reconcile_dispatched_sub_plans(&project_root, plan_id);

            let plan = crate::plan::load_plan(&project_root, plan_id)?
                .ok_or_else(|| format!("Plan '{}' not found", plan_id))?;

            let targets: Vec<&crate::plan::SubPlan> = plan
                .sub_plans
                .iter()
                .filter(|sp| sub_plan_filter.is_none_or(|f| sp.name == f))
                .collect();

            if targets.is_empty() {
                return Err(format!("No matching sub-plans in plan '{}'", plan_id));
            }

            let terminal_statuses = [
                crate::plan::SubPlanStatus::Completed,
                crate::plan::SubPlanStatus::Merged,
                crate::plan::SubPlanStatus::Failed,
            ];
            let done = targets
                .iter()
                .filter(|sp| terminal_statuses.contains(&sp.status))
                .count();
            let total = targets.len();

            for sp in &targets {
                let status_str = format!("{:?}", sp.status);
                let prev = last_statuses.get(&sp.name).cloned().unwrap_or_default();
                if prev != status_str {
                    crate::notifications::info(format!(
                        "▶ Sub-plan [{}] → {}",
                        sp.name, status_str
                    ));
                    last_statuses.insert(sp.name.clone(), status_str);
                }
            }

            crate::notifications::progress(
                &format!("Waiting on plan [{}]", plan_id),
                done,
                total,
                &format!("{} terminal / {} total", done, total),
            );

            if done == total {
                let summary = targets
                    .iter()
                    .map(|sp| format!("  {} — {:?}", sp.name, sp.status))
                    .collect::<Vec<_>>()
                    .join("\n");
                return Ok(format!(
                    "All sub-plans reached terminal state.\n\nPlan: {}\n\n{}\n\nElapsed: {:.0}s",
                    plan_id,
                    summary,
                    start.elapsed().as_secs_f64()
                ));
            }

            if start.elapsed().as_secs_f64() >= timeout_secs {
                let summary = targets
                    .iter()
                    .map(|sp| format!("  {} — {:?}", sp.name, sp.status))
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(format!(
                    "Timeout after {:.0}s — {}/{} sub-plans complete.\n\n{}",
                    timeout_secs, done, total, summary
                ));
            }

            tokio::time::sleep(std::time::Duration::from_secs_f64(poll_secs)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::McpServer;
    use serde_json::json;

    fn make_server() -> McpServer {
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let store = crate::backend::Store::Cozo(cozo);
        McpServer::new(store, std::env::temp_dir())
    }

    // ── tool_plan ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_plan_missing_sub_plans_errors() {
        let s = make_server();
        let err = s.tool_plan(&json!({"title": "my plan"})).await.unwrap_err();
        assert_eq!(err, "Missing 'sub_plans' array");
    }

    #[tokio::test]
    async fn tool_plan_sub_plan_missing_name_errors() {
        let s = make_server();
        let err = s
            .tool_plan(&json!({"sub_plans": [{"description": "no name"}]}))
            .await
            .unwrap_err();
        assert!(err.contains("name"), "{}", err);
    }

    // ── tool_plan_status ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_plan_status_no_args_returns_no_plans_message() {
        let s = make_server();
        let out = s.tool_plan_status(&json!({})).await.unwrap();
        // Either "No plans found" or an empty active list — both are valid.
        assert!(out.contains("plan") || out.contains("PLANS"), "{}", out);
    }

    #[tokio::test]
    async fn tool_plan_status_unknown_plan_id_errors() {
        let s = make_server();
        let err = s
            .tool_plan_status(&json!({"plan_id": "plan_zzz_no_such"}))
            .await
            .unwrap_err();
        assert!(err.contains("not found"), "{}", err);
    }

    // ── tool_plan_claim ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_plan_claim_missing_plan_id_errors() {
        let s = make_server();
        let err = s
            .tool_plan_claim(&json!({"sub_plan": "sp", "file": "a.rs"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'plan_id'");
    }

    #[tokio::test]
    async fn tool_plan_claim_missing_sub_plan_errors() {
        let s = make_server();
        let err = s
            .tool_plan_claim(&json!({"plan_id": "p1", "file": "a.rs"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'sub_plan'");
    }

    #[tokio::test]
    async fn tool_plan_claim_missing_files_errors() {
        let s = make_server();
        let err = s
            .tool_plan_claim(&json!({"plan_id": "p1", "sub_plan": "sp"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'files' (array) or 'file' (string)");
    }

    #[tokio::test]
    async fn tool_plan_claim_unknown_plan_errors() {
        let s = make_server();
        let err = s
            .tool_plan_claim(&json!({
                "plan_id": "plan_zzz_no_such",
                "sub_plan": "sp",
                "file": "a.rs"
            }))
            .await
            .unwrap_err();
        assert!(err.contains("not found"), "{}", err);
    }

    // ── tool_plan_complete ────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_plan_complete_missing_plan_id_errors() {
        let s = make_server();
        let err = s
            .tool_plan_complete(&json!({"sub_plan": "sp"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'plan_id'");
    }

    #[tokio::test]
    async fn tool_plan_complete_missing_sub_plan_errors() {
        let s = make_server();
        let err = s
            .tool_plan_complete(&json!({"plan_id": "p1"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'sub_plan'");
    }

    #[tokio::test]
    async fn tool_plan_complete_unknown_plan_errors() {
        let s = make_server();
        let err = s
            .tool_plan_complete(&json!({"plan_id": "plan_zzz_no_such", "sub_plan": "sp"}))
            .await
            .unwrap_err();
        assert!(err.contains("not found"), "{}", err);
    }

    // ── tool_plan_set_status ──────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_plan_set_status_missing_plan_id_errors() {
        let s = make_server();
        let err = s
            .tool_plan_set_status(&json!({"sub_plan": "sp", "status": "pending"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'plan_id'");
    }

    #[tokio::test]
    async fn tool_plan_set_status_missing_sub_plan_errors() {
        let s = make_server();
        let err = s
            .tool_plan_set_status(&json!({"plan_id": "p1", "status": "pending"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'sub_plan'");
    }

    #[tokio::test]
    async fn tool_plan_set_status_missing_status_errors() {
        let s = make_server();
        let err = s
            .tool_plan_set_status(&json!({"plan_id": "p1", "sub_plan": "sp"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'status'");
    }

    #[tokio::test]
    async fn tool_plan_set_status_invalid_status_errors() {
        let s = make_server();
        let err = s
            .tool_plan_set_status(&json!({
                "plan_id": "p1",
                "sub_plan": "sp",
                "status": "bogus"
            }))
            .await
            .unwrap_err();
        assert!(err.contains("Invalid status"), "{}", err);
    }

    // ── tool_plan_merge ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_plan_merge_missing_plan_id_errors() {
        let s = make_server();
        let err = s.tool_plan_merge(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'plan_id'");
    }

    #[tokio::test]
    async fn tool_plan_merge_unknown_plan_errors() {
        let s = make_server();
        let err = s
            .tool_plan_merge(&json!({"plan_id": "plan_zzz_no_such"}))
            .await
            .unwrap_err();
        assert!(err.contains("not found"), "{}", err);
    }

    // ── tool_plan_delete ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_plan_delete_missing_plan_id_errors() {
        let s = make_server();
        let err = s.tool_plan_delete(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'plan_id'");
    }

    // ── tool_plan_archive ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_plan_archive_missing_plan_id_errors() {
        let s = make_server();
        let err = s.tool_plan_archive(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'plan_id'");
    }

    // ── tool_plan_update ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_plan_update_missing_plan_id_errors() {
        let s = make_server();
        let err = s
            .tool_plan_update(&json!({"sub_plans": []}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'plan_id'");
    }

    #[tokio::test]
    async fn tool_plan_update_missing_sub_plans_errors() {
        let s = make_server();
        let err = s
            .tool_plan_update(&json!({"plan_id": "p1"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'sub_plans' array");
    }

    // ── tool_plan_dry_merge ───────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_plan_dry_merge_missing_plan_id_errors() {
        let s = make_server();
        let err = s.tool_plan_dry_merge(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'plan_id'");
    }

    // ── tool_plan_dispatch ────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_plan_dispatch_missing_plan_id_errors() {
        let s = make_server();
        let err = s
            .tool_plan_dispatch(&json!({"sub_plan": "sp", "prompt": "do it"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'plan_id'");
    }

    #[tokio::test]
    async fn tool_plan_dispatch_missing_sub_plan_errors() {
        let s = make_server();
        let err = s
            .tool_plan_dispatch(&json!({"plan_id": "p1", "prompt": "do it"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'sub_plan'");
    }

    #[tokio::test]
    async fn tool_plan_dispatch_missing_prompt_errors() {
        let s = make_server();
        let err = s
            .tool_plan_dispatch(&json!({"plan_id": "p1", "sub_plan": "sp"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'prompt'");
    }

    // ── tool_plan_reconcile ───────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_plan_reconcile_no_plans_returns_ok() {
        let s = make_server();
        let out = s.tool_plan_reconcile(&json!({})).await.unwrap();
        assert!(
            out.contains("No stranded") || out.contains("RECONCILE"),
            "{}",
            out
        );
    }
}
