use super::*;
use serde_json::Value;

impl McpServer {
    pub(super) async fn tool_cycles(&self, arguments: &Value) -> Result<String, String> {
        let min_size = arguments
            .get("min_size")
            .and_then(|v| v.as_u64())
            .unwrap_or(2)
            .max(2) as usize;
        let max_cycles = arguments
            .get("max_cycles")
            .and_then(|v| v.as_u64())
            .unwrap_or(50) as usize;
        let path_filter = arguments
            .get("path")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let store = self.store.read().await;
        let raw_edges = store
            .get_cross_file_call_edges()
            .await
            .map_err(|e| e.to_string())?;
        drop(store);

        // Filter edges to the requested sub-path (keeps cross-package edges from
        // inflating monorepo cycle counts).
        let edges: Vec<(String, String)> = if let Some(ref p) = path_filter {
            raw_edges
                .into_iter()
                .filter(|(from, to)| from.contains(p.as_str()) || to.contains(p.as_str()))
                .collect()
        } else {
            raw_edges
        };

        if edges.is_empty() {
            return Ok(match path_filter {
                Some(p) => format!(
                    "No cross-file CALLS edges found under path '{}'. Try a broader path or omit `path` to scan the whole project.",
                    p
                ),
                None => "No cross-file CALLS edges found in the graph — no file-level cycles to report. (The project is indexed; this is normal when few calls cross file boundaries.)"
                    .to_string(),
            });
        }

        let mut sccs = Self::tarjan_scc(&edges);
        sccs.retain(|c| c.len() >= min_size);
        sccs.sort_by(|a, b| b.len().cmp(&a.len()));
        let total = sccs.len();
        sccs.truncate(max_cycles);

        if sccs.is_empty() {
            return Ok(format!(
                "No file-level cycles found (min_size={}). The cross-file CALLS graph has {} edges and is acyclic at this threshold.",
                min_size,
                edges.len()
            ));
        }

        let mut out = format!(
            "Found {} file-level dependency cycle{} (showing {} largest):\n",
            total,
            if total == 1 { "" } else { "s" },
            sccs.len()
        );
        for (i, mut scc) in sccs.into_iter().enumerate() {
            scc.sort();
            out.push_str(&format!("\n— Cycle {} ({} files):\n", i + 1, scc.len()));
            for f in &scc {
                out.push_str(&format!("  - {}\n", f));
            }
        }
        Ok(out)
    }

    /// Tarjan's SCC, iterative. Input: a list of (source_file, target_file)
    /// edges. Output: each SCC as a Vec<String>. Singleton SCCs (no self-loop)
    /// are omitted — callers filter further by size.

