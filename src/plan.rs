use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub id: String,
    pub title: String,
    pub description: String,
    pub sub_plans: Vec<SubPlan>,
    pub status: PlanStatus,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubPlan {
    pub name: String,
    pub description: String,
    pub claimed_files: Vec<String>,
    pub depends_on: Vec<String>,
    pub status: SubPlanStatus,
    pub worktree_path: Option<String>,
    pub branch: String,
    pub updated_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch_log: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubPlanStatus {
    Pending,
    InProgress,
    Dispatched,
    Completed,
    Merged,
    Failed,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn new_plan(title: &str, description: &str) -> Plan {
    let ts = now_ms();
    Plan {
        id: format!("{:08x}", ts & 0xffffffff),
        title: title.to_string(),
        description: description.to_string(),
        sub_plans: Vec::new(),
        status: PlanStatus::Pending,
        created_at: ts,
        updated_at: ts,
        archived_at: None,
        archive_reason: None,
    }
}

pub fn new_sub_plan(
    plan_id: &str,
    name: &str,
    description: &str,
    claimed_files: Vec<String>,
    depends_on: Vec<String>,
) -> SubPlan {
    SubPlan {
        name: name.to_string(),
        description: description.to_string(),
        claimed_files,
        depends_on,
        status: SubPlanStatus::Pending,
        worktree_path: None,
        branch: format!("plan/{}/{}", plan_id, name),
        updated_at: now_ms(),
        dispatch_pid: None,
        dispatch_log: None,
        dispatched_at_ms: None,
        completed_at_ms: None,
        cost_note: None,
    }
}

pub fn validate_no_overlaps(sub_plans: &[SubPlan]) -> Result<(), String> {
    let mut file_owner: HashMap<&str, &str> = HashMap::new();
    for sp in sub_plans {
        for file in &sp.claimed_files {
            if let Some(owner) = file_owner.get(file.as_str()) {
                return Err(format!(
                    "file '{}' claimed by both '{}' and '{}'",
                    file, owner, sp.name
                ));
            }
            file_owner.insert(file.as_str(), sp.name.as_str());
        }
    }
    Ok(())
}

pub fn topo_sort(sub_plans: &[SubPlan]) -> Result<Vec<String>, String> {
    let names: HashSet<&str> = sub_plans.iter().map(|s| s.name.as_str()).collect();
    let mut in_degree: HashMap<&str, usize> = HashMap::new();
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();

    for sp in sub_plans {
        in_degree.entry(sp.name.as_str()).or_insert(0);
        adj.entry(sp.name.as_str()).or_default();
        for dep in &sp.depends_on {
            if !names.contains(dep.as_str()) {
                return Err(format!(
                    "'{}' depends on unknown sub-plan '{}'",
                    sp.name, dep
                ));
            }
            adj.entry(dep.as_str()).or_default().push(sp.name.as_str());
            *in_degree.entry(sp.name.as_str()).or_insert(0) += 1;
        }
    }

    let mut queue: VecDeque<&str> = in_degree
        .iter()
        .filter(|(_, deg)| **deg == 0)
        .map(|(name, _)| *name)
        .collect();

    let mut result: Vec<String> = Vec::new();

    while let Some(node) = queue.pop_front() {
        result.push(node.to_string());
        if let Some(neighbors) = adj.get(node) {
            for &neighbor in neighbors {
                let deg = in_degree.entry(neighbor).or_insert(0);
                *deg -= 1;
                if *deg == 0 {
                    queue.push_back(neighbor);
                }
            }
        }
    }

    if result.len() != sub_plans.len() {
        let remaining: Vec<&str> = in_degree
            .iter()
            .filter(|(_, deg)| **deg > 0)
            .map(|(name, _)| *name)
            .collect();
        return Err(format!("cycle detected: {:?}", remaining));
    }

    Ok(result)
}

pub fn plan_path(project_root: &Path, plan_id: &str) -> PathBuf {
    project_root
        .join(".gng")
        .join("plans")
        .join(format!("{}.json", plan_id))
}

pub fn worktree_path(
    project_root: &Path,
    sub_plan_name: &str,
    worktree_root: Option<&Path>,
) -> PathBuf {
    let repo_name = project_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo");
    let base = worktree_root.unwrap_or_else(|| project_root.parent().unwrap_or(project_root));
    base.join(format!("{}-plan-{}", repo_name, sub_plan_name))
}

pub fn load_plan(project_root: &Path, plan_id: &str) -> Result<Option<Plan>, String> {
    let path = plan_path(project_root, plan_id);
    if !path.exists() {
        return Ok(None);
    }
    let data = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read plan {}: {}", plan_id, e))?;
    let plan: Plan = serde_json::from_str(&data)
        .map_err(|e| format!("failed to parse plan {}: {}", plan_id, e))?;
    Ok(Some(plan))
}

pub fn save_plan(project_root: &Path, plan: &Plan) -> Result<(), String> {
    let plans_dir = project_root.join(".gng").join("plans");
    std::fs::create_dir_all(&plans_dir)
        .map_err(|e| format!("failed to create plans dir: {}", e))?;
    let path = plans_dir.join(format!("{}.json", plan.id));
    let data = serde_json::to_string_pretty(plan)
        .map_err(|e| format!("failed to serialize plan: {}", e))?;
    std::fs::write(&path, data).map_err(|e| format!("failed to write plan {}: {}", plan.id, e))?;
    Ok(())
}

fn rollback_worktrees(created_branches: &[String], created_paths: &[String], project_root: &Path) {
    for path in created_paths {
        let _ = std::process::Command::new("git")
            .current_dir(project_root)
            .args(["worktree", "remove", "--force", path])
            .output();
    }
    for branch in created_branches {
        let _ = std::process::Command::new("git")
            .current_dir(project_root)
            .args(["branch", "-D", branch])
            .output();
    }
}

pub fn create_worktrees(
    project_root: &Path,
    plan: &mut Plan,
    worktree_root: Option<&Path>,
) -> Result<(), String> {
    // Pass 1: pre-flight — validate all paths before touching git.
    for sub_plan in plan.sub_plans.iter() {
        if sub_plan.status != SubPlanStatus::Pending {
            continue;
        }
        let wt_path = worktree_path(project_root, &sub_plan.name, worktree_root);
        if wt_path.exists() {
            let owned = sub_plan
                .worktree_path
                .as_ref()
                .map(|p| Path::new(p) == wt_path)
                .unwrap_or(false);
            if !owned {
                return Err(format!(
                    "worktree path '{}' already exists (owned by a different plan). \
                     Remove it first: git worktree remove --force '{}'",
                    wt_path.display(),
                    wt_path.display()
                ));
            }
        }
    }

    // Pass 2: create worktrees, tracking what we create for rollback on failure.
    let mut created_branches: Vec<String> = Vec::new();
    let mut created_paths: Vec<String> = Vec::new();

    for sub_plan in plan.sub_plans.iter_mut() {
        if sub_plan.status != SubPlanStatus::Pending {
            continue;
        }
        let wt_path = worktree_path(project_root, &sub_plan.name, worktree_root);

        if let Some(parent) = wt_path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            rollback_worktrees(&created_branches, &created_paths, project_root);
            return Err(format!("failed to create worktree parent dir: {}", e));
        }

        // Reuse existing path (validated in pass 1 that we own it).
        if wt_path.exists() {
            sub_plan.worktree_path = Some(wt_path.to_string_lossy().to_string());
            // Keep status Pending — worktree ready but no agent dispatched yet.
            sub_plan.updated_at = now_ms();
            continue;
        }

        let wt_str = wt_path.to_str().unwrap_or("").to_string();
        let branch = sub_plan.branch.clone();

        let output = match std::process::Command::new("git")
            .current_dir(project_root)
            .args(["worktree", "add", "-b", &branch, &wt_str, "HEAD"])
            .output()
        {
            Err(e) => {
                rollback_worktrees(&created_branches, &created_paths, project_root);
                return Err(format!("failed to run git worktree add: {}", e));
            }
            Ok(o) => o,
        };

        let output = if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            if stderr.contains("already exists") || stderr.contains("already checked out") {
                match std::process::Command::new("git")
                    .current_dir(project_root)
                    .args(["worktree", "add", &wt_str, &branch])
                    .output()
                {
                    Err(e) => {
                        rollback_worktrees(&created_branches, &created_paths, project_root);
                        return Err(format!("failed to run git worktree add (reuse): {}", e));
                    }
                    Ok(o) => o,
                }
            } else {
                rollback_worktrees(&created_branches, &created_paths, project_root);
                return Err(format!(
                    "git worktree add failed for '{}': {} (rolled back {} branch(es))",
                    sub_plan.name,
                    stderr,
                    created_branches.len()
                ));
            }
        } else {
            output
        };

        if output.status.success() {
            created_branches.push(branch);
            created_paths.push(wt_str.clone());
            sub_plan.worktree_path = Some(wt_str.clone());
            // Keep status Pending — worktree ready but no agent dispatched yet.
            sub_plan.updated_at = now_ms();

            // Auto-mkdir parent directories of every claimed path (#10).
            for claimed in &sub_plan.claimed_files {
                let claimed_path = Path::new(claimed);
                let dir_in_wt = if claimed.ends_with('/') {
                    wt_path.join(claimed.trim_end_matches('/'))
                } else {
                    match claimed_path.parent() {
                        Some(p) if !p.as_os_str().is_empty() => wt_path.join(p),
                        _ => continue,
                    }
                };
                let _ = std::fs::create_dir_all(&dir_in_wt);
            }
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            rollback_worktrees(&created_branches, &created_paths, project_root);
            return Err(format!(
                "git worktree add failed for '{}': {} (rolled back {} branch(es))",
                sub_plan.name,
                stderr,
                created_branches.len()
            ));
        }
    }

    Ok(())
}

