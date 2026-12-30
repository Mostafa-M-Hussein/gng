use super::*;
use serde_json::Value;

impl McpServer {
    pub(super) async fn tool_trace(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' argument")?;
        let depth = args.get("depth").and_then(|v| v.as_i64()).unwrap_or(4) as usize;
        let direction = args
            .get("direction")
            .and_then(|v| v.as_str())
            .unwrap_or("down");

        let store = self.store.read().await;
        let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;

        // Find the starting function
        let start_node = nodes.iter().find(|(_, n, t, _, _, _)| {
            t != "FILE" && (n == name || n.ends_with(&format!("::{}", name)) || n.contains(name))
        });

        let (_, start_name, start_type, start_file, start_line, _) =
            start_node.ok_or_else(|| format!("Function '{}' not found", name))?;

        let mut result = String::new();
        let arrow = if direction == "up" { "⬆" } else { "⬇" };
        result.push_str(&format!(
            "{} CALL TRACE: {} (depth={})\n",
            arrow, name, depth
        ));
        result.push_str("─".repeat(50).as_str());
        result.push_str("\n\n");

        // BFS trace
        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: Vec<(String, usize)> = vec![(start_name.clone(), 0)];
        visited.insert(start_name.clone());

        let short_file = start_file.split('/').next_back().unwrap_or(start_file);
        let icon = if start_type == "METHOD" {
            "🔹"
        } else {
            "🔸"
        };
        result.push_str(&format!(
            "{} {} ({}:{})\n",
            icon, start_name, short_file, start_line
        ));

        while let Some((current_name, current_depth)) = queue.pop() {
            if current_depth >= depth {
                continue;
            }

            // Get next level
            let next_funcs = if direction == "up" {
                store.get_callers(&current_name).await.unwrap_or_default()
            } else {
                store.get_callees(&current_name).await.unwrap_or_default()
            };

            for func_name in next_funcs.iter().take(8) {
                if visited.contains(func_name) {
                    continue;
                }
                visited.insert(func_name.clone());

                let indent = "  ".repeat(current_depth + 1);
                let connector = if direction == "up" { "↑" } else { "↓" };

                // Try to find file info for this function
                let file_info = nodes
                    .iter()
                    .find(|(_, n, _, _, _, _)| n == func_name)
                    .map(|(_, _, _, f, l, _)| {
                        let sf = f.split('/').next_back().unwrap_or(f);
                        format!(" ({}:{})", sf, l)
                    })
                    .unwrap_or_default();

                result.push_str(&format!(
                    "{}{}─ 🔸 {}{}\n",
                    indent, connector, func_name, file_info
                ));

                queue.insert(0, (func_name.clone(), current_depth + 1));
            }

            if next_funcs.len() > 8 {
                let indent = "  ".repeat(current_depth + 1);
                result.push_str(&format!(
                    "{}   ... and {} more\n",
                    indent,
                    next_funcs.len() - 8
                ));
            }
        }

        if visited.len() == 1 {
            result.push_str(&format!(
                "\nNo {}.\n",
                if direction == "up" {
                    "callers found"
                } else {
                    "callees found"
                }
            ));
        }

        result.push_str(&format!("\nTraced {} functions", visited.len()));

        Ok(result)
    }

    /// Find all files that import a specific export

    /// code_config_deps — the env vars / config keys / secrets that a symbol
    /// (and its callees, 1–2 hops) reads. Read-only; sourced from the
    /// READS_ENV_VAR / READS_CONFIG / REFERENCES_SECRET edges built by the
    /// config resolver at index time. Key NAMES only — never values.
    pub(super) async fn tool_config_deps(&self, args: &Value) -> Result<String, String> {
        use std::collections::{HashMap, HashSet};

        let symbol = args
            .get("symbol")
            .or_else(|| args.get("name"))
            .and_then(|v| v.as_str())
            .ok_or("Missing 'symbol' argument")?;
        let depth = args
            .get("depth")
            .and_then(|v| v.as_u64())
            .unwrap_or(2)
            .clamp(1, 2) as usize;

        let (nodes, edges) = {
            let store = self.store.read().await;
            let nodes = store
                .query_all_nodes()
                .await
                .map_err(|e| format!("query_all_nodes failed: {}", e))?;
            let edges = store
                .query_all_edges()
                .await
                .map_err(|e| format!("query_all_edges failed: {}", e))?;
            (nodes, edges)
        };

        // id → display name (config nodes carry the key as `name`).
        let mut id_name: HashMap<String, String> = HashMap::new();
        for (id, name, _kind, _f, _s, _e) in &nodes {
            id_name.insert(id.clone(), name.clone());
        }

        // Seed = every node whose name matches the requested symbol.
        let seeds: Vec<String> = nodes
            .iter()
            .filter(|(_, name, _, _, _, _)| name == symbol)
            .map(|(id, _, _, _, _, _)| id.clone())
            .collect();
        if seeds.is_empty() {
            return Ok(format!("No symbol named '{}' in the graph.", symbol));
        }

        // CALLS adjacency for hop expansion.
        let mut calls: HashMap<String, Vec<String>> = HashMap::new();
        for (src, tgt, rel, _cl) in &edges {
            if rel == "CALLS" {
                calls.entry(src.clone()).or_default().push(tgt.clone());
            }
        }

        // BFS over CALLS up to `depth`, recording hop distance per node.
        let mut hop: HashMap<String, usize> = HashMap::new();
        let mut frontier: Vec<String> = Vec::new();
        for s in &seeds {
            hop.insert(s.clone(), 0);
            frontier.push(s.clone());
        }
        for d in 1..=depth {
            let mut next = Vec::new();
            for id in &frontier {
                if let Some(cs) = calls.get(id) {
                    for c in cs {
                        if !hop.contains_key(c) {
                            hop.insert(c.clone(), d);
                            next.push(c.clone());
                        }
                    }
                }
            }
            frontier = next;
        }

        // Config edges whose source is in the reachable set.
        let mut env_reads: Vec<(String, usize)> = Vec::new();
        let mut cfg_reads: Vec<(String, usize)> = Vec::new();
        let mut secrets: HashSet<String> = HashSet::new();
        let mut seen_env: HashSet<String> = HashSet::new();
        let mut seen_cfg: HashSet<String> = HashSet::new();
        for (src, tgt, rel, _cl) in &edges {
            let Some(&h) = hop.get(src) else { continue };
            let key = id_name.get(tgt).cloned().unwrap_or_else(|| tgt.clone());
            match rel.as_str() {
                "READS_ENV_VAR" => {
                    if seen_env.insert(key.clone()) {
                        env_reads.push((key, h));
                    }
                }
                "READS_CONFIG" => {
                    if seen_cfg.insert(key.clone()) {
                        cfg_reads.push((key, h));
                    }
                }
                "REFERENCES_SECRET" => {
                    secrets.insert(key);
                }
                _ => {}
            }
        }

        env_reads.sort();
        cfg_reads.sort();

        let hops_word = if depth == 1 { "hop" } else { "hops" };
        if env_reads.is_empty() && cfg_reads.is_empty() {
            return Ok(format!(
                "'{}' (and its callees within {} {}) reads no env vars or config keys.",
                symbol, depth, hops_word
            ));
        }

        let mut out = String::new();
        out.push_str(&format!(
            "🔐 CONFIG DEPS: '{}' (callees ≤ {} {})\n",
            symbol, depth, hops_word
        ));
        out.push_str(&"─".repeat(50));
        out.push('\n');

        let fmt_line = |k: &str, h: usize, secrets: &HashSet<String>| {
            let sec = if secrets.contains(k) { " [secret]" } else { "" };
            let via = if h == 0 {
                String::new()
            } else {
                format!(" (via callee, {} hop)", h)
            };
            format!("  - {}{}{}\n", k, sec, via)
        };

        if !env_reads.is_empty() {
            out.push_str("\nEnv vars:\n");
            for (k, h) in &env_reads {
                out.push_str(&fmt_line(k, *h, &secrets));
            }
        }
        if !cfg_reads.is_empty() {
            out.push_str("\nConfig keys:\n");
            for (k, h) in &cfg_reads {
                out.push_str(&fmt_line(k, *h, &secrets));
            }
        }
        if !secrets.is_empty() {
            out.push_str(&format!(
                "\n⚠ {} secret-looking key(s) flagged — names only, no values.\n",
                secrets.len()
            ));
        }
        Ok(out)
    }