    pub(super) fn tarjan_scc(edges: &[(String, String)]) -> Vec<Vec<String>> {
        use std::collections::{HashMap, HashSet};

        // Build adjacency. Dedupe file-paths into integer IDs.
        let mut id_of: HashMap<String, usize> = HashMap::new();
        let mut name_of: Vec<String> = Vec::new();
        let mut intern = |s: &str| -> usize {
            if let Some(&i) = id_of.get(s) {
                return i;
            }
            let i = name_of.len();
            name_of.push(s.to_string());
            id_of.insert(s.to_string(), i);
            i
        };
        let edges_idx: Vec<(usize, usize)> =
            edges.iter().map(|(s, t)| (intern(s), intern(t))).collect();
        let n = name_of.len();
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (s, t) in edges_idx {
            adj[s].push(t);
        }

        // Iterative Tarjan (Esko Nuutila variant). Each DFS frame remembers
        // its iteration state so we can resume after recursion.
        let mut index: Vec<i64> = vec![-1; n];
        let mut lowlink: Vec<i64> = vec![-1; n];
        let mut on_stack: Vec<bool> = vec![false; n];
        let mut stack: Vec<usize> = Vec::new();
        let mut sccs: Vec<Vec<String>> = Vec::new();
        let mut next_index: i64 = 0;

        // Frame: (v, current adj iterator position, child_just_returned)
        struct Frame {
            v: usize,
            i: usize,
            returned_from: Option<usize>,
        }
        let mut work: Vec<Frame> = Vec::new();

        let mut visited: HashSet<usize> = HashSet::new();

        for start in 0..n {
            if visited.contains(&start) {
                continue;
            }
            work.push(Frame {
                v: start,
                i: 0,
                returned_from: None,
            });

            while let Some(top) = work.last_mut() {
                let v = top.v;

                if !visited.contains(&v) {
                    visited.insert(v);
                    index[v] = next_index;
                    lowlink[v] = next_index;
                    next_index += 1;
                    stack.push(v);
                    on_stack[v] = true;
                }

                // If we just returned from a child, propagate lowlink.
                if let Some(child) = top.returned_from.take() {
                    lowlink[v] = lowlink[v].min(lowlink[child]);
                }

                let neighbors = &adj[v];
                if top.i < neighbors.len() {
                    let w = neighbors[top.i];
                    top.i += 1;
                    if index[w] < 0 {
                        // recurse into w
                        work.push(Frame {
                            v: w,
                            i: 0,
                            returned_from: None,
                        });
                        continue;
                    } else if on_stack[w] {
                        lowlink[v] = lowlink[v].min(index[w]);
                    }
                    continue;
                }

                // All neighbors processed. If v is SCC root, pop.
                if lowlink[v] == index[v] {
                    let mut comp: Vec<String> = Vec::new();
                    while let Some(w) = stack.pop() {
                        on_stack[w] = false;
                        comp.push(name_of[w].clone());
                        if w == v {
                            break;
                        }
                    }
                    sccs.push(comp);
                }

                let finished_v = v;
                work.pop();
                if let Some(parent) = work.last_mut() {
                    parent.returned_from = Some(finished_v);
                }
            }
        }

        sccs
    }

    /// code_duplicates - find functions with identical (post-normalisation)
    /// bodies. Groups by hash; reports groups of size ≥ 2 sorted descending.

    pub(super) async fn tool_duplicates(&self, arguments: &Value) -> Result<String, String> {
        use std::collections::HashMap;
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let min_lines = arguments
            .get("min_lines")
            .and_then(|v| v.as_u64())
            .unwrap_or(4) as usize;
        let max_groups = arguments
            .get("max_groups")
            .and_then(|v| v.as_u64())
            .unwrap_or(30) as usize;

        let store = self.store.read().await;
        let fns = store.query_fn_nodes().await.map_err(|e| e.to_string())?;
        drop(store);

        // Hash each function body. Reading 2000+ files is fine because we
        // cache contents per file path within this call.
        let mut file_cache: HashMap<String, Vec<String>> = HashMap::new();
        let mut groups: HashMap<u64, Vec<(String, String, usize, usize, usize)>> = HashMap::new();

        for (_id, name, file_path, start_line, end_line) in &fns {
            let s = *start_line as usize;
            let e = *end_line as usize;
            if s == 0 || e == 0 || e < s {
                continue;
            }
            let line_count = e.saturating_sub(s) + 1;
            if line_count < min_lines {
                continue;
            }

            let lines = if let Some(c) = file_cache.get(file_path) {
                c.clone()
            } else {
                let resolved = if file_path.starts_with('/') {
                    PathBuf::from(file_path)
                } else {
                    self.project_root.join(file_path.trim_start_matches("./"))
                };
                let txt = match std::fs::read_to_string(&resolved) {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                let v: Vec<String> = txt.lines().map(|l| l.to_string()).collect();
                file_cache.insert(file_path.clone(), v.clone());
                v
            };

            if e > lines.len() {
                continue;
            }
            let body: String = lines[s.saturating_sub(1)..e].join("\n");
            let normalized = normalize_for_dup(&body);
            if normalized.split_whitespace().count() < 6 {
                // Too small after normalisation to be a meaningful duplicate.
                continue;
            }

            let mut hasher = DefaultHasher::new();
            normalized.hash(&mut hasher);
            let h = hasher.finish();
            groups
                .entry(h)
                .or_default()
                .push((name.clone(), file_path.clone(), s, e, line_count));
        }

        let mut nontrivial: Vec<Vec<(String, String, usize, usize, usize)>> =
            groups.into_values().filter(|g| g.len() >= 2).collect();
        nontrivial.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| b[0].4.cmp(&a[0].4)));
        let total = nontrivial.len();
        nontrivial.truncate(max_groups);