pub fn remove_worktree(project_root: &Path, sub_plan: &SubPlan) -> Result<(), String> {
    if let Some(ref wt_path) = sub_plan.worktree_path {
        let rm_out = std::process::Command::new("git")
            .current_dir(project_root)
            .args(["worktree", "remove", "--force", wt_path])
            .output()
            .map_err(|e| format!("failed to run git worktree remove: {}", e))?;
        if !rm_out.status.success() {
            let stderr = String::from_utf8_lossy(&rm_out.stderr);
            return Err(format!("git worktree remove failed: {}", stderr));
        }
    }

    let del_out = std::process::Command::new("git")
        .current_dir(project_root)
        .args(["branch", "-D", &sub_plan.branch])
        .output()
        .map_err(|e| format!("failed to run git branch -D: {}", e))?;
    if !del_out.status.success() {
        let stderr = String::from_utf8_lossy(&del_out.stderr);
        return Err(format!("git branch -D failed: {}", stderr));
    }

    Ok(())
}

fn parse_git_author(author: &str) -> Option<(&str, &str)> {
    let lt = author.find('<')?;
    let gt = author.rfind('>')?;
    Some((author[..lt].trim(), &author[lt + 1..gt]))
}

pub fn merge_sub_plan(
    project_root: &Path,
    plan_id: &str,
    sub_plan: &SubPlan,
    commit_author: Option<&str>,
) -> Result<(), String> {
    let msg = format!("plan/{}/{}: merge", plan_id, sub_plan.name);
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(project_root);
    if let Some(author) = commit_author
        && let Some((name, email)) = parse_git_author(author)
    {
        cmd.args(["-c", &format!("user.name={}", name)])
            .args(["-c", &format!("user.email={}", email)]);
    }
    cmd.args(["merge", "--no-ff", &sub_plan.branch, "-m", &msg]);
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run git merge: {}", e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git merge failed for '{}': {}",
            sub_plan.name, stderr
        ));
    }
    Ok(())
}

pub fn find_sub_plan_mut<'a>(plan: &'a mut Plan, name: &str) -> Option<&'a mut SubPlan> {
    plan.sub_plans.iter_mut().find(|sp| sp.name == name)
}

pub fn add_claim(plan: &mut Plan, sub_plan_name: &str, file_path: &str) -> Result<(), String> {
    // Check no other sub-plan already owns this file.
    for sp in &plan.sub_plans {
        if sp.name != sub_plan_name && sp.claimed_files.iter().any(|f| f == file_path) {
            return Err(format!(
                "file '{}' already claimed by '{}'",
                file_path, sp.name
            ));
        }
    }
    let sp = plan
        .sub_plans
        .iter_mut()
        .find(|sp| sp.name == sub_plan_name)
        .ok_or_else(|| format!("sub-plan '{}' not found", sub_plan_name))?;
    if !sp.claimed_files.iter().any(|f| f == file_path) {
        sp.claimed_files.push(file_path.to_string());
        sp.updated_at = now_ms();
    }
    Ok(())
}

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("name must not be empty".to_string());
    }
    for ch in name.chars() {
        if !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-' {
            return Err(format!(
                "invalid character '{}' in name '{}'; only [A-Za-z0-9_-] allowed",
                ch, name
            ));
        }
    }
    Ok(())
}

pub fn list_plans(project_root: &Path) -> Result<Vec<Plan>, String> {
    let plans_dir = project_root.join(".gng").join("plans");
    if !plans_dir.exists() {
        return Ok(Vec::new());
    }
    let entries =
        std::fs::read_dir(&plans_dir).map_err(|e| format!("failed to read plans dir: {}", e))?;
    let mut plans: Vec<Plan> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error: {}", e))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let data = std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {:?}: {}", path, e))?;
        match serde_json::from_str::<Plan>(&data) {
            Ok(plan) => plans.push(plan),
            Err(e) => {
                eprintln!("warn: skipping malformed plan {:?}: {}", path, e);
            }
        }
    }
    plans.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(plans)
}