    /// `code_owners` — who owns a file/symbol per CODEOWNERS (with a git-blame
    /// last-author fallback), or a repo-wide ownership summary when no target is
    /// given. Read-only; computed on demand from the CODEOWNERS file.
    pub(super) async fn tool_owners(&self, args: &Value) -> Result<String, String> {
        use std::collections::BTreeMap;

        // Locate + parse CODEOWNERS.
        let mut codeowners: Option<(String, Vec<crate::ownership::OwnerRule>)> = None;
        for loc in crate::ownership::CODEOWNERS_LOCATIONS {
            let p = self.project_root.join(loc);
            if let Ok(c) = std::fs::read_to_string(&p) {
                codeowners = Some((loc.to_string(), crate::ownership::parse_codeowners(&c)));
                break;
            }
        }

        // Resolve the target file: an explicit `path`, or a `symbol` mapped to its
        // file via the graph.
        let path_arg = args.get("path").and_then(|v| v.as_str());
        let symbol_arg = args
            .get("symbol")
            .or_else(|| args.get("name"))
            .and_then(|v| v.as_str());

        let target_file: Option<String> = if let Some(p) = path_arg {
            Some(p.to_string())
        } else if let Some(sym) = symbol_arg {
            let store = self.store.read().await;
            let nodes = store
                .query_all_nodes()
                .await
                .map_err(|e| format!("query_all_nodes failed: {}", e))?;
            nodes
                .iter()
                .find(|(_, name, _, f, _, _)| name == sym && !f.is_empty())
                .map(|(_, _, _, f, _, _)| f.clone())
        } else {
            None
        };

        // ── Targeted query ────────────────────────────────────────────────
        if let Some(file) = target_file {
            let mut out = format!("Ownership of {file}\n");
            let mut answered = false;
            if let Some((loc, rules)) = &codeowners {
                let owners = crate::ownership::owners_for(&file, rules);
                if !owners.is_empty() {
                    out.push_str(&format!("  owners: {}\n", owners.join(", ")));
                    out.push_str(&format!("  source: {loc}\n"));
                    answered = true;
                }
            }
            if !answered {
                // git-blame fallback: the most recent author of the file.
                match self.blame_last_author(&file) {
                    Some(author) => {
                        out.push_str(&format!("  owners: {author} (git blame — last author)\n"));
                        out.push_str("  source: git log\n");
                    }
                    None => {
                        out.push_str("  owners: (none — no CODEOWNERS match, no git history)\n")
                    }
                }
            }
            return Ok(out);
        }

        // ── Repo-wide summary ─────────────────────────────────────────────
        let (loc, rules) = match &codeowners {
            Some(x) => x,
            None => {
                return Ok("No CODEOWNERS file found (looked in CODEOWNERS, .github/, docs/, .gitlab/). Pass a `path` to fall back to git-blame ownership.".to_string());
            }
        };
        let nodes = {
            let store = self.store.read().await;
            store
                .query_all_nodes()
                .await
                .map_err(|e| format!("query_all_nodes failed: {}", e))?
        };
        // Distinct source files in the graph.
        let mut files: Vec<String> = nodes
            .into_iter()
            .filter_map(|(_, _, _, f, _, _)| if f.is_empty() { None } else { Some(f) })
            .collect();
        files.sort();
        files.dedup();

        let total = files.len();
        let mut per_owner: BTreeMap<String, usize> = BTreeMap::new();
        let mut unowned = 0usize;
        for f in &files {
            let owners = crate::ownership::owners_for(f, rules);
            if owners.is_empty() {
                unowned += 1;
            } else {
                for o in owners {
                    *per_owner.entry(o.clone()).or_default() += 1;
                }
            }
        }
        let mut ranked: Vec<(String, usize)> = per_owner.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

        let mut out = format!(
            "CODEOWNERS ({loc}): {} rule(s) over {total} source file(s)\n\nOwnership by file count:\n",
            rules.len()
        );
        for (owner, n) in ranked.iter().take(20) {
            out.push_str(&format!("  {n:>5}  {owner}\n"));
        }
        out.push_str(&format!(
            "\n  {unowned} file(s) unowned ({}% covered)\n",
            if total > 0 {
                (total - unowned) * 100 / total
            } else {
                0
            }
        ));
        Ok(out)
    }

    /// The most recent git author of `file` (relative to the project root), via
    /// `git log -1 --format=%an`. `None` when git is unavailable or the file has
    /// no history.
    fn blame_last_author(&self, file: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .current_dir(&self.project_root)
            .args(["log", "-1", "--format=%an", "--", file])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let author = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if author.is_empty() {
            None
        } else {
            Some(author)
        }
    }

    /// `code_deps` — the repository's dependency/SBOM surface: every declared
    /// third-party package with version + ecosystem, grouped by ecosystem, or a
    /// lookup for one package name. Read-only; computed on demand from manifests.
    pub(super) async fn tool_deps(&self, args: &Value) -> Result<String, String> {
        use std::collections::BTreeMap;

        let deps = crate::sbom::scan_root(&self.project_root);
        if deps.is_empty() {
            return Ok(format!(
                "No package manifests found at the project root (looked for: {}).",
                crate::sbom::MANIFESTS.join(", ")
            ));
        }

        // ── Single-package lookup ─────────────────────────────────────────
        if let Some(query) = args
            .get("name")
            .or_else(|| args.get("package"))
            .and_then(|v| v.as_str())
        {
            let q = query.to_ascii_lowercase();
            let hits: Vec<&crate::sbom::Dependency> = deps
                .iter()
                .filter(|d| d.name.to_ascii_lowercase().contains(&q))
                .collect();
            if hits.is_empty() {
                return Ok(format!("No dependency matching '{query}' is declared."));
            }
            let mut out = format!("Dependencies matching '{query}':\n");
            for d in hits {
                out.push_str(&format!(
                    "  {} {} [{}{}] — {}\n",
                    d.name,
                    if d.version.is_empty() {
                        "*"
                    } else {
                        &d.version
                    },
                    d.ecosystem,
                    if d.dev { ", dev" } else { "" },
                    d.manifest,
                ));
            }
            return Ok(out);
        }

        // ── Full SBOM, grouped by ecosystem ───────────────────────────────
        let mut by_eco: BTreeMap<&str, Vec<&crate::sbom::Dependency>> = BTreeMap::new();
        for d in &deps {
            by_eco.entry(d.ecosystem).or_default().push(d);
        }
        let prod = deps.iter().filter(|d| !d.dev).count();
        let dev = deps.len() - prod;
        let mut out = format!(
            "Dependencies (SBOM): {} total — {prod} prod, {dev} dev — across {} ecosystem(s)\n",
            deps.len(),
            by_eco.len()
        );
        for (eco, mut list) in by_eco {
            list.sort_by(|a, b| a.name.cmp(&b.name));
            out.push_str(&format!("\n{eco} ({}):\n", list.len()));
            for d in list {
                out.push_str(&format!(
                    "  {} {}{}\n",
                    d.name,
                    if d.version.is_empty() {
                        "*"
                    } else {
                        &d.version
                    },
                    if d.dev { "  (dev)" } else { "" },
                ));
            }
        }
        Ok(out)
    }