        if nontrivial.is_empty() {
            return Ok(format!(
                "No duplicate function bodies found (min_lines={}). Scanned {} functions.",
                min_lines,
                fns.len()
            ));
        }

        let mut out = format!(
            "Found {} duplicate group{} across {} functions (showing {} largest):\n",
            total,
            if total == 1 { "" } else { "s" },
            fns.len(),
            nontrivial.len()
        );
        for (i, group) in nontrivial.iter().enumerate() {
            let size = group.len();
            let lines = group[0].4;
            out.push_str(&format!(
                "\n— Group {} ({}× duplicates, ~{} lines each):\n",
                i + 1,
                size,
                lines
            ));
            for (n, f, sl, _el, _ln) in group {
                out.push_str(&format!("  - {} ({}:{})\n", n, f, sl));
            }
        }
        Ok(out)
    }

    /// code_breaking_changes - Diff function/class/struct signatures between
    /// a git ref and the working tree. Reports removed, signature-changed,
    /// and (optionally) added symbols per file.

    /// True when the CALLS graph has edges but not a single one crosses a file
    /// boundary — the signal that cross-file resolution is missing, so
    /// `code_dead` results are dominated by false positives and must be gated
    /// with a low-confidence warning. Empty/call-less graphs return false (the
    /// caller already short-circuits when there are no dead candidates).
    fn dead_code_low_confidence(
        edges: &[(String, String, String, i64)],
        id_to_file: &HashMap<&str, &str>,
    ) -> bool {
        let mut total = 0usize;
        let mut cross = 0usize;
        for (from, to, relation, _) in edges {
            if relation == "CALLS" {
                total += 1;
                if let (Some(ff), Some(tf)) =
                    (id_to_file.get(from.as_str()), id_to_file.get(to.as_str()))
                    && ff != tf
                {
                    cross += 1;
                }
            }
        }
        total > 0 && cross == 0
    }

    pub(super) async fn tool_dead(&self, arguments: &Value) -> Result<String, String> {
        let include_exports = arguments
            .get("include_exports")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let path_filter = arguments.get("path").and_then(|v| v.as_str());
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(50);

        let store = self.store.read().await;

        // Query for nodes with no incoming CALLS edges
        // Exclude FILE nodes as they're not callable
        let _query = if include_exports {
            "MATCH (n) WHERE NOT (n)<-[:CALLS]-() AND NOT n:FILE RETURN n.name, n.file_path, labels(n), n.start_line"
        } else {
            // Exclude likely exports (functions starting with uppercase, or in index files)
            "MATCH (n) WHERE NOT (n)<-[:CALLS]-() AND NOT n:FILE AND NOT n.name STARTS WITH 'export' RETURN n.name, n.file_path, labels(n), n.start_line"
        };

        let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;
        let edges = store.query_all_edges().await.map_err(|e| e.to_string())?;

        // Build a set of nodes that have incoming CALLS.
        let mut has_callers: HashSet<String> = HashSet::new();
        for (_from, to, relation, _) in &edges {
            if relation == "CALLS" {
                has_callers.insert(to.clone());
            }
        }

        // Confidence gate: dead-code detection assumes the CALLS graph is
        // complete. If the graph has calls but NONE cross a file boundary, every
        // function used only from another file is falsely flagged dead — which
        // happens when cross-file resolution hasn't run or multiple repos share
        // one project root (GANGLIA_TEST_REPORT §5e). Warn rather than mislead.
        let id_to_file: HashMap<&str, &str> = nodes
            .iter()
            .map(|(id, _, _, fp, _, _)| (id.as_str(), fp.as_str()))
            .collect();
        let low_confidence = Self::dead_code_low_confidence(&edges, &id_to_file);

        // Find nodes with no callers (potentially dead)
        let mut dead_candidates: Vec<(String, String, String, i64)> = Vec::new();

        for (id, name, label, file_path, start_line, _end_line) in &nodes {
            // Skip FILE and IMPORT nodes (imports are never "called")
            if label == "FILE" || label == "IMPORT" {
                continue;
            }

            // Skip if it has callers
            if has_callers.contains(id) {
                continue;
            }

            // Apply path filter
            if let Some(filter) = path_filter
                && !file_path.contains(filter)
            {
                continue;
            }

            // Skip likely exports unless include_exports is true
            if !include_exports {
                // Skip if name starts with uppercase (likely exported class/component)
                if name
                    .chars()
                    .next()
                    .map(|c| c.is_uppercase())
                    .unwrap_or(false)
                {
                    continue;
                }
                // Skip main, test, init functions
                if name == "main"
                    || name == "init"
                    || name.starts_with("test_")
                    || name.starts_with("Test")
                {
                    continue;
                }
            }

            dead_candidates.push((name.clone(), file_path.clone(), label.clone(), *start_line));
        }

        if dead_candidates.is_empty() {
            return Ok(
                "No potentially dead code found. All functions have callers or are exports."
                    .to_string(),
            );
        }

        let total_found = dead_candidates.len();

        // Stable order so successive calls return the same head: sort by file
        // then line. Then cap at `limit` so a 17K-node project doesn't return
        // 31KB / 8480 items by default.
        dead_candidates.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.3.cmp(&b.3))
                .then_with(|| a.0.cmp(&b.0))
        });
        let truncated = dead_candidates.len() > limit;
        if truncated {
            dead_candidates.truncate(limit);
        }

        // Framework-callback patterns: functions decorated/used by a framework
        // are not dead even if nothing in the project's own call graph calls them.
        let framework_patterns: &[&str] = &[
            // Python web/cli/task frameworks
            "@app.route",
            "@router.get",
            "@router.post",
            "@router.put",
            "@router.delete",
            "@router.patch",
            "@cli.command",
            "@click.command",
            "@pytest.fixture",
            "@celery.task",
            "@property",
            "command=self.",
            // Python tkinter / generic bind patterns
            "bind(",
            ".bind(",
            // JS/TS web frameworks
            "app.get(",
            "app.post(",
            "app.put(",
            "app.delete(",
            "app.patch(",
            "router.use(",
            "router.get(",
            "router.post(",
            "router.put(",
            "router.delete(",
            // JS/TS module exports (entry points)
            "export default",
        ];

        // Second pass: separate framework callbacks from genuinely dead candidates.
        let mut truly_dead: Vec<(String, String, String, i64)> = Vec::new();
        let mut framework_callbacks: Vec<(String, String, String, i64)> = Vec::new();

        for (name, file, label, line) in dead_candidates {
            let full_path = if file.starts_with('/') {
                std::path::PathBuf::from(&file)
            } else {
                self.project_root.join(&file)
            };
            let is_framework = std::fs::read_to_string(&full_path)
                .map(|src| framework_patterns.iter().any(|p| src.contains(p)))
                .unwrap_or(false);

            if is_framework {
                framework_callbacks.push((name, file, label, line));
            } else {
                truly_dead.push((name, file, label, line));
            }
        }

        let dead_count = truly_dead.len();

        let mut output = String::new();
        if low_confidence {
            output.push_str(
                "> **Low confidence** — the call graph has 0 cross-file edges, so every \
                 function used only from another file is falsely listed below. Cross-file \
                 resolution likely hasn't completed, or multiple repos share one project \
                 root. Verify `Cross-file call resolution: N edges created` (N > 0) in the \
                 daemon log and index one repo per project root before trusting these \
                 results.\n\n",
            );
        }
        output.push_str(&format!(
            "## Potentially Dead Code ({} of {} items{})\n\n",
            dead_count,
            total_found,
            if truncated {
                ", truncated — pass `limit` to see more"
            } else {
                ""
            },
        ));
        output.push_str("Functions with no callers (may be entry points or unused):\n\n");

        // Group truly dead by file
        let mut by_file: Vec<(String, Vec<(String, String, i64)>)> = Vec::new();
        for (name, file, label, line) in truly_dead {
            if let Some(last) = by_file.last_mut()
                && last.0 == file
            {
                last.1.push((name, label, line));
                continue;
            }
            by_file.push((file, vec![(name, label, line)]));
        }

        if by_file.is_empty() {
            output.push_str("None found.\n");
        } else {
            for (file, items) in &by_file {
                output.push_str(&format!("**{}**\n", file));
                for (name, label, line) in items {
                    output.push_str(&format!("  • {} `{}` (line {})\n", label, name, line));
                }
                output.push('\n');
            }
        }

        // Framework callbacks section — shown separately, not counted as dead
        if !framework_callbacks.is_empty() {
            output.push_str(&format!(
                "\n---\n## Framework Callbacks — not counted as dead ({} items)\n",
                framework_callbacks.len()
            ));
            output.push_str("These have no in-project callers but match framework decorator/registration patterns.\n\n");

            let mut fb_by_file: Vec<(String, Vec<(String, String, i64)>)> = Vec::new();
            for (name, file, label, line) in framework_callbacks {
                if let Some(last) = fb_by_file.last_mut()
                    && last.0 == file
                {
                    last.1.push((name, label, line));
                    continue;
                }
                fb_by_file.push((file, vec![(name, label, line)]));
            }
            for (file, items) in &fb_by_file {
                output.push_str(&format!("**{}**\n", file));
                for (name, label, line) in items {
                    output.push_str(&format!(
                        "  • {} `{}` (line {}) [framework callback — may not be dead]\n",
                        label, name, line
                    ));
                }
                output.push('\n');
            }
        }

        output.push_str("\n**Tip:** Use `code_callers(name)` to verify no external callers exist.");

        Ok(output)
    }

    /// code_test_for - Find tests for a specific function

    pub(super) async fn tool_test_for(&self, arguments: &Value) -> Result<String, String> {
        let name = arguments
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' argument")?;
        let include_code = arguments
            .get("include_code")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Search for function name in test files
        let test_patterns = vec![
            "*.spec.ts",
            "*.spec.tsx",
            "*.spec.js",
            "*.spec.jsx",
            "*.test.ts",
            "*.test.tsx",
            "*.test.js",
            "*.test.jsx",
            "*_test.go",
            "*_test.py",
            "test_*.py",
            "*.spec.rs",
            "*_spec.rb",
            "*_test.rb",
        ];

        let mut all_matches: Vec<(String, u32, String)> = Vec::new();

        for pattern in &test_patterns {
            let result = std::process::Command::new("rg")
                .args([
                    "-n", // line numbers
                    "-l", // files only first
                    name, "--glob", pattern, ".",
                ])
                .current_dir(&self.project_root)
                .output();

            if let Ok(output) = result {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let files: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();

                // Now get actual matches with context
                for file in files {
                    let match_result = std::process::Command::new("rg")
                        .args(["-n", if include_code { "-C2" } else { "-C0" }, name, file])
                        .current_dir(&self.project_root)
                        .output();

                    if let Ok(match_output) = match_result {
                        let stdout = String::from_utf8_lossy(&match_output.stdout);
                        for line in stdout.lines() {
                            if let Some((num_str, content)) = line.split_once(':')
                                && let Ok(num) = num_str.parse::<u32>()
                            {
                                all_matches.push((file.to_string(), num, content.to_string()));
                            }
                        }
                    }
                }
            }
        }

        if all_matches.is_empty() {
            let mut output = format!("No tests found for `{}`.\n\n", name);
            output.push_str(
                "Searched patterns: *.spec.ts, *.test.ts, *_test.go, *_test.py, etc.\n\n",
            );
            output.push_str("**Tip:** This function may need tests!");
            return Ok(output);
        }

        let mut output = format!("## Tests for `{}`\n\n", name);

        // Group by file
        let mut by_file: HashMap<String, Vec<(u32, String)>> = HashMap::new();
        for (file, line, content) in all_matches {
            by_file.entry(file).or_default().push((line, content));
        }

        for (file, matches) in by_file.iter() {
            output.push_str(&format!("**{}**\n", file));
            for (line, content) in matches {
                if include_code {
                    output.push_str(&format!("  {}:{} {}\n", file, line, content.trim()));
                } else {
                    output.push_str(&format!("  • Line {}\n", line));
                }
            }
            output.push('\n');
        }

        Ok(output)
    }

    /// `code_test_coverage` — real coverage over the call graph: which test
    /// functions transitively CALL a symbol (not name-matching). With no symbol,
    /// a repo-wide reachability summary + the riskiest untested functions.
    pub(super) async fn tool_test_coverage(&self, args: &Value) -> Result<String, String> {
        let (nodes, edges) = {
            let store = self.store.read().await;
            let n = store
                .query_all_nodes()
                .await
                .map_err(|e| format!("query_all_nodes failed: {}", e))?;
            let e = store
                .query_all_edges()
                .await
                .map_err(|e| format!("query_all_edges failed: {}", e))?;
            let nodes: Vec<(String, String, String, String)> = n
                .into_iter()
                .map(|(id, name, kind, file, _, _)| (id, name, kind, file))
                .collect();
            let edges: Vec<(String, String, String)> =
                e.into_iter().map(|(s, t, r, _)| (s, t, r)).collect();
            (nodes, edges)
        };

        if let Some(name) = args
            .get("name")
            .or_else(|| args.get("symbol"))
            .and_then(|v| v.as_str())
        {
            let tests = crate::test_coverage::covering_tests(name, &nodes, &edges, 6);
            if tests.is_empty() {
                return Ok(format!(
                    "`{}` is NOT reached by any test (coverage gap — no test function transitively calls it).",
                    name
                ));
            }
            let mut out = format!("`{}` is covered by {} test(s):\n", name, tests.len());
            for (t, f) in &tests {
                out.push_str(&format!("  {} ({})\n", t, f));
            }
            return Ok(out);
        }

        let (covered, total, uncovered) = crate::test_coverage::coverage_gaps(&nodes, &edges, 6);
        let pct = if total > 0 { covered * 100 / total } else { 0 };
        let mut out = format!(
            "Test coverage (call-graph reachability): {}/{} functions reached by a test ({}%).\n",
            covered, total, pct
        );
        if !uncovered.is_empty() {
            out.push_str(&format!(
                "\nRiskiest untested functions (by caller count, {} uncovered):\n",
                uncovered.len()
            ));
            for (name, callers) in uncovered.iter().take(20) {
                out.push_str(&format!("  {:>3} callers  {}\n", callers, name));
            }
        }
        Ok(out)
    }

    /// code_changelog - Function-level git history

    pub(super) async fn tool_annotate(&self, arguments: &Value) -> Result<String, String> {
        let name = arguments
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' argument")?;
        let note = arguments.get("note").and_then(|v| v.as_str());
        let delete = arguments
            .get("delete")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Annotations live in .gng/annotations.json (new) — fall back to the
        // legacy .code-graph/annotations.json for read so existing projects
        // keep their notes; writes always go to the new location.
        let new_path = self.project_root.join(".gng").join("annotations.json");
        let legacy_path = self
            .project_root
            .join(".code-graph")
            .join("annotations.json");
        let annotations_path = if new_path.exists() || !legacy_path.exists() {
            new_path
        } else {
            legacy_path
        };

        // Ensure directory exists
        if let Some(parent) = annotations_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        // Load existing annotations
        let mut annotations: HashMap<String, String> = if annotations_path.exists() {
            let content = std::fs::read_to_string(&annotations_path)
                .map_err(|e| format!("Failed to read annotations: {}", e))?;
            serde_json::from_str(&content).unwrap_or_default()
        } else {
            HashMap::new()
        };

        if delete {
            // Delete annotation
            if annotations.remove(name).is_some() {
                let content = serde_json::to_string_pretty(&annotations)
                    .map_err(|e| format!("Failed to serialize: {}", e))?;
                std::fs::write(&annotations_path, content)
                    .map_err(|e| format!("Failed to write: {}", e))?;
                return Ok(format!("Annotation for `{}` deleted.", name));
            } else {
                return Ok(format!("No annotation found for `{}`.", name));
            }
        }

        if let Some(note_text) = note {
            // Add/update annotation
            annotations.insert(name.to_string(), note_text.to_string());
            let content = serde_json::to_string_pretty(&annotations)
                .map_err(|e| format!("Failed to serialize: {}", e))?;
            std::fs::write(&annotations_path, content)
                .map_err(|e| format!("Failed to write: {}", e))?;

            Ok(format!("Annotation saved for `{}`:\n> {}", name, note_text))
        } else {
            // Read annotation
            match annotations.get(name) {
                Some(existing) => Ok(format!("## Annotation: `{}`\n\n{}", name, existing)),
                None => {
                    let mut output = format!("No annotation for `{}`.\n\n", name);
                    if !annotations.is_empty() {
                        output.push_str("**Existing annotations:**\n");
                        for (key, _) in annotations.iter().take(10) {
                            output.push_str(&format!("  • {}\n", key));
                        }
                    }
                    Ok(output)
                }
            }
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

    // ── tool_cycles ───────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_cycles_empty_graph_returns_ok() {
        let s = make_server();
        let out = s.tool_cycles(&json!({})).await.unwrap();
        assert!(!out.is_empty());
    }

    // Audit issue 03: an indexed graph with zero cross-file CALLS edges must
    // not be reported as "index the project first" — that message falsely
    // claims the project is unindexed.
    #[tokio::test]
    async fn tool_cycles_empty_graph_does_not_claim_unindexed() {
        let s = make_server();
        let out = s.tool_cycles(&json!({})).await.unwrap();
        assert!(
            !out.contains("index the project first"),
            "empty cycle result must not claim the project is unindexed: {out}"
        );
        assert!(
            out.contains("no file-level cycles"),
            "empty cycle result should say there are no cycles: {out}"
        );
    }

    // ── tool_duplicates ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_duplicates_empty_graph_returns_ok() {
        let s = make_server();
        let out = s.tool_duplicates(&json!({})).await.unwrap();
        assert!(!out.is_empty());
    }

    // ── tool_dead ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_dead_empty_graph_returns_ok() {
        let s = make_server();
        let out = s.tool_dead(&json!({})).await.unwrap();
        assert!(!out.is_empty());
    }

    // Confidence gate (GANGLIA_TEST_REPORT §5e): when the CALLS graph has no
    // cross-file edges, dead-code results are unreliable and must be flagged.
    #[test]
    fn dead_code_low_confidence_detects_missing_cross_file_edges() {
        use std::collections::HashMap;
        let id_to_file: HashMap<&str, &str> = [("a", "f1.rs"), ("b", "f1.rs"), ("c", "f2.rs")]
            .into_iter()
            .collect();
        let e = |f: &str, t: &str| (f.to_string(), t.to_string(), "CALLS".to_string(), 0i64);

        // Only same-file calls → low confidence (b→a both in f1.rs).
        let same_file = vec![e("b", "a")];
        assert!(McpServer::dead_code_low_confidence(&same_file, &id_to_file));

        // A cross-file call exists (c in f2 → a in f1) → confident.
        let cross = vec![e("b", "a"), e("c", "a")];
        assert!(!McpServer::dead_code_low_confidence(&cross, &id_to_file));

        // No calls at all → not "low confidence" (caller handles empty case).
        assert!(!McpServer::dead_code_low_confidence(&[], &id_to_file));

        // Non-CALLS edges don't count as coverage.
        let imports = vec![("c".into(), "a".into(), "IMPORTS".to_string(), 0)];
        assert!(!McpServer::dead_code_low_confidence(&imports, &id_to_file));
    }

    // ── tool_test_for ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_test_for_missing_name_errors() {
        let s = make_server();
        let err = s.tool_test_for(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    // ── tool_annotate ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_annotate_missing_name_errors() {
        let s = make_server();
        let err = s.tool_annotate(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    #[tokio::test]
    async fn tool_annotate_read_unknown_symbol_returns_ok() {
        let s = make_server();
        let out = s
            .tool_annotate(&json!({"name": "zzz_no_such_fn_xyz"}))
            .await
            .unwrap();
        assert!(out.contains("No annotation"), "{}", out);
    }

    fn scc(edges: &[(&str, &str)]) -> Vec<Vec<String>> {
        let owned: Vec<(String, String)> = edges
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        let mut result = McpServer::tarjan_scc(&owned);
        // Sort each component and the list of components for deterministic comparison
        for comp in &mut result {
            comp.sort();
        }
        result.sort();
        result
    }

    #[test]
    fn empty_graph_returns_no_sccs() {
        assert!(scc(&[]).is_empty());
    }

    #[test]
    fn single_node_no_self_loop_is_trivial_scc() {
        let result = scc(&[("a", "b")]);
        // Two nodes, no cycle — each is its own SCC (size 1, not reported as cycle)
        assert_eq!(result.len(), 2);
        for comp in &result {
            assert_eq!(comp.len(), 1);
        }
    }

    #[test]
    fn simple_cycle_a_b_a() {
        let result = scc(&[("a", "b"), ("b", "a")]);
        // One SCC containing both a and b
        assert_eq!(result.len(), 1);
        let mut comp = result[0].clone();
        comp.sort();
        assert_eq!(comp, vec!["a", "b"]);
    }

    #[test]
    fn self_loop_is_a_cycle() {
        let result = scc(&[("a", "a")]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], vec!["a"]);
    }

    #[test]
    fn three_node_cycle() {
        let result = scc(&[("a", "b"), ("b", "c"), ("c", "a")]);
        assert_eq!(result.len(), 1);
        let mut comp = result[0].clone();
        comp.sort();
        assert_eq!(comp, vec!["a", "b", "c"]);
    }

    #[test]
    fn two_separate_cycles() {
        // Cycle 1: a→b→a, Cycle 2: c→d→c, no edge between them
        let result = scc(&[("a", "b"), ("b", "a"), ("c", "d"), ("d", "c")]);
        assert_eq!(result.len(), 2);
        for comp in &result {
            assert_eq!(comp.len(), 2);
        }
    }

    #[test]
    fn dag_has_no_multi_node_sccs() {
        // Pure DAG: a→b→c→d, no back-edges
        let result = scc(&[("a", "b"), ("b", "c"), ("c", "d")]);
        // Every SCC is size 1
        assert!(result.iter().all(|c| c.len() == 1));
        assert_eq!(result.len(), 4);
    }

    #[test]
    fn complex_graph_two_sccs_plus_dag_tail() {
        // Cycle: a→b→a, plus tail: c→a (c not in cycle)
        let result = scc(&[("a", "b"), ("b", "a"), ("c", "a")]);
        let cycle_scc: Vec<_> = result.iter().filter(|c| c.len() > 1).collect();
        assert_eq!(cycle_scc.len(), 1);
        let mut comp = cycle_scc[0].clone();
        comp.sort();
        assert_eq!(comp, vec!["a", "b"]);
    }

    #[test]
    fn duplicate_edges_dont_create_extra_sccs() {
        // Same edge listed twice — should still be one cycle SCC
        let result = scc(&[("a", "b"), ("b", "a"), ("a", "b")]);
        let cycle_sccs: Vec<_> = result.iter().filter(|c| c.len() > 1).collect();
        assert_eq!(cycle_sccs.len(), 1);
    }

    #[test]
    fn large_cycle_all_nodes_in_one_scc() {
        // 10-node ring: 0→1→2→...→9→0
        let edges: Vec<(&str, &str)> = vec![];
        let nodes: Vec<String> = (0..10).map(|i| i.to_string()).collect();
        let owned: Vec<(String, String)> = (0..10)
            .map(|i| (nodes[i].clone(), nodes[(i + 1) % 10].clone()))
            .collect();
        let result = McpServer::tarjan_scc(&owned);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].len(), 10);
        let _ = edges; // suppress unused warning
    }

    #[test]
    fn node_names_are_preserved_correctly() {
        let result = scc(&[("src/foo.rs", "src/bar.rs"), ("src/bar.rs", "src/foo.rs")]);
        assert_eq!(result.len(), 1);
        let mut comp = result[0].clone();
        comp.sort();
        assert_eq!(comp, vec!["src/bar.rs", "src/foo.rs"]);
    }
}