pub fn list_archived_plans(project_root: &Path) -> Result<Vec<Plan>, String> {
    let archive_dir = project_root.join(".gng").join("plans").join("archived");
    if !archive_dir.exists() {
        return Ok(Vec::new());
    }
    let entries = std::fs::read_dir(&archive_dir)
        .map_err(|e| format!("failed to read archive dir: {}", e))?;
    let mut plans: Vec<Plan> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error: {}", e))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let data = std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {:?}: {}", path, e))?;
        match serde_json::from_str::<Plan>(&data) {
            Ok(plan) => plans.push(plan),
            Err(e) => eprintln!("warn: skipping malformed archived plan {:?}: {}", path, e),
        }
    }
    plans.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(plans)
}

/// Remove all worktrees + branches for a plan, then delete the plan file.
/// Checks both the active plans dir and the archived dir — so delete works
/// on archived plans too.
pub fn delete_plan(project_root: &Path, plan_id: &str) -> Result<Vec<String>, String> {
    let active_path = plan_path(project_root, plan_id);
    let archived_path = project_root
        .join(".gng")
        .join("plans")
        .join("archived")
        .join(format!("{}.json", plan_id));

    let plan_file = if active_path.exists() {
        active_path
    } else if archived_path.exists() {
        archived_path
    } else {
        return Err(format!(
            "plan '{}' not found (checked active and archived)",
            plan_id
        ));
    };

    let data = std::fs::read_to_string(&plan_file)
        .map_err(|e| format!("failed to read plan {}: {}", plan_id, e))?;
    let plan: Plan = serde_json::from_str(&data)
        .map_err(|e| format!("failed to parse plan {}: {}", plan_id, e))?;

    let mut warnings: Vec<String> = Vec::new();

    for sp in &plan.sub_plans {
        if sp.worktree_path.is_none() && sp.status == SubPlanStatus::Merged {
            continue;
        }
        if let Err(e) = remove_worktree(project_root, sp) {
            warnings.push(format!("{}: {}", sp.name, e));
        }
    }

    std::fs::remove_file(&plan_file).map_err(|e| format!("failed to delete plan file: {}", e))?;

    Ok(warnings)
}

/// Move a plan to .gng/plans/archived/ and stamp archived_at + optional reason.
pub fn archive_plan(
    project_root: &Path,
    plan_id: &str,
    reason: Option<&str>,
) -> Result<(), String> {
    let src = plan_path(project_root, plan_id);
    if !src.exists() {
        return Err(format!("plan '{}' not found", plan_id));
    }
    let data = std::fs::read_to_string(&src).map_err(|e| format!("failed to read plan: {}", e))?;
    let mut plan: Plan =
        serde_json::from_str(&data).map_err(|e| format!("failed to parse plan: {}", e))?;
    plan.archived_at = Some(now_ms());
    plan.archive_reason = reason.map(|r| r.to_string());

    let archive_dir = project_root.join(".gng").join("plans").join("archived");
    std::fs::create_dir_all(&archive_dir)
        .map_err(|e| format!("failed to create archive dir: {}", e))?;
    let dst = archive_dir.join(format!("{}.json", plan_id));
    let json =
        serde_json::to_string_pretty(&plan).map_err(|e| format!("failed to serialize: {}", e))?;
    std::fs::write(&dst, &json).map_err(|e| format!("failed to write archived plan: {}", e))?;
    std::fs::remove_file(&src).map_err(|e| format!("failed to remove original: {}", e))?;
    Ok(())
}

// ── Dispatch: spawn claude agent in a sub-plan's worktree ───────────────────

pub struct DispatchResult {
    pub sub_plan: String,
    pub worktree: PathBuf,
    pub pid: Option<u32>,
    pub log_file: PathBuf,
    pub output: Option<String>,
    pub exit_code: Option<i32>,
}

pub struct ReconcileEntry {
    pub plan_id: String,
    pub title: String,
    pub changes: Vec<(String, String)>, // (sub_plan_name, new_status_label)
}

/// Reconcile a single plan, returning an entry if any sub-plan status changed.
pub fn reconcile_plan_single(
    project_root: &Path,
    plan_id: &str,
) -> Result<Option<ReconcileEntry>, String> {
    let before = match load_plan(project_root, plan_id)? {
        Some(p) => p,
        None => return Err(format!("plan '{}' not found", plan_id)),
    };
    let changed = reconcile_dispatched_sub_plans(project_root, plan_id)?;
    if !changed {
        return Ok(None);
    }
    let after = match load_plan(project_root, plan_id)? {
        Some(p) => p,
        None => return Ok(None),
    };
    let mut changes = Vec::new();
    for (b, a) in before.sub_plans.iter().zip(after.sub_plans.iter()) {
        if b.status != a.status {
            changes.push((a.name.clone(), format!("{:?}", a.status)));
        }
    }
    Ok(if changes.is_empty() {
        None
    } else {
        Some(ReconcileEntry {
            plan_id: plan_id.to_string(),
            title: after.title,
            changes,
        })
    })
}

/// Walk every active plan in .gng/plans/ and reconcile any stranded sub-plans.
pub fn reconcile_all_plans(project_root: &Path) -> Result<Vec<ReconcileEntry>, String> {
    let plans_dir = project_root.join(".gng").join("plans");
    let mut entries = Vec::new();
    let dir = match std::fs::read_dir(&plans_dir) {
        Ok(d) => d,
        Err(_) => return Ok(vec![]),
    };
    for entry in dir.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let plan_id = match path.file_stem().and_then(|s| s.to_str()) {
            Some(s) => s.to_string(),
            None => continue,
        };
        if let Ok(Some(e)) = reconcile_plan_single(project_root, &plan_id) {
            entries.push(e);
        }
    }
    Ok(entries)
}