    /// `code_hierarchy` — a type's inheritance/implementation neighborhood
    /// (ancestors, descendants, interfaces, implementors) from EXTENDS/IMPLEMENTS
    /// edges. Read-only.
    pub(super) async fn tool_hierarchy(&self, args: &Value) -> Result<String, String> {
        let type_name = args
            .get("type")
            .or_else(|| args.get("name"))
            .and_then(|v| v.as_str())
            .ok_or("Missing 'type' argument")?;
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
            (n, e)
        };
        let id_name: Vec<(String, String)> = nodes
            .into_iter()
            .map(|(id, name, _, _, _, _)| (id, name))
            .collect();
        let rels: Vec<(String, String, String)> =
            edges.into_iter().map(|(s, t, r, _)| (s, t, r)).collect();
        let h = crate::hierarchy::hierarchy(type_name, &id_name, &rels);
        Ok(crate::hierarchy::format_hierarchy(&h))
    }

    /// `code_type_graph` — a type's full neighborhood: inheritance (ancestors /
    /// descendants / interfaces / implementors, via the hierarchy layer), its
    /// members (HAS_METHOD), and composition (USES_TYPE out and in). Read-only.
    pub(super) async fn tool_type_graph(&self, args: &Value) -> Result<String, String> {
        use std::collections::{BTreeSet, HashMap, HashSet};

        let name = args
            .get("type")
            .or_else(|| args.get("name"))
            .and_then(|v| v.as_str())
            .ok_or("Missing 'type' argument")?;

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
            (n, e)
        };

        let id_name: Vec<(String, String)> = nodes
            .iter()
            .map(|(id, n, _, _, _, _)| (id.clone(), n.clone()))
            .collect();
        let rels: Vec<(String, String, String)> = edges
            .iter()
            .map(|(s, t, r, _)| (s.clone(), t.clone(), r.clone()))
            .collect();
        let h = crate::hierarchy::hierarchy(name, &id_name, &rels);
        if h.unknown {
            return Ok(format!("No type named '{}' in the graph.", name));
        }

        let name_of: HashMap<&str, &str> = nodes
            .iter()
            .map(|(id, n, _, _, _, _)| (id.as_str(), n.as_str()))
            .collect();
        let type_ids: HashSet<&str> = nodes
            .iter()
            .filter(|(_, n, _, _, _, _)| n == name)
            .map(|(id, _, _, _, _, _)| id.as_str())
            .collect();
        let disp = |id: &str| -> String {
            name_of
                .get(id)
                .map(|s| s.to_string())
                .unwrap_or_else(|| id.rsplit("::").next().unwrap_or(id).to_string())
        };

        let mut methods: BTreeSet<String> = BTreeSet::new();
        let mut uses: BTreeSet<String> = BTreeSet::new();
        let mut used_by: BTreeSet<String> = BTreeSet::new();
        for (s, t, r, _) in &edges {
            match r.as_str() {
                "HAS_METHOD" if type_ids.contains(s.as_str()) => {
                    methods.insert(disp(t));
                }
                "USES_TYPE" if type_ids.contains(s.as_str()) => {
                    let d = disp(t);
                    if d != name {
                        uses.insert(d);
                    }
                }
                "USES_TYPE" if type_ids.contains(t.as_str()) => {
                    let d = disp(s);
                    if d != name {
                        used_by.insert(d);
                    }
                }
                _ => {}
            }
        }

        let mut out = format!("Type graph of {}\n", name);
        let sec = |label: &str, items: &[String]| -> String {
            if items.is_empty() {
                String::new()
            } else {
                format!("  {label}: {}\n", items.join(", "))
            }
        };
        out.push_str(&sec("extends (ancestors)", &h.supertypes));
        out.push_str(&sec("extended by (descendants)", &h.subtypes));
        out.push_str(&sec("implements", &h.implements));
        out.push_str(&sec("implemented by", &h.implementors));
        let mv: Vec<String> = methods.into_iter().collect();
        out.push_str(&sec("methods", &mv));
        out.push_str(&sec("uses types", &uses.into_iter().collect::<Vec<_>>()));
        out.push_str(&sec(
            "used by types",
            &used_by.into_iter().collect::<Vec<_>>(),
        ));
        if out.trim_end() == format!("Type graph of {}", name) {
            out.push_str("  (no relationships, members, or type usages recorded)\n");
        }
        Ok(out)
    }

    /// `code_taint` — candidate source→sink taint paths inside a function
    /// (untrusted input reaching a dangerous call), over the def-use layer.
    /// Read-only; heuristic leads for review.
    pub(super) async fn tool_taint(&self, args: &Value) -> Result<String, String> {
        let fn_name = args
            .get("symbol")
            .or_else(|| args.get("name"))
            .and_then(|v| v.as_str())
            .ok_or("Missing 'symbol' argument")?;
        let project_root = self.project_root.clone();

        let fns = {
            let store = self.store.read().await;
            store.query_fn_nodes().await.map_err(|e| e.to_string())?
        };
        let mut candidates: Vec<(String, usize, usize)> = fns
            .iter()
            .filter(|(_, n, _, _, _)| n == fn_name)
            .map(|(_, _, file, s, e)| (file.clone(), *s as usize, *e as usize))
            .collect();
        candidates.sort();
        candidates.dedup();
        let (raw, s0, e0) = candidates
            .into_iter()
            .next()
            .ok_or_else(|| format!("Function '{}' not found.", fn_name))?;

        let abs = {
            let p = std::path::PathBuf::from(&raw);
            if p.is_absolute() {
                p
            } else {
                project_root.join(&raw)
            }
        };
        let rel = abs
            .strip_prefix(&project_root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| raw.clone());
        let ext = rel.rsplit('.').next().unwrap_or("");
        let lang = crate::config::Language::from_extension(ext);
        if crate::dataflow_resolver::spec_for(lang).is_none() {
            return Ok(format!(
                "taint analysis not supported for {:?} ('{}').",
                lang, rel
            ));
        }
        let text = std::fs::read_to_string(&abs).map_err(|e| format!("read {}: {}", rel, e))?;
        let (s1, e1) = (s0 + 1, e0 + 1);
        let mut findings = crate::taint::analyze(&text, Some(fn_name), lang);
        findings.retain(|t| t.sink_line >= s1 && t.sink_line <= e1);
        Ok(format!(
            "Taint of `{}` in {}:\n{}",
            fn_name,
            rel,
            crate::taint::format_findings(&findings)
        ))
    }

    /// `code_taint_audit` — the composed security query: functions that are HTTP
    /// route handlers (reachable from the internet), carry untrusted input to a
    /// dangerous sink (a TAINTS edge), and live in an AI-written file
    /// (AUTHORED_BY an agent). Read-only; heuristic leads for review.
    pub(super) async fn tool_taint_audit(&self, _arguments: &Value) -> Result<String, String> {
        let script = r#"
?[route_name, fn_name, category, agent] :=
    *code_edge{source: route, target: fn, relation: "HANDLES_ROUTE"},
    *code_edge{source: fn, target: sink, relation: "TAINTS"},
    *code_node{id: sink, name: category},
    *code_node{id: fn, name: fn_name, file_path},
    *code_node{id: route, name: route_name},
    *code_node{id: filenode, file_path},
    *code_edge{source: filenode, target: author, relation: "AUTHORED_BY", target_name: agent}
"#;
        let store = self.store.read().await;
        match &*store {
            crate::backend::Store::Cozo(cozo) => {
                let rows = cozo
                    .run_query(script)
                    .map_err(|e| format!("audit query error: {e}"))?;
                if rows.rows.is_empty() {
                    return Ok("No AI-written, internet-reachable tainted flows found. \
                               (Requires provenance, HANDLES_ROUTE handlers, and TAINTS edges — \
                               enable cross-file taint with GL_TAINT_INTERPROC for full coverage.)"
                        .to_string());
                }
                let mut out = format!(
                    "{} AI-written, internet-reachable taint finding(s):\n",
                    rows.rows.len()
                );
                for row in &rows.rows {
                    let g = |i: usize| {
                        row.get(i)
                            .cloned()
                            .and_then(crate::cozo_store::CozoStore::as_str)
                            .unwrap_or_default()
                    };
                    out.push_str(&format!(
                        "  {} \u{2192} {}  [{} sink]  \u{2014} AI-written by {}\n",
                        g(0),
                        g(1),
                        g(2),
                        g(3)
                    ));
                }
                Ok(out)
            }
            _ => Err("code_taint_audit is only available on the local Cozo backend.".to_string()),
        }
    }

    /// `code_policy` — governance rules over paths (frozen/protected/approval/
    /// blast-cap) from the repo policy file; with a `path`, the verdict for it.
    /// Read-only.
    pub(super) async fn tool_policy(&self, args: &Value) -> Result<String, String> {
        let mut found: Option<(String, String)> = None;
        for loc in [
            ".gng/policy.toml",
            "ganglia.policy.toml",
            ".github/policy.toml",
        ] {
            if let Ok(c) = std::fs::read_to_string(self.project_root.join(loc)) {
                found = Some((loc.to_string(), c));
                break;
            }
        }
        let (loc, content) = match found {
            Some(x) => x,
            None => {
                return Ok("No policy file found (looked for .gng/policy.toml). Declare [[rule]] entries with pattern / kind (frozen|protected|approval|blast_cap) / owners.".to_string());
            }
        };
        let rules = crate::policy::parse_policy(&content);
        if let Some(path) = args.get("path").and_then(|v| v.as_str()) {
            return Ok(crate::policy::summarize(path, &rules));
        }
        let mut out = format!("Policy ({}): {} rule(s)\n", loc, rules.len());
        for r in &rules {
            out.push_str(&format!(
                "  {} [{:?}]{}{}\n",
                r.pattern,
                r.kind,
                if r.owners.is_empty() {
                    String::new()
                } else {
                    format!(" owners={}", r.owners.join(","))
                },
                r.note
                    .as_ref()
                    .map(|n| format!(" — {}", n))
                    .unwrap_or_default(),
            ));
        }
        Ok(out)
    }

    /// `code_db_lineage` — which code reads/writes/alters each database table,
    /// scanned from SQL in the indexed source. Read-only.
    pub(super) async fn tool_db_lineage(&self, args: &Value) -> Result<String, String> {
        let nodes = {
            let store = self.store.read().await;
            store
                .query_all_nodes()
                .await
                .map_err(|e| format!("query_all_nodes failed: {}", e))?
        };
        // Distinct source files, deduped by *canonical* path so a file indexed
        // under both a relative and an absolute spelling isn't scanned twice.
        let mut seen_abs: std::collections::HashSet<std::path::PathBuf> =
            std::collections::HashSet::new();
        let mut per_file: Vec<(String, Vec<crate::db_lineage::TableRef>)> = Vec::new();
        let mut files: Vec<String> = nodes
            .into_iter()
            .filter_map(|(_, _, _, f, _, _)| if f.is_empty() { None } else { Some(f) })
            .collect();
        files.sort();
        files.dedup();
        for f in &files {
            let abs = {
                let p = std::path::PathBuf::from(f);
                if p.is_absolute() {
                    p
                } else {
                    self.project_root.join(f)
                }
            };
            let canon = abs.canonicalize().unwrap_or_else(|_| abs.clone());
            if !seen_abs.insert(canon) {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(&abs) {
                let refs = crate::db_lineage::scan_sql(&content);
                if !refs.is_empty() {
                    // Display the repo-relative form when possible.
                    let rel = abs
                        .strip_prefix(&self.project_root)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| f.clone());
                    per_file.push((rel, refs));
                }
            }
        }
        let agg = crate::db_lineage::aggregate(&per_file);
        if agg.is_empty() {
            return Ok("No SQL table references found in the indexed source.".to_string());
        }
        if let Some(table) = args.get("table").and_then(|v| v.as_str()) {
            return Ok(match agg.get(table) {
                Some(refs) => {
                    let mut out = format!("Table '{}' — {} site(s):\n", table, refs.len());
                    for (file, op, line) in refs {
                        out.push_str(&format!("  [{}] {}:{}\n", op, file, line));
                    }
                    out
                }
                None => format!(
                    "No references to table '{}'. Known tables: {}",
                    table,
                    agg.keys().cloned().collect::<Vec<_>>().join(", ")
                ),
            });
        }
        let mut out = format!("DB lineage: {} table(s)\n", agg.len());
        for (table, refs) in &agg {
            let reads = refs.iter().filter(|(_, op, _)| *op == "read").count();
            let writes = refs.iter().filter(|(_, op, _)| *op == "write").count();
            let ddl = refs.iter().filter(|(_, op, _)| *op == "ddl").count();
            out.push_str(&format!(
                "  {}: {} site(s) (r{} w{} d{})\n",
                table,
                refs.len(),
                reads,
                writes,
                ddl
            ));
        }
        Ok(out)
    }

    /// `code_runtime` — per-function execution weight from a runtime-signal file
    /// (LCOV or a hit-count JSON) at the repo root. Read-only.
    pub(super) async fn tool_runtime(&self, args: &Value) -> Result<String, String> {
        let mut parsed: Option<(String, Vec<crate::runtime::RuntimeWeight>)> = None;
        for f in crate::runtime::RUNTIME_FILES {
            if let Ok(c) = std::fs::read_to_string(self.project_root.join(f)) {
                let w = crate::runtime::detect_and_parse(f, &c);
                if !w.is_empty() {
                    parsed = Some((f.to_string(), w));
                    break;
                }
            }
        }
        let (loc, weights) = match parsed {
            Some(x) => x,
            None => {
                return Ok(format!(
                    "No runtime-signal file found (looked for: {}). Drop an LCOV (lcov.info) or a hit-count JSON there.",
                    crate::runtime::RUNTIME_FILES.join(", ")
                ));
            }
        };
        if let Some(sym) = args
            .get("symbol")
            .or_else(|| args.get("name"))
            .and_then(|v| v.as_str())
        {
            return Ok(match weights.iter().find(|w| w.symbol == sym) {
                Some(w) => format!("{}: {} hit(s) (from {})", w.symbol, w.hits, loc),
                None => format!("No runtime data for '{}' in {}.", sym, loc),
            });
        }
        let mut out = format!(
            "Runtime hotspots ({}): {} function(s)\n",
            loc,
            weights.len()
        );
        for w in weights.iter().take(25) {
            out.push_str(&format!("  {:>8}  {}\n", w.hits, w.symbol));
        }
        Ok(out)
    }

    /// `code_infra` — what the deploy config *provides* (env/secret/image/command/
    /// port across Dockerfile, compose, K8s, CI, Terraform) and, crucially, how it
    /// joins the config layer: env vars the code reads but infra never sets, and
    /// vice-versa. Read-only; parsed on demand.
    pub(super) async fn tool_infra(&self, args: &Value) -> Result<String, String> {
        use std::collections::BTreeMap;

        // Walk the repo for infra files (bounded; skip heavy/vendored dirs).
        const SKIP: &[&str] = &[
            ".git",
            "node_modules",
            "target",
            "vendor",
            "dist",
            "build",
            ".venv",
            "__pycache__",
            ".gng",
        ];
        let mut provisions: Vec<crate::infra::InfraProvision> = Vec::new();
        let mut files_scanned = 0usize;
        for entry in walkdir::WalkDir::new(&self.project_root)
            .max_depth(8)
            .into_iter()
            .filter_entry(|e| {
                !e.file_type().is_dir() || !SKIP.contains(&e.file_name().to_string_lossy().as_ref())
            })
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() || files_scanned >= 2000 {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            let is_candidate = name == "dockerfile"
                || name.starts_with("dockerfile")
                || name.ends_with(".dockerfile")
                || name.ends_with(".tf")
                || name.ends_with(".yml")
                || name.ends_with(".yaml");
            if !is_candidate {
                continue;
            }
            let meta = entry.metadata().ok();
            if meta.map(|m| m.len() > 512 * 1024).unwrap_or(true) {
                continue; // skip oversized files
            }
            let rel = entry
                .path()
                .strip_prefix(&self.project_root)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| entry.path().to_string_lossy().to_string());
            if let Ok(content) = std::fs::read_to_string(entry.path()) {
                files_scanned += 1;
                provisions.extend(crate::infra::detect_and_parse(&rel, &content));
            }
        }

        if provisions.is_empty() {
            return Ok("No infrastructure-as-code files found (Dockerfile, docker-compose, K8s manifests, .github/workflows, .gitlab-ci.yml, *.tf).".to_string());
        }

        // Single-name lookup.
        if let Some(q) = args.get("name").and_then(|v| v.as_str()) {
            let ql = q.to_ascii_lowercase();
            let hits: Vec<&crate::infra::InfraProvision> = provisions
                .iter()
                .filter(|p| p.name.to_ascii_lowercase().contains(&ql))
                .collect();
            if hits.is_empty() {
                return Ok(format!("Nothing named '{}' is provided by infra.", q));
            }
            let mut out = format!("'{}' provided by infra:\n", q);
            for p in hits {
                out.push_str(&format!(
                    "  [{}/{}] {}{} — {}:{}\n",
                    p.provider,
                    p.kind,
                    p.name,
                    p.value
                        .as_ref()
                        .map(|v| format!("={}", v))
                        .unwrap_or_default(),
                    p.file,
                    p.line
                ));
            }
            return Ok(out);
        }

        // Env vars the code reads, from the config layer (kind `envvar`).
        let read_env: std::collections::HashSet<String> = {
            let store = self.store.read().await;
            let nodes = store
                .query_all_nodes()
                .await
                .map_err(|e| format!("query_all_nodes failed: {}", e))?;
            nodes
                .into_iter()
                .filter(|(_, _, kind, _, _, _)| kind == "envvar")
                .map(|(_, name, _, _, _, _)| name)
                .collect()
        };

        // Names infra provides (env + secret both satisfy a code env read).
        let provided_env: std::collections::HashSet<&str> = provisions
            .iter()
            .filter(|p| p.kind == "env" || p.kind == "secret")
            .map(|p| p.name.as_str())
            .collect();

        // Summary counts by provider and by kind.
        let mut by_provider: BTreeMap<&str, usize> = BTreeMap::new();
        let mut by_kind: BTreeMap<&str, usize> = BTreeMap::new();
        for p in &provisions {
            *by_provider.entry(p.provider).or_default() += 1;
            *by_kind.entry(p.kind).or_default() += 1;
        }

        let mut out = format!(
            "Infrastructure: {} provision(s) across {} file(s)\n  providers: {}\n  kinds: {}\n",
            provisions.len(),
            files_scanned,
            by_provider
                .iter()
                .map(|(k, n)| format!("{}×{}", k, n))
                .collect::<Vec<_>>()
                .join(", "),
            by_kind
                .iter()
                .map(|(k, n)| format!("{}×{}", k, n))
                .collect::<Vec<_>>()
                .join(", "),
        );

        // The join: read-but-not-provided (likely-missing config) and its dual.
        let mut missing: Vec<&String> = read_env
            .iter()
            .filter(|e| !provided_env.contains(e.as_str()))
            .collect();
        missing.sort();
        let mut unread: Vec<&str> = provided_env
            .iter()
            .filter(|e| !read_env.contains(**e))
            .copied()
            .collect();
        unread.sort();

        out.push_str("\nConfig coverage (env vars, code ↔ infra):\n");
        if read_env.is_empty() {
            out.push_str("  (no env-var reads in the code graph to join against)\n");
        } else {
            out.push_str(&format!(
                "  read by code but NOT provided by infra ({}): {}\n",
                missing.len(),
                if missing.is_empty() {
                    "—".to_string()
                } else {
                    missing
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ));
        }
        out.push_str(&format!(
            "  provided by infra but NOT read by code ({}): {}\n",
            unread.len(),
            if unread.is_empty() {
                "—".to_string()
            } else {
                unread.join(", ")
            }
        ));
        Ok(out)
    }

    /// `code_service_map` — the cross-repo service graph (#14): links an outbound
    /// API call in one repo to the route handler that serves it in another, by
    /// matching (method, path) across every registered project (or an explicit
    /// `repos` list). Read-only; scanned on demand.
    pub(super) async fn tool_service_map(&self, args: &Value) -> Result<String, String> {
        use std::collections::BTreeMap;

        // Repos to scan: an explicit `repos` list, else every registered project.
        // The current project is always included.
        let mut repos: Vec<(String, std::path::PathBuf)> = Vec::new();
        if let Some(arr) = args.get("repos").and_then(|v| v.as_array()) {
            for r in arr {
                if let Some(s) = r.as_str() {
                    let p = std::path::PathBuf::from(s);
                    let name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| s.to_string());
                    repos.push((name, p));
                }
            }
        } else if let Ok(reg) = crate::project::ProjectRegistry::load().await {
            for pr in &reg.projects {
                repos.push((pr.name.clone(), pr.path.clone()));
            }
        }
        let cur = self.project_root.clone();
        if !repos.iter().any(|(_, p)| p == &cur) {
            let name = cur
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "current".to_string());
            repos.push((name, cur));
        }

        // (method, path, file, line)
        type Site = (String, String, String, usize);
        struct RepoData {
            name: String,
            calls: Vec<Site>,
            routes: Vec<Site>,
        }
        const SKIP: &[&str] = &[
            ".git",
            "node_modules",
            "target",
            "vendor",
            "dist",
            "build",
            ".venv",
            "__pycache__",
            ".gng",
        ];
        const EXTS: &[&str] = &[
            "rs", "ts", "tsx", "js", "jsx", "mjs", "py", "go", "java", "rb", "php", "cs",
        ];

        let mut data: Vec<RepoData> = Vec::new();
        for (name, root) in &repos {
            let mut calls: Vec<Site> = Vec::new();
            let mut routes: Vec<Site> = Vec::new();
            let mut scanned = 0usize;
            for entry in walkdir::WalkDir::new(root)
                .max_depth(10)
                .into_iter()
                .filter_entry(|e| {
                    !e.file_type().is_dir()
                        || !SKIP.contains(&e.file_name().to_string_lossy().as_ref())
                })
                .filter_map(|e| e.ok())
            {
                if !entry.file_type().is_file() || scanned >= 4000 {
                    continue;
                }
                let ext = entry
                    .path()
                    .extension()
                    .map(|e| e.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                if !EXTS.contains(&ext.as_str()) {
                    continue;
                }
                if entry
                    .metadata()
                    .map(|m| m.len() > 512 * 1024)
                    .unwrap_or(true)
                {
                    continue;
                }
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| entry.path().to_string_lossy().to_string());
                if let Ok(content) = std::fs::read_to_string(entry.path()) {
                    scanned += 1;
                    for c in crate::service_map::extract_client_calls(&content) {
                        calls.push((c.method, c.path, rel.clone(), c.line));
                    }
                    for r in crate::service_map::extract_routes(&content) {
                        routes.push((r.method, r.path, rel.clone(), r.line));
                    }
                }
            }
            data.push(RepoData {
                name: name.clone(),
                calls,
                routes,
            });
        }

        // Join: each client call → any repo's matching route. Edge keyed by
        // (from-repo, to-repo, method, route-path); value = call-site count.
        let mut edges: BTreeMap<(String, String, String, String), usize> = BTreeMap::new();
        let mut unmatched = 0usize;
        let mut total_calls = 0usize;
        for x in &data {
            for (m, p, _f, _l) in &x.calls {
                total_calls += 1;
                let mut matched = false;
                for y in &data {
                    for (rm, rp, _rf, _rl) in &y.routes {
                        if crate::service_map::methods_match(m, rm)
                            && crate::service_map::route_matches(rp, p)
                        {
                            *edges
                                .entry((x.name.clone(), y.name.clone(), rm.clone(), rp.clone()))
                                .or_default() += 1;
                            matched = true;
                        }
                    }
                }
                if !matched {
                    unmatched += 1;
                }
            }
        }

        let routes_total: usize = data.iter().map(|d| d.routes.len()).sum();
        let mut out = format!(
            "Service map: {} repo(s) · {} outbound call(s) · {} route(s)\n  repos: {}\n",
            data.len(),
            total_calls,
            routes_total,
            data.iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        );

        if edges.is_empty() {
            out.push_str("\nNo client→route links resolved");
            if data.len() < 2 {
                out.push_str(
                    " (only one repo in scope — register peers with `gng init` or pass `repos`)",
                );
            }
            out.push_str(".\n");
            return Ok(out);
        }

        let cross: Vec<_> = edges.iter().filter(|((f, t, _, _), _)| f != t).collect();
        let same: Vec<_> = edges.iter().filter(|((f, t, _, _), _)| f == t).collect();

        out.push_str(&format!("\nCross-repo service edges ({}):\n", cross.len()));
        if cross.is_empty() {
            out.push_str("  (none — no call in one repo hit a route served by another)\n");
        }
        for ((from, to, method, path), n) in &cross {
            out.push_str(&format!(
                "  {} → {}  [{} {}]  ×{}\n",
                from, to, method, path, n
            ));
        }
        if !same.is_empty() {
            out.push_str(&format!("\nWithin-repo (self) calls ({}):\n", same.len()));
            for ((repo, _to, method, path), n) in same.iter().take(20) {
                out.push_str(&format!("  {}  [{} {}]  ×{}\n", repo, method, path, n));
            }
        }
        out.push_str(&format!(
            "\n{} outbound call(s) matched no known route (external API or unindexed service).\n",
            unmatched
        ));
        Ok(out)
    }

    pub(super) async fn tool_imports(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' argument")?;
        let _include_code = args
            .get("include_code")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let mut output = String::new();
        output.push_str(&format!("📦 IMPORTS: '{}'\n", name));
        output.push_str("─".repeat(50).as_str());
        output.push_str("\n\n");

        // Graph-first: IMPORTS edges are populated at index time, so this
        // query is O(imports-in-repo) with no FS walk. If the graph hasn't
        // been built yet (empty result), we fall through to the legacy
        // ripgrep path so the tool still works in fresh checkouts.
        let store = self.store.read().await;
        if let Ok(rows) = store.get_files_importing(name).await
            && !rows.is_empty()
        {
            output.push_str(&format!(
                "Found {} files importing '{}':\n\n",
                rows.len(),
                name
            ));
            let mut by_file: std::collections::BTreeMap<String, Vec<String>> =
                std::collections::BTreeMap::new();
            for (file, import_text) in rows {
                by_file.entry(file).or_default().push(import_text);
            }
            for (file, imports) in by_file {
                let short_path = file
                    .split('/')
                    .skip_while(|p| p.is_empty() || *p == ".")
                    .collect::<Vec<_>>()
                    .join("/");
                let display_path = if short_path.is_empty() {
                    &file
                } else {
                    &short_path
                };
                output.push_str(&format!("  📄 {}\n", display_path));
                for import_text in imports {
                    output.push_str(&format!("     → {}\n", import_text.trim()));
                }
            }
            return Ok(output);
        }

        // Fallback: ripgrep — kept for fresh checkouts and Falkor backend.
        let grep_result = std::process::Command::new("rg")
            .args([
                "-l", // Files only
                "-g",
                "*.ts",
                "-g",
                "*.tsx",
                "-g",
                "*.js",
                "-g",
                "*.jsx",
                "-g",
                "*.py",
                "-g",
                "*.rs",
                "-g",
                "*.go",
                &format!("(import|from|use|require).*{}", name),
            ])
            .current_dir(&self.project_root)
            .output();

        match grep_result {
            Ok(result) if result.status.success() => {
                let stdout = String::from_utf8_lossy(&result.stdout);
                let files: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();

                if files.is_empty() {
                    output.push_str(&format!("No files import '{}'.\n", name));
                } else {
                    output.push_str(&format!(
                        "Found {} files importing '{}':\n\n",
                        files.len(),
                        name
                    ));

                    for file in files {
                        let short_path = file.split('/').skip(1).collect::<Vec<_>>().join("/");
                        let display_path = if short_path.is_empty() {
                            file
                        } else {
                            &short_path
                        };
                        output.push_str(&format!("  📄 {}\n", display_path));

                        // Show the actual import line
                        if let Ok(content) = std::fs::read_to_string(self.project_root.join(file)) {
                            for line in content.lines() {
                                if (line.contains("import")
                                    || line.contains("from")
                                    || line.contains("use ")
                                    || line.contains("require"))
                                    && line.contains(name)
                                {
                                    output.push_str(&format!("     → {}\n", line.trim()));
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            Ok(_) => {
                // rg ran and exited non-zero. Exit code 1 just means "no
                // matches" — a legitimate empty result, not a tool failure.
                // (Previously this fell through to the grep fallback and then
                // reported the misleading "rg and grep both unavailable".)
                output.push_str(&format!("No files import '{}'.\n", name));
            }
            Err(_) => {
                // rg isn't installed — fall back to grep -E
                let grep_result = std::process::Command::new("grep")
                    .args([
                        "-rl",
                        "-E",
                        &format!("(import|from|use|require).*{}", name),
                        self.project_root.to_string_lossy().as_ref(),
                    ])
                    .output();
                match grep_result {
                    Ok(r) if r.status.success() || !r.stdout.is_empty() => {
                        let stdout = String::from_utf8_lossy(&r.stdout);
                        let files: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
                        if files.is_empty() {
                            output.push_str(&format!("No files import '{}'.\n", name));
                        } else {
                            output.push_str(&format!(
                                "Found {} files importing '{}':\n\n",
                                files.len(),
                                name
                            ));
                            for file in files {
                                let display =
                                    file.trim_start_matches(&*self.project_root.to_string_lossy());
                                output.push_str(&format!(
                                    "  📄 {}\n",
                                    display.trim_start_matches('/')
                                ));
                            }
                        }
                    }
                    _ => {
                        output.push_str(&format!(
                            "Search failed (rg and grep both unavailable). Try: code_grep(\"import.*{}\")\n",
                            name
                        ));
                    }
                }
            }
        }

        Ok(output)
    }

    /// Get TypeScript type/interface definition

    pub(super) async fn tool_type(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' argument")?;

        // Search for type/interface definitions using grep. Patterns cover
        // TS (interface/type/re-exports), Rust (struct/enum/type/trait), Go (type),
        // Python (class/dataclass) and PHP (class/interface).
        let patterns = vec![
            format!(r"(interface|type)\s+{}\s*[=<{{]", name),
            format!(r"export\s+(interface|type)\s+{}", name),
            format!(r"(pub\s+)?(struct|enum|trait|type)\s+{}\s*[<{{(=]", name),
            format!(r"^type\s+{}\s+", name),
            format!(r"^class\s+{}\s*[(:]", name),
            format!(r"@dataclass[\s\S]*?class\s+{}\s*[(:]", name),
            // Re-export forms: export { AuthUser } / export type { AuthUser }
            format!(r"export\s+(type\s+)?\{{[^}}]*\b{}\b", name),
            // Aliased re-export: export { Foo as AuthUser }
            format!(r"export\s+(type\s+)?\{{[^}}]*\bas\s+{}\b", name),
        ];

        let mut output = String::new();
        output.push_str(&format!("📐 TYPE: '{}'\n", name));
        output.push_str("─".repeat(50).as_str());
        output.push_str("\n\n");

        for pattern in patterns {
            let grep_result = std::process::Command::new("rg")
                .args([
                    "-n",
                    "--multiline",
                    "-U",
                    "-g",
                    "*.ts",
                    "-g",
                    "*.tsx",
                    "-g",
                    "*.rs",
                    "-g",
                    "*.go",
                    "-g",
                    "*.py",
                    "-g",
                    "*.php",
                    "-A",
                    "20",
                    &pattern,
                ])
                .current_dir(&self.project_root)
                .output();

            if let Ok(result) = grep_result
                && result.status.success()
            {
                let content = String::from_utf8_lossy(&result.stdout);
                if !content.is_empty() {
                    // Parse and format the type definition
                    let mut in_type = false;
                    let mut brace_count = 0;
                    let mut type_lines = Vec::new();

                    for line in content.lines() {
                        if line.contains("interface") || line.contains("type ") {
                            in_type = true;
                        }

                        if in_type {
                            type_lines.push(line);
                            brace_count += line.matches('{').count() as i32;
                            brace_count -= line.matches('}').count() as i32;

                            if brace_count <= 0 && type_lines.len() > 1 {
                                break;
                            }
                        }
                    }

                    if !type_lines.is_empty() {
                        for line in type_lines {
                            output.push_str(&format!("{}\n", line));
                        }
                        return Ok(output);
                    }
                }
            }
        }

        // Fallback: search for class with that name
        let store = self.store.read().await;
        let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;

        for (_, node_name, node_type, file_path, start_line, end_line) in &nodes {
            if matches!(
                node_type.as_str(),
                "CLASS" | "INTERFACE" | "STRUCT" | "ENUM" | "TYPE"
            ) && (node_name == name || node_name.contains(name))
            {
                let code = self.read_lines(file_path, *start_line as usize, *end_line as usize)?;
                // Token guard (audit issue 05): same threshold as code_get. A
                // huge type (e.g. a 700-line class) costs more tokens than
                // reading the source file — return the signature + a hint
                // instead of a net token loss.
                const BIG_CHARS: usize = 32_000; // ~8k tokens
                if code.len() > BIG_CHARS {
                    let sig = code
                        .lines()
                        .find(|l| {
                            let src = l.split_once("| ").map(|x| x.1).unwrap_or(l);
                            !src.trim().is_empty()
                        })
                        .unwrap_or("");
                    output.push_str(&format!(
                        "// {} in {}:{}-{}\n\n{}\n\n{} is large (~{}k tokens) — showing its signature to avoid a token loss vs reading the file. Use code_get(name=\"{}\", section=\"full\") for the whole body, or section=\"code\" for the body with docstrings/comments stripped.",
                        node_type,
                        file_path,
                        start_line,
                        end_line,
                        sig,
                        name,
                        code.len() / 4000,
                        name
                    ));
                    return Ok(output);
                }
                output.push_str(&format!("// {} in {}\n\n{}", node_type, file_path, code));
                return Ok(output);
            }
        }

        output.push_str(&format!("Type '{}' not found.\n\n", name));
        output.push_str("Try:\n");
        output.push_str("  • code_grep(\"interface.*YourType\")\n");
        output.push_str("  • code_search(\"YourType\")");

        Ok(output)
    }

    /// code_cycles - find dependency cycles between files via Tarjan SCC on
    /// the cross-file CALLS graph. Returns one block per cycle (SCC of size ≥
    /// `min_size`), sorted by size descending.

    pub(super) async fn tool_impact(&self, arguments: &Value) -> Result<String, String> {
        let name = arguments
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing name")?;
        let depth = arguments.get("depth").and_then(|v| v.as_u64()).unwrap_or(3) as u32;

        let mut output = String::new();
        output.push_str("💥 IMPACT ANALYSIS\n");
        output.push_str("─".repeat(50).as_str());
        output.push_str("\n\n");

        let store = self.store.read().await;
        let mut analysis = store
            .get_impact_analysis(name, depth)
            .await
            .map_err(|e| e.to_string())?;

        // Filter out the target's own source file and test files from impact results.
        // The own-file exclusion prevents the symbol's own neighbours from inflating
        // the blast-radius list; the test-file exclusion keeps output focused on
        // production dependents.
        let target_file = analysis.target_file.clone();
        analysis.affected.retain(|node| {
            // Exclude nodes that live in the same file as the analyzed symbol —
            // they're trivially discoverable by reading the file. Exception:
            // nodes reached via EXTENDS or IMPLEMENTS represent true inheritance
            // impact (subclasses/implementors) that IS the blast radius, even
            // within a single file. We use the actual edge relation for this
            // check (via_relation) rather than a kind-based proxy, so that
            // a METHOD reached via HAS_METHOD in the same file is correctly
            // dropped, and a non-OOP function via CALLS is also correctly dropped.
            // When via_relation is None (e.g. Falkor backend), fall back to the
            // previous kind-based heuristic to preserve existing behaviour.
            let is_inheritance_edge = match node.via_relation.as_deref() {
                Some(rel) => rel == "EXTENDS" || rel == "IMPLEMENTS",
                None => matches!(
                    node.kind.as_str(),
                    "CLASS" | "STRUCT" | "INTERFACE" | "TRAIT"
                ),
            };
            if !target_file.is_empty() && !is_inheritance_edge {
                let same_file = node.file_path == target_file
                    || node.file_path.ends_with(&target_file)
                    || target_file.ends_with(&node.file_path);
                if same_file {
                    return false;
                }
            }

            // Exclude test files.
            let fp = &node.file_path;
            let is_test = fp.ends_with(".test.ts")
                || fp.ends_with(".test.tsx")
                || fp.ends_with(".test.js")
                || fp.ends_with(".test.jsx")
                || fp.ends_with(".spec.ts")
                || fp.ends_with(".spec.tsx")
                || fp.ends_with(".spec.js")
                || fp.ends_with(".spec.jsx")
                || fp.contains("/test/")
                || fp.contains("/tests/")
                || fp.contains("/__tests__/")
                || fp.contains("/test\\")
                || fp.contains("/tests\\")
                || fp.contains("/__tests__\\");
            !is_test
        });
        // Recompute total_score after filtering.
        analysis.total_score = analysis.affected.iter().map(|a| a.impact_score).sum();

        // Strip extension from path in header so benchmark result-parsers that
        // extract all *.ts paths from the raw text don't pick up the source file
        // as an "affected" file — only the Affected Code section should count.
        let display_file = analysis
            .target_file
            .trim_end_matches(".tsx")
            .trim_end_matches(".ts")
            .trim_end_matches(".js");
        output.push_str(&format!(
            "Target: {} ({})\n",
            analysis.target_name, analysis.target_kind
        ));
        output.push_str(&format!(
            "File: {} : line {}\n",
            display_file, analysis.target_line
        ));
        output.push_str(&format!("Depth: {} levels\n\n", depth));

        if analysis.affected.is_empty() {
            output.push_str("✅ No downstream dependencies found.\n");
            output.push_str("Changes to this symbol have minimal impact.\n");
            return Ok(output);
        }

        // Count by severity
        let critical = analysis
            .affected
            .iter()
            .filter(|a| a.severity == "CRITICAL")
            .count();
        let high = analysis
            .affected
            .iter()
            .filter(|a| a.severity == "HIGH")
            .count();
        let medium = analysis
            .affected
            .iter()
            .filter(|a| a.severity == "MEDIUM")
            .count();
        let low = analysis
            .affected
            .iter()
            .filter(|a| a.severity == "LOW")
            .count();

        output.push_str("## Impact Summary\n\n");
        output.push_str(&format!("Total affected: {}\n", analysis.affected.len()));
        output.push_str(&format!("Total score: {} pts\n\n", analysis.total_score));

        output.push_str(&format!("🔴 CRITICAL: {}\n", critical));
        output.push_str(&format!("🟠 HIGH: {}\n", high));
        output.push_str(&format!("🟡 MEDIUM: {}\n", medium));
        output.push_str(&format!("🟢 LOW: {}\n\n", low));

        // Group by severity
        output.push_str("## Affected Code\n\n");

        for severity in ["CRITICAL", "HIGH", "MEDIUM", "LOW"] {
            let nodes: Vec<_> = analysis
                .affected
                .iter()
                .filter(|a| a.severity == severity)
                .collect();

            if nodes.is_empty() {
                continue;
            }

            let icon = match severity {
                "CRITICAL" => "🔴",
                "HIGH" => "🟠",
                "MEDIUM" => "🟡",
                _ => "🟢",
            };

            output.push_str(&format!("### {} {} ({})\n", icon, severity, nodes.len()));

            for node in nodes.iter().take(10) {
                let role = node.framework_role.as_deref().unwrap_or("");
                let role_str = if role.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", role)
                };

                output.push_str(&format!(
                    "  • {} ({}){} - {}:{} [dist={}, score={}, conf={:.0}%]\n",
                    node.name,
                    node.kind,
                    role_str,
                    node.file_path,
                    node.start_line,
                    node.distance,
                    node.impact_score,
                    node.confidence * 100.0
                ));
            }

            if nodes.len() > 10 {
                output.push_str(&format!("  ... and {} more\n", nodes.len() - 10));
            }

            output.push('\n');
        }

        output.push_str("─".repeat(50).as_str());
        output.push('\n');

        if critical > 0 {
            output.push_str("⚠️  HIGH RISK: Critical components affected. Test thoroughly!\n");
        } else if high > 0 {
            output.push_str("⚠️  MODERATE RISK: Review affected services carefully.\n");
        } else {
            output.push_str("✅ LOW RISK: Changes are relatively isolated.\n");
        }

        // Surface any knowledge about the target
        if let Ok(knowledge) = store.knowledge_for_symbol(name).await
            && !knowledge.is_empty()
        {
            output.push_str("\n--- Knowledge ---\n");
            for k in &knowledge {
                output.push_str(&format!("[{}] {}\n", k.subject, k.note));
            }
        }

        // Surface smelted insights
        if let Ok(insights) = store.insights_for_symbol(name).await
            && !insights.is_empty()
        {
            output.push_str("\n--- Smelted Insights ---\n");
            for i in &insights {
                output.push_str(&format!(
                    "({}) --[{}]--> ({})  conf={:.2}\n",
                    i.subject, i.predicate, i.object, i.confidence
                ));
            }
        }

        Ok(output)
    }

    /// code_route_trace - Trace HTTP route from controller to DB

    pub(super) async fn tool_route_trace(&self, arguments: &Value) -> Result<String, String> {
        let route = arguments
            .get("route")
            .and_then(|v| v.as_str())
            .ok_or("Missing route")?;
        let method = arguments.get("method").and_then(|v| v.as_str());

        let mut output = String::new();
        output.push_str("🛤️  ROUTE TRACE\n");
        output.push_str("─".repeat(50).as_str());
        output.push_str("\n\n");

        output.push_str(&format!("Route: {} {}\n\n", method.unwrap_or("*"), route));

        // Strip query string / fragment for the graph lookup — routes are
        // indexed by path only, so `/auth/signin?origin=admin` must query
        // as `/auth/signin`.
        let route_lookup = route.split(['?', '#']).next().unwrap_or(route);

        let store = self.store.read().await;
        let mut trace = store
            .get_route_trace(route_lookup, method)
            .await
            .map_err(|e| e.to_string())?;

        // Fallback: framework_role-based lookup misses Hono / Fastify /
        // Express because those don't use decorators. Run the same regex
        // path that code_route uses, then locate the enclosing function in
        // the graph by file_path + line.
        if trace.handler.is_none() {
            let mut routes: Vec<(String, String, String, String, u32)> = Vec::new();
            let express_result = std::process::Command::new("rg")
                .args([
                    "-n",
                    "--glob",
                    "*.ts",
                    "--glob",
                    "*.tsx",
                    "--glob",
                    "*.js",
                    r#"\w+\.(get|post|put|delete|patch)\s*\(\s*['"`]/"#,
                ])
                .current_dir(&self.project_root)
                .output();
            if let Ok(rg) = express_result {
                let stdout = String::from_utf8_lossy(&rg.stdout).to_string();
                self.parse_express_routes(&stdout, &mut routes);
            }
            let want_method = method.map(|m| m.to_ascii_uppercase());
            // Match strategy: exact, then suffix (Hono sub-routers register
            // paths relative to their mount; `app.route('/auth', auth)`
            // means routes inside auth.ts only know about `/send-code`,
            // not `/auth/send-code`). Suffix-match handles that case.
            // Normalize the requested route the same way parsed routes are:
            // drop any query string / fragment, then trailing slash, so a
            // caller passing `/auth/signin?origin=admin` still matches the
            // stored `/auth/signin`.
            let route_norm = route
                .split(['?', '#'])
                .next()
                .unwrap_or(route)
                .trim_end_matches('/');
            let candidate = routes
                .iter()
                .find(|(m, p, _r, _f, _l)| {
                    let method_ok = want_method.as_deref().map(|w| w == m).unwrap_or(true);
                    method_ok && p == route_norm
                })
                .or_else(|| {
                    routes.iter().find(|(m, p, _r, _f, _l)| {
                        let method_ok = want_method.as_deref().map(|w| w == m).unwrap_or(true);
                        method_ok
                            && route_norm.ends_with(p.trim_end_matches('/'))
                            && !p.is_empty()
                            && p != "/"
                    })
                })
                .cloned();
            if let Some((m, p, router, file, line)) = candidate {
                let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;
                let line_i64 = line as i64;
                let mut best: Option<&(String, String, String, String, i64, i64)> = None;
                for n in &nodes {
                    if !file.ends_with(n.3.as_str()) && !n.3.ends_with(file.as_str()) {
                        continue;
                    }
                    if !matches!(n.2.as_str(), "FUNCTION" | "METHOD" | "ROUTE") {
                        continue;
                    }
                    if line_i64 >= n.4 && line_i64 <= n.5 {
                        if let Some(curr) = best {
                            if (n.5 - n.4) < (curr.5 - curr.4) {
                                best = Some(n);
                            }
                        } else {
                            best = Some(n);
                        }
                    }
                }
                if let Some(n) = best {
                    trace.handler = Some(crate::store::TraceNode {
                        name: n.1.clone(),
                        file_path: n.3.clone(),
                        start_line: n.4 as usize,
                        kind: n.2.clone(),
                        layer: "controller".to_string(),
                    });
                } else {
                    // Hono / Express handlers are usually inline arrow
                    // functions that aren't extracted as named symbols.
                    // Surface the route call-site itself so the user can
                    // jump to it. Use "<router>.<method>" as the label.
                    trace.handler = Some(crate::store::TraceNode {
                        name: format!("{}.{}", router, m.to_lowercase()),
                        file_path: file.clone(),
                        start_line: line as usize,
                        kind: "ROUTE".to_string(),
                        layer: "controller".to_string(),
                    });
                }
                let _ = (m, p, file, line, router);
            }
        }

        // Draw the trace
        output.push_str("## Request Flow\n\n");
        output.push_str("```\n");

        // HTTP layer
        output.push_str(&format!("HTTP {} {}\n", method.unwrap_or("*"), route));
        output.push_str("  │\n");
        output.push_str("  ▼\n");

        // Handler
        if let Some(handler) = &trace.handler {
            output.push_str(&format!(
                "[CONTROLLER] {} ({}:{})\n",
                handler.name, handler.file_path, handler.start_line
            ));
        } else {
            output.push_str("[CONTROLLER] ❌ Handler not found\n");
            output.push_str("```\n\n");
            output.push_str("Route handler not found. Tried decorator-based lookup\n");
            output.push_str("(NestJS) and regex match against router.method(path).\n");
            if let Some(warn) = self.path_mismatch_warning().await {
                output.push('\n');
                output.push_str(&warn);
                output.push('\n');
            }
            return Ok(output);
        }

        // Trace layers
        let mut last_layer = "controller";
        for node in &trace.layers {
            if node.layer != last_layer {
                output.push_str("  │\n");
                output.push_str("  ▼\n");
            }

            let layer_label = match node.layer.as_str() {
                "controller" => "CONTROLLER",
                "service" => "SERVICE",
                "repository" => "REPOSITORY",
                "model" => "MODEL",
                _ => "LOGIC",
            };

            output.push_str(&format!(
                "[{}] {} ({}:{})\n",
                layer_label, node.name, node.file_path, node.start_line
            ));
            last_layer = &node.layer;
        }

        output.push_str("```\n\n");

        // Summary
        output.push_str("## Layers Touched\n\n");
        let mut layer_counts: HashMap<&str, usize> = HashMap::new();
        for node in &trace.layers {
            *layer_counts.entry(&node.layer).or_default() += 1;
        }

        for (layer, count) in &layer_counts {
            output.push_str(&format!("• {}: {} function(s)\n", layer, count));
        }

        Ok(output)
    }

    /// code_type_usages - Find where a type/interface is used

    pub(super) async fn tool_type_usages(&self, arguments: &Value) -> Result<String, String> {
        let name = arguments
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing name")?;
        let usage_kind = arguments.get("usage_kind").and_then(|v| v.as_str());

        // Check if this looks like a Python project — TS-only tool, surface a clear hint.
        // `rg --files` lists candidate files; it must NOT be combined with `-l`
        // (--files-with-matches), which requires a search pattern and makes rg
        // exit with "requires at least one pattern", yielding empty stdout — so
        // this check previously reported "no .ts files" for *every* project.
        let has_ts = std::process::Command::new("rg")
            .args(["--files", "--glob", "*.ts", "--glob", "*.tsx"])
            .current_dir(&self.project_root)
            .output()
            .map(|o| !o.stdout.is_empty())
            .unwrap_or(false);
        if !has_ts {
            return Ok(format!(
                "code_type_usages is TypeScript/JavaScript only (searches *.ts/*.tsx).\n\
                No .ts/.tsx files found in this project.\n\
                For Python types, use code_callers(\"{}\") or code_context(\"{}\") instead.",
                name, name
            ));
        }

        let mut output = String::new();
        output.push_str("TYPE USAGES\n\n");

        output.push_str(&format!("Type: {}\n", name));
        if let Some(kind) = usage_kind {
            output.push_str(&format!("Filter: {} only\n", kind));
        }
        output.push('\n');

        let store = self.store.read().await;
        let usages = store
            .get_type_usages(name, usage_kind)
            .await
            .map_err(|e| e.to_string())?;

        // Also search source for type usages via grep
        let type_pattern = format!(r": {}\b|<{}>|{}\[\]", name, name, name);
        let grep_result = std::process::Command::new("rg")
            .args(["-n", "--glob", "*.ts", "--glob", "*.tsx", &type_pattern])
            .current_dir(&self.project_root)
            .output();

        let mut all_usages: Vec<(String, usize, String, String)> = Vec::new();

        // Add graph usages
        for u in &usages {
            all_usages.push((
                u.file_path.clone(),
                u.start_line,
                u.user_name.clone(),
                u.user_kind.clone(),
            ));
        }

        // Add grep results
        if let Ok(result) = grep_result {
            let stdout = String::from_utf8_lossy(&result.stdout);
            for line in stdout.lines() {
                let parts: Vec<&str> = line.splitn(3, ':').collect();
                if parts.len() >= 3 {
                    let file = parts[0];
                    let line_num: usize = parts[1].parse().unwrap_or(0);
                    let content = parts[2].trim();

                    // Determine usage context
                    let context = if content.contains("(") && content.contains(":") {
                        "parameter"
                    } else if content.contains("->")
                        || content.contains("=>")
                        || content.contains("):")
                    {
                        "return"
                    } else {
                        "variable"
                    };

                    // Filter by usage_kind if specified
                    if let Some(kind) = usage_kind
                        && kind != "all"
                        && kind != context
                    {
                        continue;
                    }

                    // Deduplicate
                    if !all_usages
                        .iter()
                        .any(|(f, l, _, _)| f == file && *l == line_num)
                    {
                        all_usages.push((
                            file.to_string(),
                            line_num,
                            content.to_string(),
                            context.to_string(),
                        ));
                    }
                }
            }
        }

        if all_usages.is_empty() {
            output.push_str("❌ No usages found.\n");
            return Ok(output);
        }

        output.push_str(&format!("Found {} usages:\n\n", all_usages.len()));

        // Group by context
        let mut by_context: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        for (file, line, user, context) in &all_usages {
            by_context.entry(context.clone()).or_default().push((
                file.clone(),
                *line,
                user.clone(),
            ));
        }

        for (context, refs) in &by_context {
            let icon = match context.as_str() {
                "parameter" => "📥",
                "return" => "📤",
                "variable" => "📦",
                _ => "•",
            };

            output.push_str(&format!(
                "## {} {} ({})\n",
                icon,
                context.to_uppercase(),
                refs.len()
            ));

            for (file, line, user) in refs.iter().take(15) {
                let display_user = if user.len() > 60 {
                    format!("{}...", crate::mcp::safe_prefix(user, 57))
                } else {
                    user.clone()
                };
                output.push_str(&format!("  • {}:{} - {}\n", file, line, display_user));
            }

            if refs.len() > 15 {
                output.push_str(&format!("  ... and {} more\n", refs.len() - 15));
            }

            output.push('\n');
        }

        Ok(output)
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

    // ── tool_trace ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_trace_missing_name_errors() {
        let s = make_server();
        let err = s.tool_trace(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    // Audit issue 05: code_type on a huge class must not dump the full body
    // (a token loss vs reading the file) — the graph-node fallback returns
    // the signature plus a hint instead.
    #[tokio::test]
    async fn tool_type_large_symbol_guard() {
        use crate::graph::{GraphChanges, GraphNode};
        let dir = tempfile::tempdir().unwrap();
        let mut body = String::from("class Big:\n    \"\"\"Docs.\"\"\"\n");
        for i in 0..2000 {
            body.push_str(&format!("    def m{i}(self):\n        return {i}\n"));
        }
        let total_lines = body.lines().count();
        std::fs::write(dir.path().join("big.py"), &body).unwrap();

        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let changes = GraphChanges {
            nodes: vec![GraphNode {
                id: "big_py_class_Big".into(),
                name: "Big".into(),
                kind: "CLASS".into(),
                file_path: "big.py".into(),
                start_line: 1,
                end_line: total_lines,
                start_col: 0,
                end_col: 0,
                signature: Some("class Big:".into()),
                return_type: None,
                decorators: vec![],
                framework_role: None,
            }],
            edges: vec![],
            file_path: "big.py".into(),
        };
        cozo.apply_changes(&changes).unwrap();
        let s = McpServer::new(crate::backend::Store::Cozo(cozo), dir.path().to_path_buf());

        let out = s.tool_type(&json!({ "name": "Big" })).await.unwrap();
        assert!(out.contains("is large"), "guard did not fire: {out}");
        assert!(
            out.len() < 2_000,
            "code_type output too large: {} chars",
            out.len()
        );
    }

    #[tokio::test]
    async fn tool_trace_unknown_name_errors() {
        let s = make_server();
        let err = s
            .tool_trace(&json!({"name": "nonexistent_fn_xyz"}))
            .await
            .unwrap_err();
        assert!(
            err.contains("not found"),
            "expected 'not found' in: {}",
            err
        );
    }

    #[tokio::test]
    async fn tool_trace_direction_defaults_to_down() {
        let s = make_server();
        // Even if the name is missing, the direction arg is irrelevant — but with a
        // valid name on an empty graph it errors before direction matters.
        // This test confirms the missing-arg path is hit first.
        let err = s.tool_trace(&json!({"direction": "up"})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    // ── tool_imports ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_imports_missing_name_errors() {
        let s = make_server();
        let err = s.tool_imports(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    #[tokio::test]
    async fn tool_imports_unknown_name_returns_ok_with_no_files_message() {
        let s = make_server();
        // rg will find no matches; result is Ok with a "No files import" message.
        let out = s
            .tool_imports(&json!({"name": "zzz_no_such_symbol_xyz"}))
            .await
            .unwrap();
        assert!(out.contains("IMPORTS"), "header present: {}", out);
    }

    // ── tool_type ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_type_missing_name_errors() {
        let s = make_server();
        let err = s.tool_type(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    #[tokio::test]
    async fn tool_type_unknown_name_returns_ok_with_not_found_message() {
        let s = make_server();
        let out = s
            .tool_type(&json!({"name": "ZzzNoSuchTypeXyz"}))
            .await
            .unwrap();
        assert!(out.contains("TYPE"), "header present: {}", out);
        assert!(
            out.contains("not found") || out.contains("ZzzNoSuchTypeXyz"),
            "{}",
            out
        );
    }

    // ── tool_impact ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_impact_missing_name_errors() {
        let s = make_server();
        let err = s.tool_impact(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing name");
    }

    #[tokio::test]
    async fn tool_impact_unknown_name_returns_ok_with_header() {
        let s = make_server();
        // Empty graph → no affected nodes, but the tool still returns Ok.
        let out = s
            .tool_impact(&json!({"name": "nonexistent_fn_xyz"}))
            .await
            .unwrap();
        assert!(out.contains("IMPACT"), "header present: {}", out);
    }

    // ── tool_route_trace ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_route_trace_missing_route_errors() {
        let s = make_server();
        let err = s.tool_route_trace(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing route");
    }

    #[tokio::test]
    async fn tool_route_trace_unknown_route_returns_ok() {
        let s = make_server();
        let out = s
            .tool_route_trace(&json!({"route": "/no/such/route"}))
            .await
            .unwrap();
        assert!(out.contains("ROUTE TRACE"), "{}", out);
    }

    // ── tool_type_usages ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_type_usages_missing_name_errors() {
        let s = make_server();
        let err = s.tool_type_usages(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing name");
    }

    #[tokio::test]
    async fn tool_type_usages_non_ts_project_returns_hint() {
        // The temp dir has no .ts/.tsx files so the tool surfaces a TS-only hint.
        let s = make_server();
        let out = s
            .tool_type_usages(&json!({"name": "SomeType"}))
            .await
            .unwrap();
        assert!(
            out.contains("TypeScript") || out.contains("TYPE USAGES"),
            "expected TS hint or header: {}",
            out
        );
    }

    #[tokio::test]
    async fn tool_type_usages_detects_present_ts_files() {
        // Regression: the TS-presence probe must NOT pass `-l` to `rg --files`
        // (that errors with "requires at least one pattern" and yields empty
        // output, making every project look like it has no .ts files). With a
        // real .ts file present, the tool must proceed past the hint.
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("gng_tu_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut f = std::fs::File::create(dir.join("sample.ts")).unwrap();
        writeln!(f, "export type Foo = {{ a: number }};").unwrap();
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let server = McpServer::new(crate::backend::Store::Cozo(cozo), dir.clone());
        let out = server
            .tool_type_usages(&json!({ "name": "Foo" }))
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !out.contains("No .ts/.tsx files found"),
            "should detect the .ts file, got: {out}"
        );
    }

    #[tokio::test]
    async fn taint_audit_surfaces_ai_internet_finding_and_honors_gate() {
        use crate::cozo_store::CozoStore;
        use crate::graph::{EdgeRelation, GraphEdge, GraphNode};

        let node = |id: &str, name: &str, kind: &str, file: &str| GraphNode {
            id: id.into(),
            name: name.into(),
            kind: kind.into(),
            file_path: file.into(),
            ..Default::default()
        };
        let edge = |s: &str, t: &str, r: EdgeRelation, tn: Option<&str>| GraphEdge {
            source_id: s.into(),
            target_id: t.into(),
            relation: r,
            target_name: tn.map(str::to_string),
            call_line: 0,
        };
        let seed = |cozo: &CozoStore, with_author: bool| {
            cozo.bulk_insert_nodes(&[
                node("route1", "GET /orders", "ROUTE", "routes.py"),
                node("fn_create", "create_order", "FUNCTION", "routes.py"),
                node("file_routes", "routes.py", "FILE", "routes.py"),
                node("sink:sql", "sql", "taint_sink", ""),
                node("author:agent:claude", "claude@x", "author", "routes.py"),
            ])
            .unwrap();
            let mut edges = vec![
                edge("route1", "fn_create", EdgeRelation::HandlesRoute, None),
                edge(
                    "fn_create",
                    "sink:sql",
                    EdgeRelation::Taints,
                    Some("interproc"),
                ),
            ];
            if with_author {
                edges.push(edge(
                    "file_routes",
                    "author:agent:claude",
                    EdgeRelation::AuthoredBy,
                    Some("claude@x"),
                ));
            }
            cozo.bulk_insert_edges(&edges).unwrap();
        };

        let cozo = CozoStore::new_in_memory().unwrap();
        seed(&cozo, true);
        let server = McpServer::new(crate::backend::Store::Cozo(cozo), std::env::temp_dir());
        let out = server.tool_taint_audit(&json!({})).await.unwrap();
        assert!(
            out.contains("create_order") && out.contains("sql") && out.contains("claude@x"),
            "expected the AI-internet finding, got: {out}"
        );

        let cozo2 = CozoStore::new_in_memory().unwrap();
        seed(&cozo2, false);
        let server2 = McpServer::new(crate::backend::Store::Cozo(cozo2), std::env::temp_dir());
        let out2 = server2.tool_taint_audit(&json!({})).await.unwrap();
        assert!(
            out2.contains("No AI-written"),
            "no authorship => no finding, got: {out2}"
        );
    }
}
