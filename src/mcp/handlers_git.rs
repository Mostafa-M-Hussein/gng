use super::*;
use serde_json::Value;

impl McpServer {
    /// Resolve the git work-tree to run git commands in. Defensive: if the Ganglia
    /// project root is itself a git repo this returns it (behaviour unchanged).
    /// Otherwise - the audit's sub-directory-clone case where the project root is a
    /// PARENT of the real repo - it discovers the repo in an immediate sub-directory
    /// so the git tools work instead of hard-erroring. None when no repo is found.
    fn git_root(&self) -> Option<std::path::PathBuf> {
        if self.probe_git_repo() {
            return Some(self.project_root.clone());
        }
        let mut dirs: Vec<std::path::PathBuf> = std::fs::read_dir(&self.project_root)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        dirs.iter().find_map(|d| Self::git_toplevel(d))
    }

    /// `git -C <dir> rev-parse --show-toplevel`, if `dir` is inside a work tree.
    fn git_toplevel(dir: &std::path::Path) -> Option<std::path::PathBuf> {
        let dirs = dir.to_string_lossy().into_owned();
        let out = std::process::Command::new("git")
            .args(["-C", dirs.as_str(), "rev-parse", "--show-toplevel"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let top = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!top.is_empty()).then(|| std::path::PathBuf::from(top))
    }

    /// Translate a project-root-relative path to one relative to `root` (the git
    /// work-tree). A no-op when `root == project_root` (the common case).
    fn git_rebase(&self, root: &std::path::Path, rel: &str) -> String {
        self.project_root
            .join(rel)
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| rel.to_string())
    }