pub fn dispatch_sub_plan(
    project_root: &Path,
    plan_id: &str,
    sub_plan_name: &str,
    prompt: &str,
    wait: bool,
    agent_args: &[String],
) -> Result<DispatchResult, String> {
    // 1. Load plan
    let plan = load_plan(project_root, plan_id)
        .map_err(|e| format!("plan not found: {e}"))?
        .ok_or_else(|| format!("plan '{}' not found", plan_id))?;

    // 2. Find sub_plan (validate it exists; worktree_path() is derived from name)
    let _sub = plan
        .sub_plans
        .iter()
        .find(|s| s.name == sub_plan_name)
        .ok_or_else(|| {
            format!(
                "sub_plan '{}' not found in plan '{}'",
                sub_plan_name, plan_id
            )
        })?;

    // 3. Resolve worktree path
    let worktree = worktree_path(project_root, sub_plan_name, None);
    if !worktree.exists() {
        return Err(format!(
            "worktree does not exist at {:?} — run code_plan first",
            worktree
        ));
    }

    // 4. Create log dir
    let log_dir = project_root
        .join(".gng")
        .join("dispatch-logs")
        .join(plan_id);
    std::fs::create_dir_all(&log_dir).map_err(|e| format!("cannot create log dir: {e}"))?;
    let log_file = log_dir.join(format!("{}.log", sub_plan_name));

    // 5. Find claude binary
    let claude_bin = which_claude();

    // 6. Build command
    let log_out =
        std::fs::File::create(&log_file).map_err(|e| format!("cannot open log file: {e}"))?;
    let log_err = log_out
        .try_clone()
        .map_err(|e| format!("cannot clone log file handle: {e}"))?;

    let mut cmd = std::process::Command::new(&claude_bin);
    cmd.args([
        "--permission-mode",
        "bypassPermissions",
        "-p",
        prompt,
        "--output-format",
        "json",
    ])
    .args(agent_args)
    .current_dir(&worktree)
    .stdin(std::process::Stdio::null())
    .stdout(log_out)
    .stderr(log_err);

    // Isolate the child: new session + close all inherited fds >= 3.
    // Without this, the child inherits gng's MCP stdio pipes (fds 0 and 1
    // are replaced by dup2 above, but any other dup'd copies survive),
    // SQLite handles, and tokio eventfds — causing silent MCP disconnects
    // and SQLite write conflicts under concurrent dispatch.
    //
    // pre_exec runs after fork() in a single-threaded child of a
    // multi-threaded parent. The allocator may hold a mutex from another
    // thread that no longer exists in the child — so we MUST NOT allocate.
    // read_dir("/proc/self/fd") allocates; close_range(3, MAX, 0) does not.
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            // New session — prevents SIGINT propagation when the orchestrator
            // is Ctrl-C'd, and detaches from the parent's terminal.
            libc::setsid();
            // close_range is allocation-free and async-signal-safe (a raw
            // syscall). Available since Linux 5.9 (Oct 2020). Falls back to
            // a bounded loop on older kernels (ENOSYS → non-zero return).
            #[cfg(target_os = "linux")]
            {
                // SYS_close_range = 436 on both x86_64 and aarch64 Linux (kernel 5.9+).
                // Using raw syscall avoids a glibc version dependency (libc::close_range
                // requires glibc 2.34 headers; the syscall itself works on any kernel 5.9+).
                // Falls back to a bounded loop on older kernels (ENOSYS).
                if libc::syscall(436, 3u64, u64::MAX, 0u32) != 0 {
                    let max = libc::sysconf(libc::_SC_OPEN_MAX);
                    let max = if max > 0 { max as i32 } else { 1024 };
                    for fd in 3..max.min(65535) {
                        libc::close(fd);
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let max = libc::sysconf(libc::_SC_OPEN_MAX);
                let max = if max > 0 { max as i32 } else { 1024 };
                for fd in 3..max.min(65535) {
                    libc::close(fd);
                }
            }
            Ok(())
        });
    }

    if wait {
        // Synchronous wait: spawn child (stdout/stderr → log file via the
        // configured Stdio handles), wait for it, then return.
        // We use spawn()+wait() rather than output() because output() silently
        // replaces our pre-configured log-file Stdio with pipes, so the log
        // file would remain empty.
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to run claude: {e}"))?;
        let status = child
            .wait()
            .map_err(|e| format!("failed to wait for claude: {e}"))?;
        let exit_code = status.code();
        // Read back the log for the caller's display.
        let output_text = std::fs::read_to_string(&log_file).ok();
        Ok(DispatchResult {
            sub_plan: sub_plan_name.to_string(),
            worktree,
            pid: None,
            log_file,
            output: output_text,
            exit_code,
        })
    } else {
        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn claude: {e}"))?;
        let pid = child.id();
        let log_str = log_file.to_string_lossy().into_owned();
        let exit_file = log_file.with_extension("exit");

        // Drop the Child struct immediately after capturing the PID.
        // On Unix, Child::drop() is a no-op (no signal sent, no wait issued),
        // so the spawned process continues running independently in its own
        // session (setsid() above).  We reap it below via libc::waitpid so it
        // never becomes a zombie.
        //
        // Keeping a live Child handle in the thread is NOT used here because
        // dropping it after wait() is ambiguous across Rust versions; using
        // raw waitpid is allocation-free, signal-safe, and unambiguous.
        #[cfg(unix)]
        let raw_pid = pid as libc::pid_t;
        drop(child);

        // Background reaper: waitpid + write exit file + eager plan reconcile.
        // No allocator calls inside the hot path — only after waitpid returns.
        let project_root_owned = project_root.to_path_buf();
        let plan_id_owned = plan_id.to_string();
        let sub_plan_owned = sub_plan_name.to_string();
        std::thread::spawn(move || {
            #[cfg(unix)]
            let code: i32 = {
                let mut status: libc::c_int = 0;
                // WIFEXITED / WEXITSTATUS inline — avoids process::ExitStatus allocation.
                let ret = unsafe { libc::waitpid(raw_pid, &mut status, 0) };
                if ret == raw_pid && libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else {
                    -1
                }
            };
            #[cfg(not(unix))]
            let code: i32 = -1;

            let _ = std::fs::write(&exit_file, code.to_string());

            // Eager reconcile: flip sub-plan status in the plan JSON so
            // code_plan_status reflects reality without a manual reconcile call.
            if let Ok(Some(mut p)) = load_plan(&project_root_owned, &plan_id_owned) {
                if let Some(sp) = p.sub_plans.iter_mut().find(|s| s.name == sub_plan_owned) {
                    sp.status = if code == 0 {
                        SubPlanStatus::Completed
                    } else {
                        SubPlanStatus::Failed
                    };
                    sp.dispatch_pid = None;
                    if sp.completed_at_ms.is_none() {
                        sp.completed_at_ms = Some(now_ms());
                    }
                    sp.updated_at = now_ms();
                }
                let _ = save_plan(&project_root_owned, &p);
            }
        });

        // Persist initial dispatch state (Dispatched + PID) to the plan JSON.
        if let Ok(Some(mut p)) = load_plan(project_root, plan_id) {
            if let Some(sp) = p.sub_plans.iter_mut().find(|s| s.name == sub_plan_name) {
                sp.status = SubPlanStatus::Dispatched;
                sp.dispatch_pid = Some(pid);
                sp.dispatch_log = Some(log_str);
                sp.dispatched_at_ms = Some(now_ms());
                sp.updated_at = now_ms();
            }
            let _ = save_plan(project_root, &p);
        }

        Ok(DispatchResult {
            sub_plan: sub_plan_name.to_string(),
            worktree,
            pid: Some(pid),
            log_file,
            output: None,
            exit_code: None,
        })
    }
}

fn which_claude() -> PathBuf {
    for candidate in &["/root/.local/bin/claude", "/usr/local/bin/claude"] {
        let p = PathBuf::from(candidate);
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("claude")
}

/// Check if a dispatched agent is still running.
/// Uses /proc/<pid>/status and checks for zombie state (State: Z).
/// A zombie exists in /proc but has already exited — treat it as dead.
pub fn is_pid_alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{}/status", pid)) {
        Ok(s) => !s
            .lines()
            .any(|l| l.starts_with("State:") && l.contains('Z')),
        Err(_) => false,
    }
}

/// Read the exit code written by the background wait() thread.
/// Returns Some(code) when the agent has finished, None while still running.
pub fn dispatch_exit_code(log_file: &str) -> Option<i32> {
    let exit_path = std::path::Path::new(log_file).with_extension("exit");
    std::fs::read_to_string(&exit_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Reconcile sub-plans whose status is `Dispatched`.
///
/// Two-layer check (in order):
/// 1. `.exit` file written by the background wait() thread — gives exact exit code.
///    Works as long as gng mcp stayed alive until the child exited.
/// 2. PID liveness via `/proc/<pid>` — fallback for when gng mcp restarted before
///    the child finished (thread was killed, no exit file written). If the PID is
///    gone from /proc the child exited; we default to Completed (exit code unknown).
///
/// Returns true if any sub-plan status changed.
pub fn reconcile_dispatched_sub_plans(project_root: &Path, plan_id: &str) -> Result<bool, String> {
    let mut plan = match load_plan(project_root, plan_id)? {
        Some(p) => p,
        None => return Ok(false),
    };

    let mut changed = false;
    for sp in &mut plan.sub_plans {
        if sp.status != SubPlanStatus::Dispatched {
            continue;
        }

        // Layer 1: exit file (accurate exit code).
        if let Some(log) = &sp.dispatch_log.clone()
            && let Some(code) = dispatch_exit_code(log)
        {
            sp.status = if code == 0 {
                SubPlanStatus::Completed
            } else {
                SubPlanStatus::Failed
            };
            if sp.completed_at_ms.is_none() {
                sp.completed_at_ms = Some(now_ms());
            }
            sp.updated_at = now_ms();
            changed = true;
            continue;
        }

        // Layer 2: PID dead but no exit file (gng mcp restarted before child exited;
        // the background thread was killed; child was adopted by init and has since
        // finished). Default to Completed — we can't know the exit code.
        if let Some(pid) = sp.dispatch_pid
            && !is_pid_alive(pid)
        {
            sp.status = SubPlanStatus::Completed;
            if sp.completed_at_ms.is_none() {
                sp.completed_at_ms = Some(now_ms());
            }
            sp.updated_at = now_ms();
            changed = true;
        }
    }

    if changed {
        save_plan(project_root, &plan)?;
    }
    Ok(changed)
}

// ── Glob expansion (#9) ──────────────────────────────────────────────────────

/// Expand a claimed_files entry that may contain glob wildcards.
/// Returns the literal path unchanged when no wildcards present.
/// Returns an error if a glob pattern matches zero files.
pub fn expand_glob(project_root: &Path, pattern: &str) -> Result<Vec<String>, String> {
    if !pattern.contains('*') && !pattern.contains('?') {
        return Ok(vec![pattern.to_string()]);
    }
    let mut matches: Vec<String> = Vec::new();
    for entry in walkdir::WalkDir::new(project_root)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
    {
        if let Ok(rel) = entry.path().strip_prefix(project_root) {
            let rel_str = rel.to_string_lossy();
            if glob_match(pattern, &rel_str) {
                matches.push(rel_str.into_owned());
            }
        }
    }
    if matches.is_empty() {
        return Err(format!("glob pattern '{}' matched zero files", pattern));
    }
    matches.sort();
    Ok(matches)
}

pub(crate) fn glob_match(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let path_segs: Vec<&str> = path.split('/').collect();
    glob_match_segs(&pat_segs, &path_segs)
}

fn glob_match_segs(pat: &[&str], path: &[&str]) -> bool {
    match pat.first() {
        None => path.is_empty(),
        Some(&"**") => {
            let rest = &pat[1..];
            for i in 0..=path.len() {
                if glob_match_segs(rest, &path[i..]) {
                    return true;
                }
            }
            false
        }
        Some(seg) => match path.first() {
            None => false,
            Some(p) => glob_seg_match(seg, p) && glob_match_segs(&pat[1..], &path[1..]),
        },
    }
}

fn glob_seg_match(pat: &str, seg: &str) -> bool {
    seg_match(pat.as_bytes(), seg.as_bytes())
}

fn seg_match(p: &[u8], s: &[u8]) -> bool {
    match (p.first(), s.first()) {
        (None, None) => true,
        (Some(b'*'), _) => {
            for i in 0..=s.len() {
                if seg_match(&p[1..], &s[i..]) {
                    return true;
                }
            }
            false
        }
        (Some(b'?'), Some(_)) => seg_match(&p[1..], &s[1..]),
        (Some(&a), Some(&b)) if a == b => seg_match(&p[1..], &s[1..]),
        _ => false,
    }
}

// ── In-place plan update (#5) ────────────────────────────────────────────────

/// Update an existing plan's sub-plans incrementally.
/// - Adds new sub-plans (creates worktrees)
/// - Updates description / claimed_files / depends_on for existing sub-plans
/// - Removes sub-plans no longer in the list (refuses if they're already Merged)
pub fn update_plan(
    project_root: &Path,
    plan_id: &str,
    sub_plan_defs: &[(String, String, Vec<String>, Vec<String>)],
    worktree_root: Option<&Path>,
) -> Result<String, String> {
    let mut plan =
        load_plan(project_root, plan_id)?.ok_or_else(|| format!("plan '{}' not found", plan_id))?;

    let mut log: Vec<String> = Vec::new();

    // Pure upsert: listed sub-plans are added or updated; unlisted ones are left unchanged.
    // To remove a sub-plan explicitly pass it with a "remove": true field (not supported yet —
    // this prevents accidental data loss when an agent only lists the sub-plan it's touching).
    for (name, desc, claimed_files, depends_on) in sub_plan_defs {
        if let Some(sp) = plan.sub_plans.iter_mut().find(|sp| sp.name == *name) {
            sp.description = desc.clone();
            sp.claimed_files = claimed_files.clone();
            sp.depends_on = depends_on.clone();
            sp.updated_at = now_ms();
            log.push(format!("updated: {}", name));
        } else {
            let sp = new_sub_plan(
                &plan.id,
                name,
                desc,
                claimed_files.clone(),
                depends_on.clone(),
            );
            plan.sub_plans.push(sp);
            log.push(format!("added: {}", name));
        }
    }

    validate_no_overlaps(&plan.sub_plans)?;
    topo_sort(&plan.sub_plans)?;

    // Spin up worktrees for any newly added sub-plans.
    create_worktrees(project_root, &mut plan, worktree_root)?;

    plan.updated_at = now_ms();
    save_plan(project_root, &plan)?;

    Ok(log.join("\n"))
}

// ── Dry-merge check (#7) ─────────────────────────────────────────────────────

/// 3-way merge dry-run: simulates merging all completed/in-progress sub-plans
/// in topological order without touching master. Creates a temp branch, merges
/// each one, commits clean merges so subsequent ones build on top, aborts
/// conflicting ones and keeps going. Cleans up the temp branch afterward.
pub fn dry_merge_plan(project_root: &Path, plan_id: &str) -> Result<String, String> {
    let plan =
        load_plan(project_root, plan_id)?.ok_or_else(|| format!("plan '{}' not found", plan_id))?;

    let order = topo_sort(&plan.sub_plans)?;

    // Capture current branch to restore after.
    let head_out = std::process::Command::new("git")
        .current_dir(project_root)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .map_err(|e| format!("failed to get HEAD: {}", e))?;
    let orig_branch = String::from_utf8_lossy(&head_out.stdout).trim().to_string();

    // Require clean working tree.
    let status_out = std::process::Command::new("git")
        .current_dir(project_root)
        .args(["status", "--porcelain"])
        .output()
        .map_err(|e| format!("failed to check git status: {}", e))?;
    let all_lines: Vec<String> = String::from_utf8_lossy(&status_out.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect();
    let dirty: Vec<&str> = all_lines
        .iter()
        .filter(|l| !l.starts_with("??"))
        .map(|l| l.trim())
        .collect();
    let untracked = all_lines.iter().filter(|l| l.starts_with("??")).count();
    if !dirty.is_empty() {
        let examples = dirty.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        let tail = if dirty.len() > 3 {
            format!(" … and {} more", dirty.len() - 3)
        } else {
            String::new()
        };
        let untracked_note = if untracked > 0 {
            format!(
                " ({} untracked file(s) present but do not block this check.)",
                untracked
            )
        } else {
            String::new()
        };
        return Err(format!(
            "Working tree has {} uncommitted modification(s) — stash or commit before dry-merging. \
             Affected: {}{}.{}",
            dirty.len(),
            examples,
            tail,
            untracked_note
        ));
    }

    let temp_branch = format!("gng-dry-{}", &plan_id[..8.min(plan_id.len())]);

    // Remove any leftover temp branch from a prior failed run.
    let _ = std::process::Command::new("git")
        .current_dir(project_root)
        .args(["branch", "-D", &temp_branch])
        .output();

    let create = std::process::Command::new("git")
        .current_dir(project_root)
        .args(["checkout", "-b", &temp_branch])
        .output()
        .map_err(|e| format!("failed to create temp branch: {}", e))?;
    if !create.status.success() {
        let stderr = String::from_utf8_lossy(&create.stderr);
        return Err(format!("failed to create temp branch: {}", stderr.trim()));
    }

    // (name, clean, detail)
    let mut results: Vec<(String, bool, String)> = Vec::new();

    for name in &order {
        let sp = match plan
            .sub_plans
            .iter()
            .find(|sp| sp.name.as_str() == name.as_str())
        {
            Some(s) => s,
            None => continue,
        };

        if matches!(
            sp.status,
            SubPlanStatus::Merged | SubPlanStatus::Failed | SubPlanStatus::Pending
        ) {
            results.push((name.clone(), true, format!("skipped ({:?})", sp.status)));
            continue;
        }

        let merge_out = std::process::Command::new("git")
            .current_dir(project_root)
            .args(["merge", "--no-ff", "--no-commit", &sp.branch])
            .output()
            .map_err(|e| format!("merge check failed for {}: {}", name, e))?;

        if merge_out.status.success() {
            // Commit so the next sub-plan's merge builds on this result.
            let _ = std::process::Command::new("git")
                .current_dir(project_root)
                .args([
                    "commit",
                    "--allow-empty",
                    "-m",
                    &format!("dry-merge: {}", name),
                ])
                .output();
            results.push((name.clone(), true, "clean".to_string()));
        } else {
            let stdout = String::from_utf8_lossy(&merge_out.stdout);
            let conflicts: Vec<&str> = stdout
                .lines()
                .filter(|l| l.starts_with("CONFLICT"))
                .collect();
            let detail: String = if conflicts.is_empty() {
                String::from_utf8_lossy(&merge_out.stderr)
                    .trim()
                    .chars()
                    .take(120)
                    .collect()
            } else {
                conflicts.join("; ")
            };
            let _ = std::process::Command::new("git")
                .current_dir(project_root)
                .args(["merge", "--abort"])
                .output();
            results.push((name.clone(), false, detail));
        }
    }

    // Restore original branch and delete temp.
    let _ = std::process::Command::new("git")
        .current_dir(project_root)
        .args(["checkout", &orig_branch])
        .output();
    let _ = std::process::Command::new("git")
        .current_dir(project_root)
        .args(["branch", "-D", &temp_branch])
        .output();

    let had_conflicts = results.iter().any(|(_, ok, _)| !ok);

    let mut out = format!("DRY MERGE — plan {}\n", plan_id);
    out.push_str("──────────────────────────────────\n");
    for (name, ok, detail) in &results {
        if *ok {
            let label = if detail == "clean" {
                "clean"
            } else {
                detail.as_str()
            };
            out.push_str(&format!("  {:<20} ok   {}\n", name, label));
        } else {
            out.push_str(&format!("  {:<20} CONFLICT: {}\n", name, detail));
        }
    }
    out.push_str("──────────────────────────────────\n");
    if had_conflicts {
        out.push_str("Conflicts detected. Resolve before running code_plan_merge.\n");
    } else {
        out.push_str("No conflicts — safe to run code_plan_merge.\n");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── helpers ──────────────────────────────────────────────────────────────

    fn make_sub_plan(name: &str, files: Vec<&str>, deps: Vec<&str>) -> SubPlan {
        SubPlan {
            name: name.to_string(),
            description: String::new(),
            claimed_files: files.iter().map(|s| s.to_string()).collect(),
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
            status: SubPlanStatus::Pending,
            worktree_path: None,
            branch: format!("plan/test/{}", name),
            updated_at: now_ms(),
            dispatch_pid: None,
            dispatch_log: None,
            dispatched_at_ms: None,
            completed_at_ms: None,
            cost_note: None,
        }
    }

    fn make_plan_with_subs(subs: Vec<SubPlan>) -> Plan {
        let mut p = new_plan("title", "desc");
        p.sub_plans = subs;
        p
    }

    // ── validate_name ────────────────────────────────────────────────────────

    #[test]
    fn validate_name_accepts_alphanumeric() {
        assert!(validate_name("abc123").is_ok());
    }

    #[test]
    fn validate_name_accepts_dash_and_underscore() {
        assert!(validate_name("my-plan_v1").is_ok());
    }

    #[test]
    fn validate_name_rejects_empty() {
        assert!(validate_name("").is_err());
    }

    #[test]
    fn validate_name_rejects_space() {
        let e = validate_name("my plan").unwrap_err();
        assert!(e.contains(' '.to_string().as_str()));
    }

    #[test]
    fn validate_name_rejects_slash() {
        assert!(validate_name("a/b").is_err());
    }

    #[test]
    fn validate_name_rejects_dot() {
        assert!(validate_name("a.b").is_err());
    }

    // ── validate_no_overlaps ─────────────────────────────────────────────────

    #[test]
    fn validate_no_overlaps_empty_is_ok() {
        assert!(validate_no_overlaps(&[]).is_ok());
    }

    #[test]
    fn validate_no_overlaps_disjoint_files_ok() {
        let subs = vec![
            make_sub_plan("a", vec!["src/a.rs"], vec![]),
            make_sub_plan("b", vec!["src/b.rs"], vec![]),
        ];
        assert!(validate_no_overlaps(&subs).is_ok());
    }

    #[test]
    fn validate_no_overlaps_detects_conflict() {
        let subs = vec![
            make_sub_plan("a", vec!["src/shared.rs"], vec![]),
            make_sub_plan("b", vec!["src/shared.rs"], vec![]),
        ];
        let e = validate_no_overlaps(&subs).unwrap_err();
        assert!(e.contains("shared.rs"));
        assert!(e.contains('\''.to_string().as_str()));
    }

    #[test]
    fn validate_no_overlaps_duplicate_within_same_sub_plan_errors() {
        // The function inserts each file independently, so a duplicate within
        // the same sub-plan is caught as a self-conflict.
        let subs = vec![make_sub_plan("a", vec!["src/x.rs", "src/x.rs"], vec![])];
        assert!(validate_no_overlaps(&subs).is_err());
    }

    // ── topo_sort ────────────────────────────────────────────────────────────

    #[test]
    fn topo_sort_empty_is_ok() {
        assert_eq!(topo_sort(&[]).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn topo_sort_single_node() {
        let subs = vec![make_sub_plan("a", vec![], vec![])];
        assert_eq!(topo_sort(&subs).unwrap(), vec!["a"]);
    }

    #[test]
    fn topo_sort_linear_chain() {
        let subs = vec![
            make_sub_plan("a", vec![], vec![]),
            make_sub_plan("b", vec![], vec!["a"]),
            make_sub_plan("c", vec![], vec!["b"]),
        ];
        let order = topo_sort(&subs).unwrap();
        let pos_a = order.iter().position(|x| x == "a").unwrap();
        let pos_b = order.iter().position(|x| x == "b").unwrap();
        let pos_c = order.iter().position(|x| x == "c").unwrap();
        assert!(pos_a < pos_b && pos_b < pos_c);
    }

    #[test]
    fn topo_sort_independent_nodes_all_present() {
        let subs = vec![
            make_sub_plan("x", vec![], vec![]),
            make_sub_plan("y", vec![], vec![]),
        ];
        let mut order = topo_sort(&subs).unwrap();
        order.sort();
        assert_eq!(order, vec!["x", "y"]);
    }

    #[test]
    fn topo_sort_detects_cycle() {
        let subs = vec![
            make_sub_plan("a", vec![], vec!["b"]),
            make_sub_plan("b", vec![], vec!["a"]),
        ];
        let e = topo_sort(&subs).unwrap_err();
        assert!(e.contains("cycle"));
    }

    #[test]
    fn topo_sort_rejects_unknown_dependency() {
        let subs = vec![make_sub_plan("a", vec![], vec!["ghost"])];
        let e = topo_sort(&subs).unwrap_err();
        assert!(e.contains("ghost"));
    }

    // ── new_plan ─────────────────────────────────────────────────────────────

    #[test]
    fn new_plan_status_is_pending() {
        let p = new_plan("T", "D");
        assert_eq!(p.status, PlanStatus::Pending);
    }

    #[test]
    fn new_plan_id_is_8_hex_chars() {
        let p = new_plan("T", "D");
        assert_eq!(p.id.len(), 8);
        assert!(p.id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn new_plan_stores_title_and_description() {
        let p = new_plan("My Title", "My desc");
        assert_eq!(p.title, "My Title");
        assert_eq!(p.description, "My desc");
    }

    #[test]
    fn new_plan_sub_plans_initially_empty() {
        assert!(new_plan("T", "D").sub_plans.is_empty());
    }

    // ── new_sub_plan ─────────────────────────────────────────────────────────

    #[test]
    fn new_sub_plan_status_is_pending() {
        let sp = new_sub_plan("pid", "api", "desc", vec![], vec![]);
        assert_eq!(sp.status, SubPlanStatus::Pending);
    }

    #[test]
    fn new_sub_plan_branch_includes_plan_id_and_name() {
        let sp = new_sub_plan("abc123", "auth", "desc", vec![], vec![]);
        assert!(sp.branch.contains("abc123"));
        assert!(sp.branch.contains("auth"));
    }

    #[test]
    fn new_sub_plan_stores_claimed_files() {
        let sp = new_sub_plan("p", "s", "d", vec!["src/a.rs".to_string()], vec![]);
        assert_eq!(sp.claimed_files, vec!["src/a.rs"]);
    }

    // ── find_sub_plan_mut ────────────────────────────────────────────────────

    #[test]
    fn find_sub_plan_mut_returns_some_for_existing() {
        let mut plan = make_plan_with_subs(vec![make_sub_plan("alpha", vec![], vec![])]);
        assert!(find_sub_plan_mut(&mut plan, "alpha").is_some());
    }

    #[test]
    fn find_sub_plan_mut_returns_none_for_missing() {
        let mut plan = make_plan_with_subs(vec![make_sub_plan("alpha", vec![], vec![])]);
        assert!(find_sub_plan_mut(&mut plan, "beta").is_none());
    }

    #[test]
    fn find_sub_plan_mut_allows_mutation() {
        let mut plan = make_plan_with_subs(vec![make_sub_plan("a", vec![], vec![])]);
        find_sub_plan_mut(&mut plan, "a").unwrap().status = SubPlanStatus::Completed;
        assert_eq!(plan.sub_plans[0].status, SubPlanStatus::Completed);
    }

    // ── add_claim ────────────────────────────────────────────────────────────

    #[test]
    fn add_claim_adds_file_to_sub_plan() {
        let mut plan = make_plan_with_subs(vec![make_sub_plan("a", vec![], vec![])]);
        add_claim(&mut plan, "a", "src/new.rs").unwrap();
        assert!(
            plan.sub_plans[0]
                .claimed_files
                .contains(&"src/new.rs".to_string())
        );
    }

    #[test]
    fn add_claim_is_idempotent() {
        let mut plan = make_plan_with_subs(vec![make_sub_plan("a", vec!["src/x.rs"], vec![])]);
        add_claim(&mut plan, "a", "src/x.rs").unwrap();
        assert_eq!(plan.sub_plans[0].claimed_files.len(), 1);
    }

    #[test]
    fn add_claim_rejects_cross_plan_conflict() {
        let mut plan = make_plan_with_subs(vec![
            make_sub_plan("a", vec!["src/shared.rs"], vec![]),
            make_sub_plan("b", vec![], vec![]),
        ]);
        let e = add_claim(&mut plan, "b", "src/shared.rs").unwrap_err();
        assert!(e.contains("already claimed"));
    }

    #[test]
    fn add_claim_returns_err_for_unknown_sub_plan() {
        let mut plan = make_plan_with_subs(vec![]);
        let e = add_claim(&mut plan, "ghost", "src/x.rs").unwrap_err();
        assert!(e.contains("not found"));
    }

    // ── plan_path / worktree_path ────────────────────────────────────────────

    #[test]
    fn plan_path_ends_with_plan_id_json() {
        let p = plan_path(Path::new("/proj"), "abc123");
        assert!(p.to_string_lossy().ends_with("abc123.json"));
    }

    #[test]
    fn plan_path_is_under_gng_plans() {
        let p = plan_path(Path::new("/proj"), "id");
        assert!(p.to_string_lossy().contains(".gng/plans"));
    }

    #[test]
    fn worktree_path_uses_repo_name_and_sub_plan() {
        let root = Path::new("/home/user/myrepo");
        let p = worktree_path(root, "auth", None);
        let s = p.to_string_lossy();
        assert!(s.contains("myrepo"));
        assert!(s.contains("auth"));
    }

    #[test]
    fn worktree_path_uses_custom_root_when_provided() {
        let root = Path::new("/home/user/myrepo");
        let custom = Path::new("/tmp/worktrees");
        let p = worktree_path(root, "auth", Some(custom));
        assert!(p.to_string_lossy().starts_with("/tmp/worktrees"));
    }

    // ── parse_git_author ─────────────────────────────────────────────────────

    #[test]
    fn parse_git_author_extracts_name_and_email() {
        let (name, email) = parse_git_author("Alice <alice@example.com>").unwrap();
        assert_eq!(name, "Alice");
        assert_eq!(email, "alice@example.com");
    }

    #[test]
    fn parse_git_author_trims_whitespace_from_name() {
        let (name, _) = parse_git_author("Bob Smith  <bob@x.com>").unwrap();
        assert_eq!(name, "Bob Smith");
    }

    #[test]
    fn parse_git_author_returns_none_without_angle_brackets() {
        assert!(parse_git_author("no-email").is_none());
    }

    // ── glob / seg_match ─────────────────────────────────────────────────────

    #[test]
    fn glob_match_literal_matches_exact() {
        assert!(glob_match("src/main.rs", "src/main.rs"));
    }

    #[test]
    fn glob_match_literal_rejects_different() {
        assert!(!glob_match("src/main.rs", "src/lib.rs"));
    }

    #[test]
    fn glob_match_star_matches_any_segment_chars() {
        assert!(glob_match("src/*.rs", "src/main.rs"));
        assert!(glob_match("src/*.rs", "src/lib.rs"));
    }

    #[test]
    fn glob_match_star_does_not_cross_slash() {
        assert!(!glob_match("src/*.rs", "src/a/b.rs"));
    }

    #[test]
    fn glob_match_double_star_crosses_dirs() {
        assert!(glob_match("src/**/*.rs", "src/a/b/c.rs"));
        assert!(glob_match("src/**/*.rs", "src/main.rs"));
    }

    #[test]
    fn glob_match_question_matches_one_char() {
        assert!(glob_match("src/?.rs", "src/a.rs"));
        assert!(!glob_match("src/?.rs", "src/ab.rs"));
    }

    #[test]
    fn seg_match_empty_pattern_matches_empty() {
        assert!(seg_match(b"", b""));
    }

    #[test]
    fn seg_match_empty_pattern_rejects_nonempty() {
        assert!(!seg_match(b"", b"x"));
    }

    // ── now_ms ───────────────────────────────────────────────────────────────

    #[test]
    fn now_ms_is_nonzero() {
        assert!(now_ms() > 0);
    }

    #[test]
    fn now_ms_is_monotone() {
        let a = now_ms();
        let b = now_ms();
        assert!(b >= a);
    }

    // ── save_plan + load_plan round-trip ─────────────────────────────────────

    #[test]
    fn save_and_load_plan_round_trip() {
        let dir = std::env::temp_dir().join("gng_plan_test_rt");
        std::fs::create_dir_all(&dir).unwrap();
        let plan = new_plan("round-trip", "desc");
        save_plan(&dir, &plan).unwrap();
        let loaded = load_plan(&dir, &plan.id).unwrap().unwrap();
        assert_eq!(loaded.id, plan.id);
        assert_eq!(loaded.title, plan.title);
        assert_eq!(loaded.status, PlanStatus::Pending);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_plan_returns_none_for_missing_id() {
        let dir = std::env::temp_dir().join("gng_plan_test_missing");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(load_plan(&dir, "doesnotexist").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── dispatch_exit_code ───────────────────────────────────────────────────

    #[test]
    fn dispatch_exit_code_reads_zero() {
        let dir = std::env::temp_dir().join("gng_exit_code_test");
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("agent.log");
        let exit = log.with_extension("exit");
        std::fs::write(&exit, "0").unwrap();
        assert_eq!(dispatch_exit_code(log.to_str().unwrap()), Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dispatch_exit_code_reads_nonzero() {
        let dir = std::env::temp_dir().join("gng_exit_code_test2");
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("agent.log");
        let exit = log.with_extension("exit");
        std::fs::write(&exit, "1").unwrap();
        assert_eq!(dispatch_exit_code(log.to_str().unwrap()), Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dispatch_exit_code_returns_none_when_no_file() {
        assert!(dispatch_exit_code("/tmp/gng_no_such_exit_file_abc.log").is_none());
    }
}