    pub(super) async fn tool_diff_context(&self, args: &Value) -> Result<String, String> {
        let base = args
            .get("base")
            .and_then(|v| v.as_str())
            .unwrap_or("HEAD~1");
        let include_callers = args
            .get("include_callers")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        // Pre-flight: verify git is installed, then that this is a git repo.
        if !Self::git_available() {
            return Err(format!(
                "git is not installed. code_diff_context requires git.\n{}",
                Self::install_hint("git")
            ));
        }
        let groot = match self.git_root() {
            Some(r) => r,
            None => return Err("Not a git repository. code_diff_context requires git.".to_string()),
        };

        // Run git diff to get changed files
        let output = std::process::Command::new("git")
            .args(["diff", "--name-only", base])
            .current_dir(&groot)
            .output()
            .map_err(|e| format!("Failed to run git diff: {}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // Shallow clones don't have HEAD~1; surface a friendly hint instead
            // of the raw git error so agents know what to do.
            if stderr.contains("unknown revision")
                || stderr.contains("ambiguous argument")
                || stderr.contains("bad revision")
            {
                return Ok(format!(
                    "📊 DIFF CONTEXT (vs {})\n\nNo diff available: ref `{}` is unreachable.\n\n\
                     Likely cause: this is a shallow clone (or `{}` doesn't exist).\n\
                     Fixes:\n  • `git fetch --unshallow` to deepen history\n  \
                     • or pass `base=<existing-ref>` (try `git log --oneline -3` to see what's local)",
                    base, base, base,
                ));
            }
            return Err(format!("git diff failed: {}", stderr));
        }

        let _changed_files: Vec<&str> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .into_iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .iter()
            .map(|s| s.as_str())
            .collect();

        // Get detailed diff to find changed functions
        let diff_output = std::process::Command::new("git")
            .args(["diff", "-U0", base])
            .current_dir(&groot)
            .output()
            .map_err(|e| format!("Failed to run git diff: {}", e))?;

        let diff_text = String::from_utf8_lossy(&diff_output.stdout);

        // Parse diff to find changed line numbers
        let mut changed_lines: HashMap<String, Vec<u32>> = HashMap::new();
        let mut current_file = String::new();

        for line in diff_text.lines() {
            if let Some(stripped) = line.strip_prefix("+++ b/") {
                current_file = stripped.to_string();
            } else if line.starts_with("@@ ") {
                // Parse @@ -start,count +start,count @@
                if let Some(plus_idx) = line.find('+') {
                    let rest = &line[plus_idx + 1..];
                    if let Some(comma_or_space) = rest.find([',', ' '])
                        && let Ok(start_line) = rest[..comma_or_space].parse::<u32>()
                    {
                        changed_lines
                            .entry(current_file.clone())
                            .or_default()
                            .push(start_line);
                    }
                }
            }
        }

        // Get all nodes from graph
        let store = self.store.read().await;
        let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;

        // Find functions in changed files at changed lines
        let mut changed_functions: Vec<(String, String, String, i64)> = Vec::new();

        for (_, name, node_type, file_path, start_line, end_line) in &nodes {
            // Only call/structural symbols — imports, raw variables, and the
            // file node itself shouldn't be reported as "changed functions".
            if !matches!(
                node_type.as_str(),
                "FUNCTION" | "METHOD" | "CLASS" | "STRUCT" | "ENUM" | "INTERFACE" | "TYPE"
            ) {
                continue;
            }

            // Check if this file was changed
            let file_changed = changed_lines
                .keys()
                .any(|f| file_path.ends_with(f) || f.ends_with(file_path));
            if !file_changed {
                continue;
            }

            // Check if function's lines overlap with changed lines
            if let Some(lines) = changed_lines
                .iter()
                .find(|(f, _)| file_path.ends_with(*f) || f.ends_with(file_path))
                .map(|(_, lines)| lines)
            {
                let overlaps = lines
                    .iter()
                    .any(|&line| line >= *start_line as u32 && line <= *end_line as u32);

                if overlaps {
                    changed_functions.push((
                        name.clone(),
                        node_type.clone(),
                        file_path.clone(),
                        *start_line,
                    ));
                }
            }
        }

        // Build output
        let mut result = String::new();
        result.push_str(&format!("📊 DIFF CONTEXT (vs {})\n", base));
        result.push_str(&format!("Changed files: {}\n", changed_lines.len()));
        result.push_str(&format!("Changed symbols: {}\n", changed_functions.len()));
        result.push_str("─".repeat(50).as_str());
        result.push_str("\n\n");

        if changed_functions.is_empty() {
            result.push_str("No function changes detected in diff.\n");
            return Ok(result);
        }

        result.push_str("🔄 CHANGED FUNCTIONS:\n\n");

        for (name, node_type, file_path, line) in &changed_functions {
            let short_file = file_path.split('/').next_back().unwrap_or(file_path);
            result.push_str(&format!(
                "  {} {} ({}:{})\n",
                if node_type == "METHOD" {
                    "🔹"
                } else {
                    "🔸"
                },
                name,
                short_file,
                line
            ));

            // Get callers if requested
            if include_callers {
                let callers = store.get_callers(name).await.unwrap_or_default();
                if !callers.is_empty() {
                    result.push_str("     ← called by:\n");
                    for caller in callers.iter().take(5) {
                        result.push_str(&format!("       • {}\n", caller));
                    }
                    if callers.len() > 5 {
                        result.push_str(&format!("       ... and {} more\n", callers.len() - 5));
                    }
                }
            }
            result.push('\n');
        }

        result.push_str("Use code_get(name) to see the changed code");

        Ok(result)
    }

    /// `code_semantic_diff` — what a change *means*, not just what lines moved.
    /// Maps the diff (vs `base`, default HEAD) to changed symbols, flags
    /// signature-level (potentially breaking) changes, and rolls up the blast
    /// radius: the distinct callers that could be affected. Read-only.
    pub(super) async fn tool_semantic_diff(&self, args: &Value) -> Result<String, String> {
        use std::collections::{BTreeSet, HashMap};

        let base = args.get("base").and_then(|v| v.as_str()).unwrap_or("HEAD");
        if !Self::git_available() {
            return Err(format!(
                "git is not installed. code_semantic_diff requires git.\n{}",
                Self::install_hint("git")
            ));
        }
        let groot = match self.git_root() {
            Some(r) => r,
            None => {
                return Err("Not a git repository. code_semantic_diff requires git.".to_string());
            }
        };

        let diff = std::process::Command::new("git")
            .args(["diff", "-U0", base])
            .current_dir(&groot)
            .output()
            .map_err(|e| format!("git diff failed: {}", e))?;
        if !diff.status.success() {
            return Err(format!(
                "git diff vs '{}' failed: {}",
                base,
                String::from_utf8_lossy(&diff.stderr).trim()
            ));
        }
        let diff_text = String::from_utf8_lossy(&diff.stdout);

        // Per file: the changed line ranges on the new side (start..=start+count-1).
        let mut ranges: HashMap<String, Vec<(u32, u32)>> = HashMap::new();
        let mut file = String::new();
        for line in diff_text.lines() {
            if let Some(f) = line.strip_prefix("+++ b/") {
                file = f.to_string();
            } else if let Some(hunk) = line.strip_prefix("@@ ") {
                if let Some(plus) = hunk.find('+') {
                    let rest = &hunk[plus + 1..];
                    let end = rest.find(' ').unwrap_or(rest.len());
                    let spec = &rest[..end];
                    let (start, count) = match spec.split_once(',') {
                        Some((s, c)) => (s.parse().unwrap_or(0), c.parse().unwrap_or(1)),
                        None => (spec.parse().unwrap_or(0), 1u32),
                    };
                    if start > 0 {
                        ranges
                            .entry(file.clone())
                            .or_default()
                            .push((start, start + count.saturating_sub(1).max(0)));
                    }
                }
            }
        }
        if ranges.is_empty() {
            return Ok(format!(
                "No changes vs {} (working tree is clean or matches base).",
                base
            ));
        }

        let store = self.store.read().await;
        let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;

        // Changed symbols: structural nodes whose span overlaps a changed range.
        struct Changed {
            name: String,
            kind: String,
            file: String,
            line: i64,
            sig: bool,
        }
        let mut changed: Vec<Changed> = Vec::new();
        for (_, name, kind, fpath, start, endl) in &nodes {
            if !matches!(
                kind.as_str(),
                "FUNCTION" | "METHOD" | "CLASS" | "STRUCT" | "ENUM" | "INTERFACE" | "TYPE"
            ) {
                continue;
            }
            let rs = ranges
                .iter()
                .find(|(f, _)| fpath.ends_with(f.as_str()) || f.ends_with(fpath.as_str()))
                .map(|(_, r)| r);
            let Some(rs) = rs else { continue };
            // Graph start_line is 0-based; git diff line numbers are 1-based.
            let (s, e) = (*start as u32 + 1, *endl as u32 + 1);
            let overlaps = rs.iter().any(|&(a, b)| a <= e && b >= s);
            if !overlaps {
                continue;
            }
            // Signature line touched → the interface itself changed (potentially breaking).
            let sig = rs.iter().any(|&(a, b)| a <= s && b >= s);
            changed.push(Changed {
                name: name.clone(),
                kind: kind.clone(),
                file: fpath.clone(),
                line: *start + 1,
                sig,
            });
        }

        // Blast radius: distinct callers across all changed symbols.
        let mut blast: BTreeSet<String> = BTreeSet::new();
        let mut caller_of: HashMap<String, Vec<String>> = HashMap::new();
        for c in &changed {
            let callers = store.get_callers(&c.name).await.unwrap_or_default();
            for k in &callers {
                blast.insert(k.clone());
            }
            caller_of.insert(c.name.clone(), callers);
        }
        drop(store);

        let breaking = changed.iter().filter(|c| c.sig).count();
        let mut out = format!(
            "Semantic diff (vs {base})\n  {} file(s) changed · {} symbol(s) affected · {} signature/breaking · blast radius {} caller(s)\n\n",
            ranges.len(),
            changed.len(),
            breaking,
            blast.len()
        );
        if changed.is_empty() {
            out.push_str("Lines changed, but no tracked symbol's body was touched.\n");
            return Ok(out);
        }
        changed.sort_by(|a, b| b.sig.cmp(&a.sig).then(a.file.cmp(&b.file)));
        for c in &changed {
            let short = c.file.rsplit('/').next().unwrap_or(&c.file);
            let tag = if c.sig {
                "  ⚠ signature/breaking"
            } else {
                ""
            };
            out.push_str(&format!(
                "  {} {} ({}:{}){}\n",
                c.kind, c.name, short, c.line, tag
            ));
            let callers = caller_of.get(&c.name).cloned().unwrap_or_default();
            if !callers.is_empty() {
                let show: Vec<String> = callers.iter().take(6).cloned().collect();
                out.push_str(&format!(
                    "      ← affects: {}{}\n",
                    show.join(", "),
                    if callers.len() > 6 {
                        format!(" … +{}", callers.len() - 6)
                    } else {
                        String::new()
                    }
                ));
            }
        }
        Ok(out)
    }

    /// Trace call chain from a function (iterative BFS)

    pub(super) async fn tool_breaking_changes(&self, arguments: &Value) -> Result<String, String> {
        let base = arguments
            .get("base")
            .and_then(|v| v.as_str())
            .unwrap_or("HEAD~1");
        let path_filter = arguments
            .get("path")
            .and_then(|v| v.as_str())
            .map(|s| s.trim_start_matches("./").to_string());
        let include_added = arguments
            .get("include_added")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Pre-flight: verify git is installed, then that this is a git repo.
        if !Self::git_available() {
            return Err(format!(
                "git is not installed. code_breaking_changes requires git.\n{}",
                Self::install_hint("git")
            ));
        }
        let project_root = match self.git_root() {
            Some(r) => r,
            None => {
                return Err("Not a git repository. code_breaking_changes requires git.".to_string());
            }
        };

        // Resolve the ref so we get a stable error if it's bogus.
        let rev = std::process::Command::new("git")
            .args(["rev-parse", "--verify", base])
            .current_dir(&project_root)
            .output()
            .map_err(|e| format!("git rev-parse failed: {}", e))?;
        if !rev.status.success() {
            // Detect shallow clone: git rev-parse --is-shallow-repository returns "true"
            let is_shallow = std::process::Command::new("git")
                .args(["rev-parse", "--is-shallow-repository"])
                .current_dir(&project_root)
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
                .unwrap_or(false);
            return Err(if is_shallow {
                format!(
                    "git ref '{}' not found — this is a shallow clone. \
                     Run `git fetch --unshallow` to get full history, then retry.",
                    base
                )
            } else {
                format!(
                    "git ref '{}' not found: {}",
                    base,
                    String::from_utf8_lossy(&rev.stderr).trim()
                )
            });
        }

        // List changed files between ref and working tree.
        let diff = std::process::Command::new("git")
            .args(["diff", "--name-status", base])
            .current_dir(&project_root)
            .output()
            .map_err(|e| format!("git diff failed: {}", e))?;
        if !diff.status.success() {
            return Err(format!(
                "git diff failed: {}",
                String::from_utf8_lossy(&diff.stderr)
            ));
        }
        let diff_text = String::from_utf8_lossy(&diff.stdout);

        #[derive(Debug, Clone, Copy)]
        enum ChangeKind {
            Modified,
            Added,
            Deleted,
        }
        let mut files: Vec<(String, ChangeKind)> = Vec::new();
        for line in diff_text.lines() {
            let mut parts = line.split('\t');
            let status = match parts.next() {
                Some(s) if !s.is_empty() => s,
                _ => continue,
            };
            let path = match parts.next() {
                Some(p) => p.to_string(),
                None => continue,
            };
            let kind = match status.chars().next().unwrap_or(' ') {
                'A' => ChangeKind::Added,
                'D' => ChangeKind::Deleted,
                'M' | 'R' | 'C' | 'T' => ChangeKind::Modified,
                _ => continue,
            };
            if !is_supported_source(&path) {
                continue;
            }
            if let Some(p) = &path_filter
                && !path.starts_with(p)
            {
                continue;
            }
            files.push((path, kind));
        }

        if files.is_empty() {
            return Ok(format!(
                "No supported source files changed between {} and HEAD.",
                base
            ));
        }

        let mut removed_total = 0usize;
        let mut sigchg_total = 0usize;
        let mut added_total = 0usize;
        let mut sections: Vec<String> = Vec::new();

        for (file, kind) in &files {
            let old_text = match kind {
                ChangeKind::Added => String::new(),
                _ => {
                    let out = std::process::Command::new("git")
                        .args(["show", &format!("{}:{}", base, file)])
                        .current_dir(&project_root)
                        .output();
                    match out {
                        Ok(o) if o.status.success() => {
                            String::from_utf8_lossy(&o.stdout).to_string()
                        }
                        _ => String::new(),
                    }
                }
            };
            let new_text = match kind {
                ChangeKind::Deleted => String::new(),
                _ => std::fs::read_to_string(project_root.join(file)).unwrap_or_default(),
            };

            let old_syms = extract_signatures(file, &old_text);
            let new_syms = extract_signatures(file, &new_text);

            let mut removed: Vec<&Signature> = Vec::new();
            let mut sigchg: Vec<(&Signature, &Signature)> = Vec::new();
            let mut added: Vec<&Signature> = Vec::new();

            for old in &old_syms {
                match new_syms
                    .iter()
                    .find(|n| n.name == old.name && n.kind == old.kind)
                {
                    None => removed.push(old),
                    Some(new) if new.signature != old.signature => sigchg.push((old, new)),
                    _ => {}
                }
            }
            for new in &new_syms {
                if !old_syms
                    .iter()
                    .any(|o| o.name == new.name && o.kind == new.kind)
                {
                    added.push(new);
                }
            }

            if removed.is_empty() && sigchg.is_empty() && (added.is_empty() || !include_added) {
                continue;
            }

            removed_total += removed.len();
            sigchg_total += sigchg.len();
            added_total += added.len();

            let mut section = format!("\n— {}\n", file);
            for r in &removed {
                section.push_str(&format!("  REMOVED   {}\n", r.signature));
            }
            for (old, new) in &sigchg {
                section.push_str(&format!(
                    "  CHANGED   {}\n            was: {}\n",
                    new.signature, old.signature
                ));
            }
            if include_added {
                for a in &added {
                    section.push_str(&format!("  ADDED     {}\n", a.signature));
                }
            }
            sections.push(section);
        }

        if sections.is_empty() {
            return Ok(format!(
                "No breaking changes detected against {} ({} file{} scanned).",
                base,
                files.len(),
                if files.len() == 1 { "" } else { "s" }
            ));
        }

        let mut out = format!(
            "Breaking changes vs {}: {} removed, {} signature changes",
            base, removed_total, sigchg_total
        );
        if include_added {
            out.push_str(&format!(", {} added", added_total));
        }
        out.push_str(&format!(" across {} file(s).\n", sections.len()));
        for s in sections {
            out.push_str(&s);
        }
        Ok(out)
    }

    /// code_safe_move — relocate a TS/JS function or class to another file
    /// and rewrite every import that referenced it. Per-importer relative
    /// paths so imports stay correct from any depth. dry_run=true by default.

    pub(super) async fn tool_changelog(&self, arguments: &Value) -> Result<String, String> {
        let name = arguments
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' argument")?;
        let file = arguments.get("file").and_then(|v| v.as_str());
        let limit = arguments.get("limit").and_then(|v| v.as_i64()).unwrap_or(5) as usize;

        // Pre-flight: verify git is installed, then that this is a git repo.
        if !Self::git_available() {
            return Err(format!(
                "git is not installed. code_changelog requires git.\n{}",
                Self::install_hint("git")
            ));
        }
        let groot = match self.git_root() {
            Some(r) => r,
            None => return Err("Not a git repository. code_changelog requires git.".to_string()),
        };

        // If file not provided, search for function in graph
        let file_path = if let Some(f) = file {
            f.to_string()
        } else {
            // Search graph for function location
            let store = self.store.read().await;
            let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;

            let found = nodes.iter().find(|(_, n, _, _, _, _)| n == name);
            match found {
                Some((_, _, _, fp, _, _)) => fp.clone(),
                None => {
                    // Fallback: use ripgrep to find function
                    let result = std::process::Command::new("rg")
                        .args([
                            "-l",
                            &format!("fn {}|function {}|def {}|func {}", name, name, name, name),
                            ".",
                        ])
                        .current_dir(&self.project_root)
                        .output();

                    match result {
                        Ok(output) => {
                            let stdout = String::from_utf8_lossy(&output.stdout);
                            let first_file = stdout.lines().next();
                            match first_file {
                                Some(f) => f.to_string(),
                                None => {
                                    return Err(format!(
                                        "Function '{}' not found in codebase",
                                        name
                                    ));
                                }
                            }
                        }
                        Err(_) => return Err(format!("Function '{}' not found", name)),
                    }
                }
            }
        };

        // Use git log -L to get function-level history
        // Format: git log -L :funcname:file
        let git_file = self.git_rebase(&groot, &file_path);
        let result = std::process::Command::new("git")
            .args([
                "log",
                "-p",
                "--no-walk=unsorted",
                &format!("-L:{}:{}", name, git_file),
                &format!("-{}", limit),
                "--format=%h|%an|%ar|%s",
            ])
            .current_dir(&groot)
            .output();

        match result {
            Ok(output) => {
                if !output.status.success() {
                    // git log -L might not work for all languages, fallback to grep in git log
                    let fallback = std::process::Command::new("git")
                        .args([
                            "log",
                            "-p",
                            "-S",
                            name,
                            &format!("-{}", limit),
                            "--format=%h|%an|%ar|%s",
                            "--",
                            &git_file,
                        ])
                        .current_dir(&groot)
                        .output();

                    match fallback {
                        Ok(fb_output) => self.format_git_log(
                            &String::from_utf8_lossy(&fb_output.stdout),
                            name,
                            &file_path,
                        ),
                        Err(e) => Err(format!("Git error: {}", e)),
                    }
                } else {
                    self.format_git_log(&String::from_utf8_lossy(&output.stdout), name, &file_path)
                }
            }
            Err(e) => Err(format!("Git error: {}", e)),
        }
    }

    pub(super) fn format_git_log(
        &self,
        output: &str,
        name: &str,
        file: &str,
    ) -> Result<String, String> {
        if output.trim().is_empty() {
            return Ok(format!(
                "No git history found for `{}` in `{}`.\n\nThis may be new code or the file is not tracked.",
                name, file
            ));
        }

        let mut result = format!("## Git History: `{}`\n", name);
        result.push_str(&format!("File: {}\n\n", file));

        let mut current_commit: Option<(String, String, String, String)> = None;
        let mut diff_lines: Vec<String> = Vec::new();

        for line in output.lines() {
            if line.contains('|')
                && !line.starts_with('+')
                && !line.starts_with('-')
                && !line.starts_with(' ')
            {
                // New commit header
                if let Some((hash, author, date, msg)) = current_commit.take() {
                    result.push_str(&format!("### {} - {} ({} ago)\n", hash, msg, date));
                    result.push_str(&format!("Author: {}\n", author));
                    if !diff_lines.is_empty() {
                        result.push_str("```diff\n");
                        for dl in diff_lines.iter().take(10) {
                            result.push_str(dl);
                            result.push('\n');
                        }
                        if diff_lines.len() > 10 {
                            result
                                .push_str(&format!("... ({} more lines)\n", diff_lines.len() - 10));
                        }
                        result.push_str("```\n\n");
                    }
                    diff_lines.clear();
                }

                let parts: Vec<&str> = line.splitn(4, '|').collect();
                if parts.len() == 4 {
                    current_commit = Some((
                        parts[0].to_string(),
                        parts[1].to_string(),
                        parts[2].to_string(),
                        parts[3].to_string(),
                    ));
                }
            } else if line.starts_with('+') || line.starts_with('-') {
                diff_lines.push(line.to_string());
            }
        }

        // Handle last commit
        if let Some((hash, author, date, msg)) = current_commit {
            result.push_str(&format!("### {} - {} ({} ago)\n", hash, msg, date));
            result.push_str(&format!("Author: {}\n", author));
            if !diff_lines.is_empty() {
                result.push_str("```diff\n");
                for dl in diff_lines.iter().take(10) {
                    result.push_str(dl);
                    result.push('\n');
                }
                if diff_lines.len() > 10 {
                    result.push_str(&format!("... ({} more lines)\n", diff_lines.len() - 10));
                }
                result.push_str("```\n");
            }
        }

        Ok(result)
    }

    /// code_diff_plan — generate a PR review checklist from git diff.
    ///
    /// Identifies changed functions, scores them by blast radius (caller count),
    /// checks test coverage, and emits a structured checklist so reviewers know
    /// where to focus.
    pub(super) async fn tool_diff_plan(&self, arguments: &Value) -> Result<String, String> {
        if !Self::git_available() {
            return Err(format!(
                "code_diff_plan requires git.\n{}",
                Self::install_hint("git")
            ));
        }

        let base = arguments
            .get("base")
            .and_then(|v| v.as_str())
            .unwrap_or("main");
        let path_filter = arguments.get("path").and_then(|v| v.as_str());

        let root = &self.project_root;

        // 1. Get changed files.
        let mut cmd = std::process::Command::new("git");
        cmd.args(["diff", "--name-only", &format!("{}...HEAD", base)])
            .current_dir(root);
        let changed_files_raw = cmd
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let changed_files: Vec<&str> = changed_files_raw
            .lines()
            .filter(|f| path_filter.map(|p| f.contains(p)).unwrap_or(true))
            .collect();

        if changed_files.is_empty() {
            return Ok(format!(
                "📋 DIFF PLAN — no changed files found between {} and HEAD.\nMake sure '{}' exists and has diverged from HEAD.",
                base, base
            ));
        }

        // 2. Get the raw diff to extract changed function names.
        let mut diff_cmd = std::process::Command::new("git");
        diff_cmd
            .args(["diff", &format!("{}...HEAD", base), "--unified=0"])
            .current_dir(root);
        if let Some(p) = path_filter {
            diff_cmd.arg("--").arg(p);
        }
        let diff_raw = diff_cmd
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();

        // Extract added/changed function-like signatures from diff (+fn / +function / +async fn / +def / +class).
        let fn_re = regex::Regex::new(
            r"^\+\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:fn|function|def|class|func)\s+(\w+)",
        )
        .unwrap();
        let mut changed_fns: Vec<String> = fn_re
            .captures_iter(&diff_raw)
            .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
            .collect::<std::collections::HashSet<String>>()
            .into_iter()
            .collect();
        changed_fns.sort();

        // 3. For each changed function, query callers + tests from the graph.
        let store = self.store.read().await;
        let all_nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;

        #[derive(Debug)]
        struct FnInfo {
            name: String,
            callers: usize,
            has_tests: bool,
            file: String,
        }

        let mut fn_infos: Vec<FnInfo> = Vec::new();
        for fname in &changed_fns {
            let node = all_nodes.iter().find(|n| &n.1 == fname);
            if let Some(n) = node {
                // Count callers.
                let callers = store.get_callers(fname).await.map(|v| v.len()).unwrap_or(0);
                // Check for test coverage — look for test node names.
                let has_tests = all_nodes.iter().any(|n2| {
                    n2.1.contains(&format!("test_{}", fname))
                        || n2.1.contains(&format!("{}_test", fname))
                        || n2.1.contains(&format!("tests::{}", fname))
                });
                fn_infos.push(FnInfo {
                    name: fname.clone(),
                    callers,
                    has_tests,
                    file: n.3.clone(),
                });
            } else {
                fn_infos.push(FnInfo {
                    name: fname.clone(),
                    callers: 0,
                    has_tests: false,
                    file: String::new(),
                });
            }
        }
        drop(store);

        // 4. Sort by risk: many callers + no tests = highest risk first.
        fn_infos.sort_by(|a, b| {
            let risk_a = (if !a.has_tests { 10 } else { 0 }) + a.callers;
            let risk_b = (if !b.has_tests { 10 } else { 0 }) + b.callers;
            risk_b.cmp(&risk_a)
        });

        let total_files = changed_files.len();
        let total_fns = fn_infos.len();
        let high_risk: Vec<&FnInfo> = fn_infos
            .iter()
            .filter(|f| f.callers > 0 && !f.has_tests)
            .collect();

        // 5. Format output.
        let mut out = String::new();
        out.push_str(&format!(
            "📋 DIFF PLAN — {} vs HEAD\n{}\n",
            base,
            "─".repeat(50)
        ));
        out.push_str(&format!(
            "Changed: {} files · {} functions detected\n\n",
            total_files, total_fns
        ));

        // Changed files.
        out.push_str("## Changed files\n");
        for f in &changed_files {
            out.push_str(&format!("  • {}\n", f));
        }
        out.push('\n');

        // Function table.
        if !fn_infos.is_empty() {
            out.push_str("## Changed functions (sorted by risk)\n");
            out.push_str("  Function                         Callers  Tests  Risk\n");
            out.push_str("  ───────────────────────────────  ───────  ─────  ────\n");
            for f in &fn_infos {
                let risk = if f.callers > 5 && !f.has_tests {
                    "HIGH"
                } else if f.callers > 0 && !f.has_tests {
                    "MED"
                } else if f.has_tests {
                    "LOW"
                } else {
                    "LOW"
                };
                out.push_str(&format!(
                    "  {:<33}  {:>7}  {:>5}  {}\n",
                    if f.name.len() > 33 {
                        crate::mcp::safe_prefix(&f.name, 33)
                    } else {
                        &f.name
                    },
                    f.callers,
                    if f.has_tests { "yes" } else { "no" },
                    risk
                ));
            }
            out.push('\n');
        }

        // High-risk callout.
        if !high_risk.is_empty() {
            out.push_str("## ⚠ High-risk changes — callers exist, no tests\n");
            for f in &high_risk {
                out.push_str(&format!(
                    "  • {} ({} callers{})\n",
                    f.name,
                    f.callers,
                    if !f.file.is_empty() {
                        format!(" — {}", f.file)
                    } else {
                        String::new()
                    }
                ));
            }
            out.push('\n');
        }

        // Review checklist.
        out.push_str("## Review checklist\n");
        if total_fns == 0 {
            out.push_str("  [ ] No function-level changes detected — review file diffs directly\n");
        }
        for f in &fn_infos {
            let prefix = if f.callers > 0 && !f.has_tests {
                "[ ] !"
            } else {
                "[ ] "
            };
            out.push_str(&format!(
                "  {}Verify {} — {} callers\n",
                prefix, f.name, f.callers
            ));
            if !f.has_tests {
                out.push_str(&format!("  [ ]  Add test coverage for {}\n", f.name));
            }
        }
        out.push_str("  [ ] Run code_build() to confirm it compiles\n");
        out.push_str("  [ ] Run code_test() for the affected files\n");
        if !high_risk.is_empty() {
            out.push_str("  [ ] Run code_impact() on high-risk functions above\n");
        }

        Ok(out)
    }

    /// Removes local branches already merged into the base, and the clean
    /// worktrees that hold them. Dry run unless `dry_run=false`. Only ever
    /// uses the safe forms (`git branch -d`, `git worktree remove` without
    /// --force), so git itself refuses anything unmerged or dirty. Old
    /// unmerged branches are listed, never deleted.
    pub(super) async fn tool_branch_cleanup(&self, arguments: &Value) -> Result<String, String> {
        let root = self.git_root().ok_or("Not inside a git repository")?;
        let dry_run = arguments
            .get("dry_run")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let stale_days = arguments
            .get("stale_days")
            .and_then(|v| v.as_u64())
            .unwrap_or(30);
        let keep: Vec<String> = arguments
            .get("keep")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let git = |dir: &std::path::Path, args: &[&str]| -> Option<String> {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        let git_err = |dir: &std::path::Path, args: &[&str]| -> Result<(), String> {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .map_err(|e| e.to_string())?;
            if out.status.success() {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            }
        };

        let base = match arguments.get("base").and_then(|v| v.as_str()) {
            Some(b) => b.to_string(),
            None => ["main", "master"]
                .into_iter()
                .find(|b| git(&root, &["rev-parse", "--verify", "--quiet", b]).is_some())
                .ok_or("No main or master branch; pass `base`")?
                .to_string(),
        };
        git(&root, &["rev-parse", "--verify", "--quiet", &base])
            .ok_or_else(|| format!("Unknown base branch '{base}'"))?;
        let current = git(&root, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();

        // branch -> worktree path, for every worktree except the main checkout.
        let mut worktrees: Vec<(String, std::path::PathBuf)> = Vec::new();
        let porcelain = git(&root, &["worktree", "list", "--porcelain"]).unwrap_or_default();
        let mut path: Option<std::path::PathBuf> = None;
        let mut first = true;
        for line in porcelain.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(std::path::PathBuf::from(p));
            } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
                if let Some(p) = path.take()
                    && !first
                {
                    worktrees.push((b.to_string(), p));
                }
            } else if line.is_empty() {
                first = false;
                path = None;
            }
        }

        let merged: Vec<String> = git(
            &root,
            &["branch", "--merged", &base, "--format=%(refname:short)"],
        )
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .filter(|b| *b != base && *b != current && !keep.contains(b))
        .collect();

        let mut out = format!(
            "Branch cleanup against '{base}'{}\n\n",
            if dry_run {
                " (dry run — pass dry_run=false to apply)"
            } else {
                ""
            }
        );
        let mut removed_branches = 0usize;
        let mut removed_worktrees = 0usize;
        let mut kept: Vec<String> = Vec::new();

        for branch in &merged {
            if let Some((_, wt)) = worktrees.iter().find(|(b, _)| b == branch) {
                let dirty = !git(wt, &["status", "--porcelain"])
                    .unwrap_or_else(|| "?".into())
                    .is_empty();
                if dirty {
                    kept.push(format!(
                        "{branch} — its worktree {} has uncommitted changes",
                        wt.display()
                    ));
                    continue;
                }
                if dry_run {
                    out.push_str(&format!(
                        "would remove worktree {} ({branch})\n",
                        wt.display()
                    ));
                } else {
                    let wt_str = wt.to_string_lossy().to_string();
                    match git_err(&root, &["worktree", "remove", &wt_str]) {
                        Ok(()) => {
                            removed_worktrees += 1;
                            out.push_str(&format!(
                                "removed worktree {} ({branch})\n",
                                wt.display()
                            ));
                        }
                        Err(e) => {
                            kept.push(format!("{branch} — worktree not removed: {e}"));
                            continue;
                        }
                    }
                }
            }
            if dry_run {
                out.push_str(&format!("would delete merged branch {branch}\n"));
            } else {
                match git_err(&root, &["branch", "-d", branch]) {
                    Ok(()) => {
                        removed_branches += 1;
                        out.push_str(&format!("deleted merged branch {branch}\n"));
                    }
                    Err(e) => kept.push(format!("{branch} — not deleted: {e}")),
                }
            }
        }
        if merged.is_empty() {
            out.push_str(&format!("No local branches are merged into '{base}'.\n"));
        }

        let prune_args: &[&str] = if dry_run {
            &["worktree", "prune", "--dry-run", "--verbose"]
        } else {
            &["worktree", "prune", "--verbose"]
        };
        let pruned = std::process::Command::new("git")
            .args(prune_args)
            .current_dir(&root)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
            .unwrap_or_default();
        if !pruned.is_empty() {
            out.push_str(&format!(
                "\nWorktree records with a missing directory:\n{pruned}\n"
            ));
        }

        if !kept.is_empty() {
            out.push_str("\nKept:\n");
            for k in &kept {
                out.push_str(&format!("  {k}\n"));
            }
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let cutoff = now - (stale_days as i64) * 86_400;
        let stale: Vec<String> = git(
            &root,
            &[
                "for-each-ref",
                "refs/heads",
                "--format=%(refname:short) %(committerdate:unix)",
            ],
        )
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (name, ts) = l.rsplit_once(' ')?;
            let ts: i64 = ts.parse().ok()?;
            (ts < cutoff && name != base && name != current && !merged.iter().any(|m| m == name))
                .then(|| format!("  {name} — last commit {} days ago", (now - ts) / 86_400))
        })
        .collect();
        if !stale.is_empty() {
            out.push_str(&format!(
                "\nNot merged and older than {stale_days} days (left alone — delete by hand with `git branch -D` if finished):\n{}\n",
                stale.join("\n")
            ));
        }

        if !dry_run {
            out.push_str(&format!(
                "\nDone: {removed_branches} branch(es), {removed_worktrees} worktree(s) removed.\n"
            ));
        }
        Ok(out)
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

    #[tokio::test]
    async fn branch_cleanup_removes_only_merged_work() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?} failed");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "root"]);
        git(&["branch", "done"]);
        git(&["branch", "wip"]);
        git(&["checkout", "-q", "wip"]);
        git(&["commit", "-q", "--allow-empty", "-m", "unmerged"]);
        git(&["checkout", "-q", "main"]);
        let wt = dir.path().join("wt-done");
        git(&["worktree", "add", "-q", wt.to_str().unwrap(), "done"]);

        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let s = McpServer::new(crate::backend::Store::Cozo(cozo), repo.clone());
        let branches = || {
            let out = std::process::Command::new("git")
                .args(["branch", "--format=%(refname:short)"])
                .current_dir(&repo)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).to_string()
        };

        let report = s.tool_branch_cleanup(&json!({})).await.unwrap();
        assert!(
            report.contains("would delete merged branch done"),
            "{report}"
        );
        assert!(
            branches().contains("done") && wt.exists(),
            "dry run changed something"
        );

        let report = s
            .tool_branch_cleanup(&json!({"dry_run": false}))
            .await
            .unwrap();
        let left = branches();
        assert!(!left.contains("done"), "merged branch survived: {report}");
        assert!(!wt.exists(), "clean merged worktree survived: {report}");
        assert!(
            left.contains("wip"),
            "unmerged branch was deleted: {report}"
        );
    }

    // ── tool_diff_context ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_diff_context_smoke() {
        // temp_dir is not a git repo → returns Err with a clear message or Ok if git not present
        let s = make_server();
        let result = s.tool_diff_context(&json!({})).await;
        // Either "not installed" or "Not a git repository" — both are valid non-panics
        match result {
            Ok(_) => {}
            Err(e) => {
                assert!(
                    e.contains("git") || e.contains("repository"),
                    "unexpected error: {}",
                    e
                );
            }
        }
    }

    // ── tool_breaking_changes ─────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_breaking_changes_smoke() {
        let s = make_server();
        let result = s.tool_breaking_changes(&json!({})).await;
        match result {
            Ok(_) => {}
            Err(e) => {
                assert!(
                    e.contains("git") || e.contains("repository"),
                    "unexpected error: {}",
                    e
                );
            }
        }
    }

    // ── tool_changelog ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_changelog_missing_name_errors() {
        let s = make_server();
        let err = s.tool_changelog(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    // ── format_git_log ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn format_git_log_empty_output_returns_no_history_message() {
        let s = make_server();
        let out = s.format_git_log("", "myFn", "src/lib.rs").unwrap();
        assert!(out.contains("No git history"));
        assert!(out.contains("myFn"));
    }

    #[tokio::test]
    async fn format_git_log_single_commit_contains_hash() {
        let s = make_server();
        let log = "abc1234|Alice|2 days|fix: auth bug\n+added line\n-removed line\n";
        let out = s.format_git_log(log, "login", "src/auth.rs").unwrap();
        assert!(out.contains("abc1234"));
        assert!(out.contains("fix: auth bug"));
    }

    #[tokio::test]
    async fn format_git_log_includes_diff_lines() {
        let s = make_server();
        let log = "abc1234|Alice|1 day|feat: new\n+added content\n";
        let out = s.format_git_log(log, "fn", "f.rs").unwrap();
        assert!(out.contains("+added content"));
    }

    #[tokio::test]
    async fn format_git_log_includes_author() {
        let s = make_server();
        let log = "deadbeef|Bob Smith|3 hours|refactor: cleanup\n";
        let out = s.format_git_log(log, "doThing", "src/a.rs").unwrap();
        assert!(out.contains("Bob Smith"));
    }

    #[tokio::test]
    async fn format_git_log_starts_with_git_history_header() {
        let s = make_server();
        let log = "a1b2c3d4|Carol|1 week|chore: deps\n";
        let out = s.format_git_log(log, "myFn", "src/b.rs").unwrap();
        assert!(out.starts_with("## Git History:"));
    }

    #[tokio::test]
    async fn format_git_log_caps_diff_at_10_lines_with_overflow_note() {
        let s = make_server();
        let diff_lines: String = (0..15).map(|i| format!("+line {}\n", i)).collect();
        let log = format!("abc|Dev|1 day|msg\n{}", diff_lines);
        let out = s.format_git_log(&log, "fn", "f.rs").unwrap();
        assert!(out.contains("more lines"));
    }
    #[tokio::test]
    async fn git_root_resolves_repo_in_a_subdirectory() {
        use std::process::Command;
        let base = std::env::temp_dir().join(format!("gng_audit124_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let sub = base.join("flask");
        std::fs::create_dir_all(&sub).unwrap();
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&sub)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "t@t"])
            .current_dir(&sub)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "t"])
            .current_dir(&sub)
            .output()
            .unwrap();
        std::fs::write(sub.join("app.py"), "x\n").unwrap();
        Command::new("git")
            .args(["add", "-A"])
            .current_dir(&sub)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-qm", "init"])
            .current_dir(&sub)
            .output()
            .unwrap();

        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let store = crate::backend::Store::Cozo(cozo);
        let s = McpServer::new(store, base.clone());

        let root = s
            .git_root()
            .expect("resolver should find the sub-directory repo");
        assert_eq!(
            std::fs::canonicalize(&root).unwrap(),
            std::fs::canonicalize(&sub).unwrap()
        );
        assert_eq!(s.git_rebase(&root, "flask/app.py"), "app.py");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn git_root_is_unchanged_when_project_root_is_the_repo() {
        use std::process::Command;
        let base = std::env::temp_dir().join(format!("gng_audit124b_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&base)
            .output()
            .unwrap();

        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let store = crate::backend::Store::Cozo(cozo);
        let s = McpServer::new(store, base.clone());

        let root = s.git_root().expect("project root is itself a repo");
        assert_eq!(
            std::fs::canonicalize(&root).unwrap(),
            std::fs::canonicalize(&base).unwrap()
        );
        assert_eq!(s.git_rebase(&root, "src/a.rs"), "src/a.rs");
        let _ = std::fs::remove_dir_all(&base);
    }
    #[tokio::test]
    async fn git_tools_work_end_to_end_on_a_subdirectory_clone() {
        use std::process::Command;
        let base = std::env::temp_dir().join(format!("gng_e2e124_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let sub = base.join("repo");
        std::fs::create_dir_all(&sub).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(&sub)
                .output()
                .unwrap();
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(sub.join("lib.rs"), "fn target() {\n    let x = 1;\n}\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "add target"]);
        std::fs::write(sub.join("lib.rs"), "fn target() {\n    let x = 2;\n}\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "change target"]);

        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let store = crate::backend::Store::Cozo(cozo);
        let s = McpServer::new(store, base.clone());

        // The project root is NOT a git repo; the repo lives one level down.
        assert!(
            !base.join(".git").exists(),
            "project root must not be a git repo for this test"
        );

        // code_changelog: a project-root-relative path ("repo/lib.rs") must resolve
        // through the sub-dir repo and return real history, not "Not a git repository".
        let changelog = s
            .tool_changelog(&json!({ "name": "target", "file": "repo/lib.rs" }))
            .await
            .expect("changelog should succeed on a sub-directory clone");
        assert!(
            !changelog.contains("Not a git repository"),
            "changelog still errored: {changelog}"
        );
        assert!(
            changelog.contains("target"),
            "changelog missing history: {changelog}"
        );

        // code_diff_context: must run instead of hard-erroring.
        let diff = s
            .tool_diff_context(&json!({ "base": "HEAD~1", "include_callers": false }))
            .await
            .expect("diff_context should succeed on a sub-directory clone");
        assert!(
            !diff.contains("Not a git repository"),
            "diff_context still errored: {diff}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
