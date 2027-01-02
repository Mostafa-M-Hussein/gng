use super::*;
use serde_json::{Value, json};

impl McpServer {
    pub(super) async fn tool_overview(&self) -> Result<String, String> {
        let store = self.store.read().await;
        let stats = store.get_stats().await.map_err(|e| e.to_string())?;

        // Check if graph is empty (not indexed)
        if stats.nodes == 0 {
            // Return a JSON object even for the empty case so gng_run field
            // access (e.g. `o.nodes === 0`) works instead of silently returning
            // undefined on a formatted string.
            return Ok(serde_json::json!({
                "indexed": false,
                "files": 0,
                "classes": 0,
                "functions": 0,
                "methods": 0,
                "structs": 0,
                "nodes": 0,
                "edges": 0,
                "message": "Graph is empty — run `gng watch <path>` to index the project."
            })
            .to_string());
        }

        let counts = store
            .count_nodes_by_type()
            .await
            .map_err(|e| e.to_string())?;

        let mut files = 0;
        let mut classes = 0;
        let mut functions = 0;
        let mut methods = 0;
        let mut structs = 0;

        for (node_type, count) in &counts {
            match node_type.as_str() {
                "FILE" => files += count,
                "CLASS" => classes += count,
                "FUNCTION" => functions += count,
                "METHOD" => methods += count,
                "STRUCT" => structs += count,
                _ => {}
            }
        }

        // Is semantic search actually usable? Count real rows for the model we
        // would search with. The previous check — GL_EMBED_PROVIDER being set, or
        // a .gng/embed_index.bin that this backend never writes — reported whether
        // embedding was *configured*, never whether it was *built*. It read
        // "available" over a completely empty index the moment the env var was
        // exported, which is worse than saying nothing: callers trusted it and
        // skipped code_embed_index, then got no results and no explanation.
        let embeddings_built = match crate::embeddings::create_provider() {
            Ok(p) => store
                .embedding_count(p.model_id())
                .await
                .map(|n| n > 0)
                .unwrap_or(false),
            Err(_) => false,
        };

        // Return structured JSON so that gng_run callers can do field access:
        //   const o = gng.code.overview(); if (o.nodes === 0) ...
        // The MCP protocol treats tool output as opaque strings, so this is
        // also readable as-is by human clients that render JSON.
        let mut result = serde_json::json!({
            "indexed": true,
            "files": files,
            "classes": classes,
            "functions": functions,
            "methods": methods,
            "structs": structs,
            "nodes": stats.nodes,
            "edges": stats.edges
        });
        if !embeddings_built {
            result["semantic_search"] = serde_json::json!(
                "⚠ Unavailable — run code_embed_index to enable code_semantic_search and code_similar"
            );
        }
        Ok(result.to_string())
    }

    pub(super) async fn tool_structure(&self, args: &Value) -> Result<String, String> {
        let path_filter = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let summary = args
            .get("summary")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let store = self.store.read().await;
        let nodes = store
            .query_nodes_path_contains(path_filter)
            .await
            .map_err(|e| e.to_string())?;

        let mut structure: HashMap<String, Vec<(String, String, i64, i64)>> = HashMap::new();
        let mut type_counts: HashMap<String, usize> = HashMap::new();

        for (_, name, node_type, file_path, start_line, end_line) in nodes {
            if !path_filter.is_empty() && !file_path.contains(path_filter) {
                continue;
            }
            if node_type == "FILE" || node_type == "IMPORT" {
                continue;
            }

            *type_counts.entry(node_type.clone()).or_default() += 1;

            let file_name = file_path
                .split('/')
                .next_back()
                .unwrap_or(&file_path)
                .to_string();
            structure
                .entry(file_name)
                .or_default()
                .push((name, node_type, start_line, end_line));
        }

        // Summary mode: return counts and top items only
        if summary {
            let total: usize = type_counts.values().sum();
            let mut output = format!(
                "Structure summary ({} items in {} files):\n\n",
                total,
                structure.len()
            );

            // Type breakdown
            output.push_str("Types: ");
            let mut counts: Vec<_> = type_counts.iter().collect();
            counts.sort_by(|a, b| b.1.cmp(a.1));
            let count_str: Vec<_> = counts
                .iter()
                .map(|(t, c)| format!("{} {}", c, t.to_lowercase()))
                .collect();
            output.push_str(&count_str.join(", "));
            output.push_str("\n\n");

            // Top 5 files with most items
            let mut files_by_count: Vec<_> = structure
                .iter()
                .map(|(f, items)| (f, items.len()))
                .collect();
            files_by_count.sort_by(|a, b| b.1.cmp(&a.1));

            output.push_str("Top files:\n");
            for (file, count) in files_by_count.iter().take(5) {
                output.push_str(&format!("  {} ({} items)\n", file, count));
            }

            output.push_str("\nUse code_structure without summary=true for full listing.");
            output.push_str("\nUse code_get(name) for specific function code.");

            return Ok(output);
        }

        // Full mode: detailed listing
        let mut output = String::new();
        let mut files: Vec<_> = structure.keys().collect();
        files.sort();

        for file in files.iter().take(30) {
            output.push_str(&format!("\n{}:\n", file));
            if let Some(items) = structure.get(*file) {
                for (name, node_type, start, end) in items.iter().take(20) {
                    output.push_str(&format!(
                        "  - {} ({}:{}-{})\n",
                        name,
                        node_type.to_lowercase(),
                        start,
                        end
                    ));
                }
                if items.len() > 20 {
                    output.push_str(&format!("  ... and {} more\n", items.len() - 20));
                }
            }
        }

        if structure.len() > 30 {
            output.push_str(&format!("\n... and {} more files\n", structure.len() - 30));
        }

        Ok(output)
    }

    /// Resolve a query `name` against graph nodes by priority: exact match >
    /// `::name` (qualified/method) suffix > substring. Returns the first node
    /// in the highest-priority non-empty tier. Centralised so name lookups
    /// can't regress to the old substring-first behaviour, where a short node
    /// name (e.g. a 1-char `a`) was a substring of most queries and shadowed
    /// everything — `signature("reactive")` could resolve to an unrelated `a`.
    fn resolve_node_by_name<'a>(
        nodes: &'a [(String, String, String, String, i64, i64)],
        name: &str,
    ) -> Option<&'a (String, String, String, String, i64, i64)> {
        nodes
            .iter()
            .find(|(_, n, ..)| n == name)
            .or_else(|| {
                nodes
                    .iter()
                    .find(|(_, n, ..)| n.ends_with(&format!("::{}", name)))
            })
            .or_else(|| nodes.iter().find(|(_, n, ..)| n.contains(name)))
    }

    pub(super) async fn tool_signature(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' argument")?;

        let store = self.store.read().await;
        let nodes = store
            .query_nodes_name_contains(name)
            .await
            .map_err(|e| e.to_string())?;

        // Resolve via the shared exact > `::name` suffix > substring helper.
        let found = Self::resolve_node_by_name(&nodes, name);

        if let Some((_, node_name, node_type, file_path, start_line, end_line)) = found {
            // Read just the first few lines (signature)
            let code =
                self.read_lines(file_path, *start_line as usize, (*start_line + 5) as usize)?;

            return Ok(format!(
                "{} '{}' in {}:{}-{}\n\nSignature:\n{}",
                node_type, node_name, file_path, start_line, end_line, code
            ));
        }

        Err(format!("Function/class '{}' not found", name))
    }

    pub(super) async fn tool_get_code(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' argument")?;
        let section = args
            .get("section")
            .and_then(|v| v.as_str())
            .unwrap_or("full");
        // When verbose=true, prepend the "// TYPE 'name'" comment header.
        // Default is false — keeps output tighter for editing workflows.
        let verbose = args
            .get("verbose")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let store = self.store.read().await;
        let nodes = store
            .query_nodes_name_contains(name)
            .await
            .map_err(|e| e.to_string())?;

        // Find matching node (exact > suffix > partial)
        let found = nodes
            .iter()
            .find(|(_, n, _, _, _, _)| n == name || n.ends_with(&format!("::{}", name)))
            .or_else(|| nodes.iter().find(|(_, n, _, _, _, _)| n.contains(name)));

        if let Some((_, node_name, node_type, file_path, start_line, end_line)) = found {
            let code = self.read_lines(file_path, *start_line as usize, *end_line as usize)?;

            // Token guard: code_get is meant to SAVE tokens, but a huge symbol
            // (e.g. a 600-line class) can return more than reading the file. When
            // the caller didn't ask for a specific section, fall back to the
            // signature with a hint instead of a net token loss.
            let section_explicit = args.get("section").and_then(|v| v.as_str()).is_some();
            const BIG_CHARS: usize = 32_000; // ~8k tokens
            if !section_explicit && code.len() > BIG_CHARS {
                let sig = code
                    .lines()
                    .find(|l| {
                        let src = l.split_once("| ").map(|x| x.1).unwrap_or(l);
                        !src.trim().is_empty()
                    })
                    .unwrap_or("")
                    .to_string();
                return Ok(format!(
                    "{} is large (~{}k tokens) — showing its signature to avoid a token loss vs reading the file. Pass section=\"full\" for the whole body, or section=\"code\" for the body with docstrings/comments stripped.\n\n{}",
                    name,
                    code.len() / 4000,
                    sig
                ));
            }
            let content = match section {
                "signature" => {
                    // Return only the first non-blank source line.
                    // read_lines() formats as "{n:4} | {source}", so we must check
                    // the content after the "| " separator, not the whole line.
                    code.lines()
                        .find(|l| {
                            let src = l.split_once("| ").map(|x| x.1).unwrap_or(l);
                            !src.trim().is_empty()
                        })
                        .unwrap_or("")
                        .to_string()
                }
                "body" => {
                    // Skip signature lines and opening brace, return inner body
                    let lines: Vec<&str> = code.lines().collect();
                    let mut start = 0;
                    // Find opening brace
                    for (i, line) in lines.iter().enumerate() {
                        if line.contains('{') {
                            start = i + 1;
                            break;
                        }
                    }
                    // Skip closing brace at end
                    let end = if lines.last().map(|l| l.trim()) == Some("}") {
                        lines.len() - 1
                    } else {
                        lines.len()
                    };
                    if start < end {
                        lines[start..end].join("\n")
                    } else {
                        lines[1..].join("\n") // fallback: skip first line
                    }
                }
                // Docstring-heavy symbols (common in Python) are mostly prose;
                // "code" strips docstrings + comments for a much cheaper read.
                "code" => Self::strip_docstrings_and_comments(&code),
                _ => code, // "full" or anything else
            };

            if verbose {
                Ok(format!(
                    "// {} '{}'\n// File: {}:{}-{}\n\n{}",
                    node_type, node_name, file_path, start_line, end_line, content
                ))
            } else {
                Ok(format!(
                    "// File: {}:{}-{}\n\n{}",
                    file_path, start_line, end_line, content
                ))
            }
        } else {
            // Soft result, not a protocol error: agents recover better from a
            // text answer with a next step than from a JSON-RPC -32603.
            Ok(format!(
                "'{}' not found in codebase. Try code_search(query=\"{}\") to resolve the exact symbol name.",
                name, name
            ))
        }
    }

    pub(super) async fn tool_context(&self, args: &Value) -> Result<String, String> {
        // Validate name argument exists
        let _name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' argument")?;
        // Depth is accepted but only 1 level is currently implemented
        let _depth = args
            .get("depth")
            .and_then(|v| v.as_i64())
            .unwrap_or(1)
            .min(3) as usize;
        let compact = args
            .get("compact")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Get the main function code (signature-only in compact mode)
        let main_code = if compact {
            let compact_args = json!({"name": _name, "section": "signature"});
            self.tool_get_code(&compact_args).await?
        } else {
            self.tool_get_code(args).await?
        };

        // Get callers and callees
        let callers = self.tool_callers(args).await.unwrap_or_default();
        let callees = self.tool_callees(args).await.unwrap_or_default();

        // In compact mode, trim callers/callees to just the list (no code)
        let (callers_out, callees_out) = if compact {
            // Callers/callees already return names with locations — keep as-is
            // They don't include full code, just references
            (callers, callees)
        } else {
            (callers, callees)
        };

        // Surface linked knowledge
        let store = self.store.read().await;
        let knowledge = store.knowledge_for_symbol(_name).await.unwrap_or_default();
        let knowledge_section = if knowledge.is_empty() {
            String::new()
        } else {
            let mut k_out = String::from("\n\n--- Knowledge ---\n");
            for k in &knowledge {
                k_out.push_str(&format!("[{}] {}\n", k.subject, k.note));
            }
            k_out
        };

        // Surface smelted insights (tier 1 only)
        let insights = store.insights_for_symbol(_name).await.unwrap_or_default();
        let insights_section = if insights.is_empty() {
            String::new()
        } else {
            let mut i_out = String::from("\n\n--- Smelted Insights ---\n");
            for i in &insights {
                i_out.push_str(&format!(
                    "({}) --[{}]--> ({})  conf={:.2}\n",
                    i.subject, i.predicate, i.object, i.confidence
                ));
            }
            i_out
        };

        // Surface biography narrative if one has been synthesized.
        // Synthesis keys function biographies by the graph node id (not "fn:<name>"),
        // so resolve name → node id before looking up the biography.
        let biography_section = {
            match Self::resolve_function_biography(&store, _name).await {
                Some(b) => format!(
                    "\n\n--- Biography ---\n{}\n(model: {}, updated: {})",
                    b.bio_text, b.bio_model, b.bio_updated_at
                ),
                None => String::new(),
            }
        };

        let mode_label = if compact { " (compact)" } else { "" };
        Ok(format!(
            "{}\n\n--- Called by{} ---\n{}\n\n--- Calls{} ---\n{}{}{}{}",
            main_code,
            mode_label,
            callers_out,
            mode_label,
            callees_out,
            knowledge_section,
            insights_section,
            biography_section
        ))
    }

    /// `code_biography` — retrieve the stored narrative biography for a code
    /// entity. Always project-scoped: reads only from this MCP server's graph.
    pub(super) async fn tool_biography(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' argument")?;
        let level = args
            .get("level")
            .and_then(|v| v.as_str())
            .unwrap_or("function");

        // Validate level.
        if !matches!(level, "function" | "file" | "module") {
            return Err(format!(
                "Invalid level '{}'. Must be one of: function, file, module",
                level
            ));
        }

        let store = self.store.read().await;

        // For functions, synthesis keys biographies by the graph node id (e.g.
        // `src_lib_rs_function_median`), not by `fn:<name>`. Resolve via the
        // symbol table so we find the correct row regardless of the id scheme.
        // For file/module levels the entity_id is the path string as-is.
        if level == "function" {
            match Self::resolve_function_biography(&store, name).await {
                Some(bio) => {
                    return Ok(format!(
                        "Biography for `{}` ({})\n\nModel: {}\nUpdated: {}\n\n{}",
                        name, level, bio.bio_model, bio.bio_updated_at, bio.bio_text
                    ));
                }
                None => {
                    return Ok(format!(
                        "No biography synthesized yet for `{}` ({}).\n\
                         Run `gng synthesize` to generate biographies.",
                        name, level
                    ));
                }
            }
        }

        // file / module levels: entity_id is the path string directly.
        let entity_id = name.to_string();
        match store.get_biography(&entity_id, level).await {
            Ok(Some(bio)) if !bio.bio_text.is_empty() => Ok(format!(
                "Biography for `{}` ({})\n\nModel: {}\nUpdated: {}\n\n{}",
                name, level, bio.bio_model, bio.bio_updated_at, bio.bio_text
            )),
            Ok(Some(_)) => Ok(format!(
                "No biography narrative synthesized yet for `{}` ({}).\n\
                 Run `gng synthesize` to generate biographies.",
                name, level
            )),
            Ok(None) => Ok(format!(
                "No biography synthesized yet for `{}` ({}).\n\
                 Run `gng synthesize` to generate biographies.",
                name, level
            )),
            Err(e) => Err(format!("biography lookup failed: {}", e)),
        }
    }

    /// Resolve a function `name` to its synthesized biography. Synthesis keys
    /// function biographies by the graph node id (unique, collision-safe),
    /// not by `fn:<name>` — so resolve name → node id here.
    async fn resolve_function_biography(
        store: &crate::backend::Store,
        name: &str,
    ) -> Option<crate::backend::Biography> {
        let symbols = store.query_symbols_for_embedding().await.ok()?;
        for (id, sym_name, _kind, _file, _sig) in &symbols {
            if sym_name == name
                && let Ok(Some(bio)) = store.get_biography(id, "function").await
                && !bio.bio_text.is_empty()
            {
                return Some(bio);
            }
        }
        None
    }

    pub(super) async fn tool_search(&self, args: &Value) -> Result<String, String> {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'query' argument")?;
        let query_lower = query.to_lowercase();
        let type_filter = args.get("type").and_then(|v| v.as_str()).unwrap_or("all");
        let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(15) as usize;

        let store = self.store.read().await;
        let nodes = store
            .query_nodes_name_contains_ignore_case(query)
            .await
            .map_err(|e| e.to_string())?;

        // Collect matches with scores for ranking
        let mut scored: Vec<(i32, String)> = Vec::new();

        for (_, name, node_type, file_path, start_line, _) in nodes {
            let name_lower = name.to_lowercase();
            if !name_lower.contains(&query_lower) {
                continue;
            }

            let type_lower = node_type.to_lowercase();
            if type_filter != "all" && type_lower != type_filter {
                continue;
            }

            if node_type == "FILE" || node_type == "IMPORT" {
                continue;
            }

            // Score: exact match > starts with > contains
            let score = if name_lower == query_lower {
                100 // Exact match
            } else if name_lower.starts_with(&query_lower) {
                50 // Starts with
            } else {
                10 // Contains
            };

            let file_name = file_path.split('/').next_back().unwrap_or(&file_path);
            scored.push((
                score,
                format!("{} ({}) {}:{}", name, type_lower, file_name, start_line),
            ));
        }

        // Sort by score descending
        scored.sort_by(|a, b| b.0.cmp(&a.0));

        if scored.is_empty() {
            Ok(format!("No matches for '{}'", query))
        } else {
            let total = scored.len();
            let results: Vec<_> = scored.into_iter().take(limit).map(|(_, s)| s).collect();
            let mut output = format!("Found {} matches for '{}':\n", total, query);
            for r in &results {
                output.push_str(&format!("  {}\n", r));
            }
            if total > limit {
                output.push_str(&format!(
                    "... {} more (use limit param to see more)\n",
                    total - limit
                ));
            }
            Ok(output)
        }
    }

    pub(super) async fn tool_callers(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' argument")?;

        let file_hint = args.get("file").and_then(|v| v.as_str()).unwrap_or("");
        self.ensure_call_graph_cache().await?;
        let cache = self.call_graph_cache.read().await;
        let mut callers: Vec<(String, String, i64, i64)> = {
            let mut seen = std::collections::HashSet::new();
            cache
                .as_ref()
                .map(|c| {
                    c.callers
                        .iter()
                        .filter(|((n, f), _)| n == name && call_graph_file_matches(f, file_hint))
                        .flat_map(|(_, v)| v.iter().cloned())
                        .filter(|(n, f, l, cl)| seen.insert((n.clone(), f.clone(), *l, *cl)))
                        .collect()
                })
                .unwrap_or_default()
        };
        if callers.is_empty() {
            // Cache miss (stale right after a project switch, or a build that didn't
            // capture every edge): fall back to the live store query that code_trace
            // also uses, so we never report "no callers" when CALLS edges exist.
            let store = self.store.read().await;
            if let Ok(live) = store.get_callers_with_locations(name).await {
                let mut seen = std::collections::HashSet::new();
                callers = live
                    .into_iter()
                    .filter(|(n, f, l, cl)| seen.insert((n.clone(), f.clone(), *l, *cl)))
                    .collect();
            }
        }

        // Look up the target function's own file and line range so we can
        // filter out self-referential entries (recursive calls and lambdas
        // nested inside the same function body).
        let (target_file, _target_start, _target_end) = {
            let store = self.store.read().await;
            if let Ok(nodes) = store.query_all_nodes().await {
                nodes
                    .into_iter()
                    .find(|(_, n, _, _, _, _)| n == name)
                    .map(|(_, _, _, f, sl, el)| (f, sl, el))
                    .unwrap_or_default()
            } else {
                (String::new(), 0, 0)
            }
        };

        let mut omitted = 0usize;
        let filtered: Vec<&(String, String, i64, i64)> = callers
            .iter()
            .filter(|(n, f, _l, _cl)| {
                // Drop exact name match (direct recursive self-call).
                if n == name {
                    omitted += 1;
                    return false;
                }
                // Drop callers from the same file as the target definition.
                // Intra-file callers are trivially found by grepping the file;
                // cross-file callers are what navigation actually needs.
                // This also subsumes nested-function / lambda filtering.
                if !target_file.is_empty() && !f.is_empty() {
                    let same_file = f.ends_with(&target_file) || target_file.ends_with(f.as_str());
                    if same_file {
                        omitted += 1;
                        return false;
                    }
                }
                // Drop test files — callers from *.test.ts / *.spec.ts / /test/ are
                // almost never what a caller-query intends; they inflate results and
                // never appear in expected-caller ground truth.
                let is_test = f.ends_with(".test.ts")
                    || f.ends_with(".test.tsx")
                    || f.ends_with(".test.js")
                    || f.ends_with(".test.jsx")
                    || f.ends_with(".spec.ts")
                    || f.ends_with(".spec.tsx")
                    || f.ends_with(".spec.js")
                    || f.ends_with(".spec.jsx")
                    || f.contains("/test/")
                    || f.contains("/tests/")
                    || f.contains("/__tests__/");
                if is_test {
                    omitted += 1;
                    return false;
                }
                true
            })
            .collect();

        if filtered.is_empty() && omitted == 0 {
            Ok(format!("No callers found for '{}'", name))
        } else if filtered.is_empty() {
            Ok(format!(
                "No external callers found for '{}' ({} self/same-file caller{} omitted).",
                name,
                omitted,
                if omitted == 1 { "" } else { "s" }
            ))
        } else {
            let body = filtered
                .iter()
                .map(|(n, f, l, cl)| {
                    // call-site line is the precise location of the invocation;
                    // l is the caller's definition line. Show both when call_line
                    // is known (≥ 1), fall back to definition line when not.
                    if f.is_empty() {
                        format!("- {}", n)
                    } else if *cl > 0 {
                        format!("- {} ({}:{} → calls at :{})", n, f, l, cl)
                    } else {
                        format!("- {} ({}:{})", n, f, l)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            let suffix = if omitted > 0 {
                format!(
                    "\n({} self/same-file caller{} omitted)",
                    omitted,
                    if omitted == 1 { "" } else { "s" }
                )
            } else {
                String::new()
            };
            Ok(format!(
                "Functions that call '{}':\n{}{}",
                name, body, suffix
            ))
        }
    }

    pub(super) async fn tool_callees(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' argument")?;
        let file_hint = args.get("file").and_then(|v| v.as_str()).unwrap_or("");
        let include_external = args
            .get("include_external")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        self.ensure_call_graph_cache().await?;
        let cache = self.call_graph_cache.read().await;
        let mut callees: Vec<(String, String, i64, i64)> = {
            let mut seen = std::collections::HashSet::new();
            cache
                .as_ref()
                .map(|c| {
                    c.callees
                        .iter()
                        .filter(|((n, f), _)| n == name && call_graph_file_matches(f, file_hint))
                        .flat_map(|(_, v)| v.iter().cloned())
                        .filter(|(n, f, l, cl)| seen.insert((n.clone(), f.clone(), *l, *cl)))
                        .collect()
                })
                .unwrap_or_default()
        };

        let caller_file = {
            let store = self.store.read().await;
            if let Ok(nodes) = store.query_all_nodes().await {
                nodes
                    .into_iter()
                    .find(|(_, n, _, _, _, _)| n == name)
                    .map(|(_, _, _, f, _, _)| f)
                    .unwrap_or_default()
            } else {
                String::new()
            }
        };

        let mut omitted = 0usize;
        if !include_external {
            callees.retain(|(n, f, _, _)| {
                if !f.is_empty() {
                    return true;
                }
                if is_external_callee(n) {
                    omitted += 1;
                    return false;
                }
                true
            });
        }

        callees.sort_by_key(|(_, f, _, _)| {
            if f.is_empty() {
                2u8
            } else if !caller_file.is_empty()
                && (f.ends_with(&caller_file) || caller_file.ends_with(f.as_str()))
            {
                0u8
            } else {
                1u8
            }
        });

        if callees.is_empty() {
            if omitted > 0 {
                Ok(format!(
                    "'{}' has no internal callees ({} external call{} hidden; use include_external=true to show)",
                    name,
                    omitted,
                    if omitted == 1 { "" } else { "s" }
                ))
            } else {
                Ok(format!("'{}' doesn't call any tracked functions", name))
            }
        } else {
            let body = callees
                .iter()
                .map(|(n, f, l, cl)| {
                    // l = callee's definition line; cl = the call site INSIDE the
                    // caller's body where this callee is invoked.
                    if f.is_empty() {
                        if *cl > 0 {
                            format!("- {} (called at :{})", n, cl)
                        } else {
                            format!("- {}", n)
                        }
                    } else if *cl > 0 {
                        format!("- {} ({}:{} ← called at :{})", n, f, l, cl)
                    } else {
                        format!("- {} ({}:{})", n, f, l)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            let suffix = if omitted > 0 {
                format!(
                    "\n({} external call{} hidden; use include_external=true to show)",
                    omitted,
                    if omitted == 1 { "" } else { "s" }
                )
            } else {
                String::new()
            };
            Ok(format!(
                "Functions called by '{}':\n{}{}",
                name, body, suffix
            ))
        }
    }

    pub(super) async fn tool_error_context(&self, args: &Value) -> Result<String, String> {
        let file = args
            .get("file")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'file' argument")?;
        let line = args
            .get("line")
            .and_then(|v| v.as_i64())
            .ok_or("Missing 'line' argument")? as usize;

        // Read surrounding code (10 lines before and after)
        let start = line.saturating_sub(10);
        let end = line + 10;

        let full_path = if file.starts_with('/') {
            PathBuf::from(file)
        } else {
            self.project_root.join(file)
        };

        let code = self.read_lines(&full_path.to_string_lossy(), start, end)?;

        // Find which function contains this line
        let store = self.store.read().await;
        let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;

        let mut containing_function = None;
        for (_, name, node_type, node_file, start_line, end_line) in &nodes {
            if node_file.contains(file)
                && (*start_line as usize) <= line
                && (*end_line as usize) >= line
                && node_type != "FILE"
            {
                containing_function = Some((name.clone(), node_type.clone()));
                break;
            }
        }

        let mut output = format!("Error context for {}:{}\n\n", file, line);

        if let Some((func_name, func_type)) = containing_function {
            output.push_str(&format!(
                "Inside {} '{}'\n\n",
                func_type.to_lowercase(),
                func_name
            ));
        }

        output.push_str(&format!("Code around line {}:\n```\n{}\n```", line, code));

        Ok(output)
    }

    /// Strip docstrings and comments from code formatted by `read_lines`
    /// ("{n:4} | {src}"). Heuristic and language-agnostic: removes Python
    /// triple-quoted docstring blocks, full-line `#` / `//` comments, and
    /// `/* ... */` blocks. Keeps line-number prefixes of surviving lines.
    pub(super) fn strip_docstrings_and_comments(code: &str) -> String {
        let mut out: Vec<&str> = Vec::new();
        let mut in_triple: Option<&'static str> = None;
        let mut in_block_comment = false;
        for line in code.lines() {
            let src = line.split_once("| ").map(|x| x.1).unwrap_or(line);
            let trimmed = src.trim();
            if let Some(q) = in_triple {
                if trimmed.contains(q) {
                    in_triple = None;
                }
                continue;
            }
            if in_block_comment {
                if trimmed.contains("*/") {
                    in_block_comment = false;
                }
                continue;
            }
            // Python docstring opener: an expression-statement string — the
            // line *starts* with a triple quote (not an assignment or call).
            if trimmed.starts_with("\"\"\"") || trimmed.starts_with("'''") {
                let q = if trimmed.starts_with("\"\"\"") {
                    "\"\"\""
                } else {
                    "'''"
                };
                // Single-line docstring closes on the same line.
                if !trimmed[3..].contains(q) {
                    in_triple = Some(q);
                }
                continue;
            }
            if trimmed.starts_with('#') || trimmed.starts_with("//") {
                continue;
            }
            if trimmed.starts_with("/*") {
                if !trimmed.contains("*/") {
                    in_block_comment = true;
                }
                continue;
            }
            out.push(line);
        }
        out.join("\n")
    }

    pub(super) fn read_lines(
        &self,
        file_path: &str,
        start: usize,
        end: usize,
    ) -> Result<String, String> {
        let full_path = if file_path.starts_with('/') {
            PathBuf::from(file_path)
        } else {
            self.project_root.join(file_path)
        };

        let content = std::fs::read_to_string(&full_path)
            .map_err(|e| format!("Failed to read {}: {}", full_path.display(), e))?;

        let lines: Vec<&str> = content.lines().collect();
        let start = start.saturating_sub(1).min(lines.len());
        let end = end.min(lines.len());

        let selected: Vec<String> = lines[start..end]
            .iter()
            .enumerate()
            .map(|(i, line)| format!("{:4} | {}", start + i + 1, line))
            .collect();

        Ok(selected.join("\n"))
    }

    pub(super) async fn tool_grep(&self, args: &Value) -> Result<String, String> {
        use std::process::Command;

        let pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'pattern' argument")?;
        let path_filter = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let context = args.get("context").and_then(|v| v.as_i64()).unwrap_or(2) as usize;
        let ranked = args.get("ranked").and_then(|v| v.as_bool()).unwrap_or(true); // Default to ranked results
        let max_results = args
            .get("max_results")
            .and_then(|v| v.as_i64())
            .unwrap_or(20) as usize;
        let kind_filter = args
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("all")
            .to_string();

        // Ranking lists only the matching lines, so don't ask for context there:
        // every line that comes back is then a match, and nothing has to guess.
        let context = if ranked { 0 } else { context };

        // A path that exists is searched directly. Anything else is treated as
        // a fragment of a path; a glob alone misses folders such as `src/inner`.
        let relative = std::path::Path::new(path_filter);
        let inside_project = relative
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        let direct =
            !path_filter.is_empty() && inside_project && self.project_root.join(relative).exists();
        let (target, fragment) = if direct {
            (self.project_root.join(relative), "")
        } else {
            (self.project_root.clone(), path_filter)
        };

        // Use ripgrep if available, fallback to grep
        let (cmd, args_vec) = if Command::new("rg").arg("--version").output().is_ok() {
            let mut args = vec![
                "-n".to_string(), // line numbers
                "-H".to_string(), // file name, also when searching one file
                "--color=never".to_string(),
                "-C".to_string(),
                context.to_string(),           // context lines
                "--max-count=100".to_string(), // get more for ranking
                "-e".to_string(),
                pattern.to_string(),
            ];
            if !fragment.is_empty() {
                args.push("-g".to_string());
                // A glob containing `/` is anchored unless it starts with `**/`.
                args.push(if fragment.contains('/') {
                    format!("**/*{}*", fragment)
                } else {
                    format!("*{}*", fragment)
                });
            }
            args.push(target.to_string_lossy().to_string());
            ("rg", args)
        } else {
            let mut args = vec![
                "-ErnH".to_string(),      // extended regex, recursive, line numbers, file name
                format!("-C{}", context), // context lines
                "-m100".to_string(),      // get more for ranking
                "-e".to_string(),
                pattern.to_string(),
            ];
            if !fragment.is_empty() {
                args.push("--include".to_string());
                args.push(format!("*{}*", fragment));
            }
            args.push(target.to_string_lossy().to_string());
            ("grep", args)
        };

        let output = Command::new(cmd)
            .args(&args_vec)
            .output()
            .map_err(|e| format!("Failed to run {}: {}", cmd, e))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let result = stdout.trim();

        // Both ripgrep and grep use exit code 2 for "an error occurred"
        // (e.g. an invalid regex), 1 for "no match", 0 for "match found".
        // Without this check, an invalid pattern writes its diagnostic to
        // stderr, leaves stdout empty, and is silently reported as
        // "No matches found" — hiding the real problem from the caller.
        if output.status.code() == Some(2) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(format!(
                "Invalid search pattern '{}': {}",
                pattern,
                if detail.is_empty() {
                    "the regex engine rejected the pattern (check for unbalanced parentheses or stray escapes)"
                } else {
                    detail
                }
            ));
        }

        if result.is_empty() {
            return Ok(format!("No matches found for pattern '{}'", pattern));
        }

        // Trim paths to be relative
        let project_prefix = self.project_root.to_string_lossy();
        let cleaned = result.replace(&*project_prefix, ".");

        if !ranked {
            // Unranked: return first max_results lines
            let lines: Vec<&str> = cleaned.lines().take(max_results * 3).collect(); // ~3 lines per match with context
            return Ok(format!(
                "Found matches for '{}' (max {}):\n\n{}{}",
                pattern,
                max_results,
                lines.join("\n"),
                if lines.len() >= max_results * 3 {
                    "\n... (truncated)"
                } else {
                    ""
                }
            ));
        }

        // Ranked results: parse and score matches
        let mut matches = self.rank_grep_results(&cleaned, pattern);

        // Apply kind filter after ranking (match_type is set by rank_grep_results).
        if kind_filter != "all" {
            let def_types = [
                "fn def",
                "def",
                "class",
                "struct",
                "interface",
                "type",
                "var",
            ];
            matches.retain(|m| {
                let is_def = def_types.contains(&m.match_type.as_str());
                match kind_filter.as_str() {
                    "def" => is_def,
                    "usage" => !is_def,
                    _ => true,
                }
            });
        }

        if matches.is_empty() {
            Ok(format!("No matches found for pattern '{}'", pattern))
        } else {
            let total = matches.len();
            let top_matches: Vec<_> = matches.into_iter().take(max_results).collect();

            let mut output = format!(
                "Found {} matches for '{}' (showing top {}):\n\n",
                total,
                pattern,
                top_matches.len()
            );

            for (i, m) in top_matches.iter().enumerate() {
                output.push_str(&format!(
                    "{}. [{}] {}:{}\n",
                    i + 1,
                    m.match_type,
                    m.file,
                    m.line
                ));
                output.push_str(&format!("   {}\n\n", m.content.trim()));
            }

            Ok(output)
        }
    }

    /// Rank grep results by relevance

    pub(super) fn rank_grep_results(&self, output: &str, pattern: &str) -> Vec<GrepMatch> {
        let mut matches: Vec<GrepMatch> = Vec::new();
        let word = regex::Regex::new(&format!(r"\b(?:{})\b", pattern)).ok();

        // Every line is a match (`file:line:content`): the search engine has
        // already applied the pattern, which may be a regex.
        for line in output.lines() {
            // Skip context separator lines
            if line == "--" {
                continue;
            }

            // Parse file:line:content
            let parts: Vec<&str> = line.splitn(3, ':').collect();
            if parts.len() < 3 {
                continue;
            }

            let file = parts[0].to_string();
            let line_num = parts[1].parse::<u32>().unwrap_or(0);
            let content = parts[2].to_string();

            // Calculate score
            let mut score = 0i32;

            // Exact case match: +20
            if content.contains(pattern) {
                score += 20;
            }

            // Word boundary match: +15
            if word.as_ref().is_some_and(|re| re.is_match(&content)) {
                score += 15;
            }

            // Definition patterns: +30
            let match_type = if content.contains("fn ") {
                score += 30;
                "fn def"
            } else if content.contains("def ") {
                score += 30;
                "def"
            } else if content.contains("class ") {
                score += 30;
                "class"
            } else if content.contains("struct ") {
                score += 30;
                "struct"
            } else if content.contains("interface ") {
                score += 25;
                "interface"
            } else if content.contains("type ") {
                score += 20;
                "type"
            } else if content.contains("const ")
                || content.contains("let ")
                || content.contains("var ")
            {
                score += 10;
                "var"
            } else if content.contains("import ") || content.contains("use ") {
                score += 5;
                "import"
            } else {
                "usage"
            };

            // Shorter lines are often more relevant (definitions vs long statements)
            if content.len() < 80 {
                score += 5;
            }

            matches.push(GrepMatch {
                file,
                line: line_num,
                content,
                match_type: match_type.to_string(),
                score,
            });
        }

        // Sort by score descending
        matches.sort_by(|a, b| b.score.cmp(&a.score));

        matches
    }

    pub(super) async fn tool_files(&self, args: &Value) -> Result<String, String> {
        let path_filter = args.get("path").and_then(|v| v.as_str()).unwrap_or("");

        let language_filter = args.get("language").and_then(|v| v.as_str());

        let mut use_cache = args.get("fast").and_then(|v| v.as_bool()).unwrap_or(true);

        let offset = args.get("offset").and_then(|v| v.as_i64()).unwrap_or(0) as usize;
        let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(50) as usize;

        // Fast path: use structure cache (doesn't have function counts)
        // The fast cache is built at startup and isn't refreshed by the
        // incremental watcher, so it can read empty even though the graph
        // is fully indexed. Detect that and fall back to the slow path.
        if use_cache {
            let st = self.cache.get_stats().await;
            if st.total_files == 0 {
                let live = self
                    .store
                    .read()
                    .await
                    .get_indexed_files()
                    .await
                    .map(|p| p.len())
                    .unwrap_or(0);
                if live > 0 {
                    use_cache = false;
                }
            }
        }
        if use_cache {
            let stats = self.cache.get_stats().await;
            let files = if let Some(lang) = language_filter {
                self.cache.get_files_by_language(lang).await
            } else {
                self.cache.get_files().await
            };

            // The cache `is_indexed` flag is set by `mark_indexed` during a
            // full reindex; lazy reindexes (no-op when blake3 hashes match)
            // skip that step, so the flag stays false even though the graph
            // has nodes for those files. Reconcile by asking the store which
            // files actually have data — that's the source of truth.
            let indexed_count = match self.store.read().await.get_indexed_files().await {
                Ok(paths) => paths.len(),
                Err(_) => stats.indexed_files,
            };

            let filtered: Vec<_> = files
                .into_iter()
                .filter(|f| path_filter.is_empty() || f.path.contains(path_filter))
                .collect();

            if filtered.is_empty() {
                return Ok(format!(
                    "No files found (cache has {} total files, {} indexed)",
                    stats.total_files, indexed_count
                ));
            }

            let total = filtered.len();
            let page: Vec<_> = filtered.into_iter().skip(offset).take(limit).collect();

            let mut output = format!(
                "Files ({} of {} total, {} indexed, showing {}-{}):\n\n",
                total,
                stats.total_files,
                indexed_count,
                offset + 1,
                offset + page.len()
            );

            for file in &page {
                let rel_path = file
                    .path
                    .strip_prefix(self.project_root.to_string_lossy().as_ref())
                    .unwrap_or(&file.path)
                    .trim_start_matches('/');
                let indexed = if file.is_indexed { "✓" } else { " " };
                output.push_str(&format!("  {} {} [{}]\n", indexed, rel_path, file.language));
            }

            if offset + page.len() < total {
                output.push_str(&format!(
                    "\n... {} more files (use offset={} to see next page)\n",
                    total - offset - page.len(),
                    offset + limit
                ));
            }

            return Ok(output);
        }

        // Slow path: query graph database (has function counts)
        let store = self.store.read().await;
        let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;

        let mut files: Vec<(String, i32, i32)> = Vec::new(); // (path, functions, classes)

        for (_, _, node_type, file_path, _, _) in &nodes {
            if node_type != "FILE" {
                continue;
            }
            if !path_filter.is_empty() && !file_path.contains(path_filter) {
                continue;
            }
            files.push((file_path.clone(), 0, 0));
        }

        // Count functions and classes per file
        for (_, _, node_type, file_path, _, _) in &nodes {
            for (f_path, funcs, classes) in &mut files {
                if f_path == file_path {
                    match node_type.as_str() {
                        "FUNCTION" | "METHOD" => *funcs += 1,
                        "CLASS" | "STRUCT" => *classes += 1,
                        _ => {}
                    }
                }
            }
        }

        if files.is_empty() {
            Ok("No indexed files found".to_string())
        } else {
            let mut output = format!("Indexed files ({}):\n\n", files.len());
            for (path, funcs, classes) in files {
                let rel_path = path
                    .strip_prefix(self.project_root.to_string_lossy().as_ref())
                    .unwrap_or(&path)
                    .trim_start_matches('/');
                output.push_str(&format!(
                    "  {} ({} functions, {} classes)\n",
                    rel_path, funcs, classes
                ));
            }
            Ok(output)
        }
    }

    pub(super) async fn tool_projects(&self) -> Result<String, String> {
        let registry = ProjectRegistry::load().await.map_err(|e| e.to_string())?;

        if registry.projects.is_empty() {
            return Ok("No projects registered.\n\nRun 'gng init .' in a project directory to register it.".to_string());
        }

        let mut output = String::from("Registered projects:\n\n");
        for (i, project) in registry.projects.iter().enumerate() {
            output.push_str(&format!(
                "  [{:>2}] {} ({})\n       Graph: {}\n\n",
                i + 1,
                project.name,
                project.path.display(),
                project.graph_name
            ));
        }
        output.push_str("Use code_switch_project with name or index to switch.");
        Ok(output)
    }

    pub(super) async fn tool_switch_project(&self, args: &Value) -> Result<String, String> {
        let query = args
            .get("project")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'project' parameter")?;

        let registry = ProjectRegistry::load().await.map_err(|e| e.to_string())?;

        // Find project by name, graph_name, or index
        let project = registry.find(query).ok_or_else(|| {
            format!(
                "Project '{}' not found. Use code_projects to see available projects.",
                query
            )
        })?;

        // Create new config for the project
        let config = Config {
            watch_path: project.path.clone(),
            redis_host: "localhost".to_string(),
            redis_port: project.redis_port,
            graph_name: project.graph_name.clone(),
            flush_interval_ms: 100,
            exclude_patterns: vec![],
        };

        // Create new store for the project. Respect the project's backend setting
        // when switching — if user created it with cozo, stay on cozo.
        let project_config = crate::project::ProjectConfig::load_or_create(&project.path)
            .await
            .map_err(|e| format!("Failed to load project config: {}", e))?;
        let new_store = crate::backend::open_store(&project_config.backend, &project.path, &config)
            .await
            .map_err(|e| format!("Failed to open project graph: {}", e))?;

        // Update the shared store
        {
            let mut store = self.store.write().await;
            *store = new_store;
        }

        // Invalidate the call-graph cache on project switch: it is validated only
        // against watcher::graph_generation(), which does not change when the active
        // project is swapped, so a stale cache from the previous project would be
        // served to code_callers / code_impact (code_trace queries the store live and
        // stays correct) — yielding empty/incorrect caller results after a switch.
        {
            let mut cgc = self.call_graph_cache.write().await;
            *cgc = None;
        }
        {
            let mut ag = self.active_graph_id.write().await;
            *ag = Some(project.graph_name.clone());
        }

        // Set the cross-project safety lock if the new graph points at a
        // different filesystem root than where this MCP server was started.
        // Destructive tools (apply_batch, rename_symbol, exec, build, ...) will
        // refuse while the lock is held — they'd write to the wrong tree.
        let same_root = std::fs::canonicalize(&project.path)
            .ok()
            .zip(std::fs::canonicalize(&self.project_root).ok())
            .map(|(a, b)| a == b)
            .unwrap_or(project.path == self.project_root);
        self.cross_project_lock.store(!same_root, Ordering::Relaxed);

        info!(
            "Switched to project: {} ({})",
            project.name, project.graph_name
        );

        // Get stats for the new project
        let store = self.store.read().await;
        let stats = store.get_stats().await.map_err(|e| e.to_string())?;

        let lock_warning = if !same_root {
            format!(
                "\n\n⚠️  Read-only mode: filesystem root stays at {} until you \
                 switch back or restart `gng mcp -p {}`. Destructive tools \
                 (apply_batch, rename_symbol, exec, build, test, lint, \
                 safe_move, embed_index, doc_index) are disabled to prevent \
                 cross-project writes.",
                self.project_root.display(),
                project.path.display(),
            )
        } else {
            String::new()
        };

        Ok(format!(
            "✓ Switched to: {}\n  Path: {}\n  Graph: {}\n  Nodes: {}, Edges: {}{}",
            project.name,
            project.path.display(),
            project.graph_name,
            stats.nodes,
            stats.edges,
            lock_warning,
        ))
    }

    // ==================== Deliberation Tools ====================

    /// .gng/deliberation/<sid>.json — survives MCP server restarts so the
    /// inspector CLI's "fresh process per call" mode (and any host that does
    /// the same) can resume a session by id.

    pub(super) async fn tool_quick(&self, args: &Value) -> Result<String, String> {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'query' parameter")?
            .to_string();

        // Lowercase ONLY for query-type detection (keyword matching like
        // "who calls"). The original case must be preserved for symbol
        // extraction below — otherwise a camelCase symbol such as
        // `generateAuthTokens` gets lowercased to `generateauthtokens` and the
        // case-sensitive callers/callees/get lookups miss.
        let query_lc = query.to_lowercase();

        // Detect query type and route appropriately
        let query_type = self.detect_query_type(&query_lc);

        match query_type.as_str() {
            "callers" => {
                // Extract function name from query like "what calls X" or "who calls X"
                let name = self.extract_symbol_name(&query, &["calls", "calling", "invokes"]);
                if let Some(name) = name {
                    self.tool_callers(&serde_json::json!({"name": name})).await
                } else {
                    Ok(
                        "Could not extract function name. Try: 'what calls functionName'"
                            .to_string(),
                    )
                }
            }
            "callees" => {
                // Extract function name from query like "what does X call"
                let name = self.extract_symbol_name(&query, &["does", "function"]);
                if let Some(name) = name {
                    self.tool_callees(&serde_json::json!({"name": name})).await
                } else {
                    Ok(
                        "Could not extract function name. Try: 'what does functionName call'"
                            .to_string(),
                    )
                }
            }
            "find" => {
                // Search for a function/class
                let name = self.extract_search_term(&query);
                self.tool_search(&serde_json::json!({"query": name, "limit": 10}))
                    .await
            }
            "structure" => {
                // Show project structure
                self.tool_structure(&serde_json::json!({"summary": true}))
                    .await
            }
            "overview" => self.tool_overview().await,
            "get" => {
                // Get specific function code
                let name =
                    self.extract_symbol_name(&query, &["show", "get", "code", "implementation"]);
                if let Some(name) = name {
                    self.tool_get_code(&serde_json::json!({"name": name})).await
                } else {
                    Ok("Could not extract function name. Try: 'show functionName' or 'get functionName code'".to_string())
                }
            }
            "grep" => {
                // Pattern search
                let pattern = self.extract_search_term(&query);
                self.tool_grep(&serde_json::json!({"pattern": pattern, "ranked": true}))
                    .await
            }
            _ => {
                // Default: try as search query, fall back to grep on each
                // term if the literal join doesn't hit. Without this, free-
                // form questions like "how does X work" stripped to
                // "X work" miss because no symbol is named "X work".
                let term = self.extract_search_term(&query);
                if term.len() <= 2 {
                    return Ok("Query type not detected. Try:\n\
                        • 'what calls functionName' - find callers\n\
                        • 'find className' - search for code\n\
                        • 'show functionName' - get code\n\
                        • 'project structure' - see structure\n\
                        • 'how does X work' - search for pattern"
                        .to_string());
                }
                let search_result = self
                    .tool_search(&serde_json::json!({"query": term, "limit": 10}))
                    .await?;
                if !search_result.contains("Found 0") && !search_result.contains("No matches") {
                    return Ok(search_result);
                }
                // Pivot to grep: pick the most distinctive token (longest
                // word containing _ or uppercase, falling back to longest
                // remaining word). This matches identifiers users actually
                // type, and avoids the "literal phrase" trap.
                let candidate = term
                    .split_whitespace()
                    .filter(|w| w.len() > 2)
                    .max_by_key(|w| {
                        let identifier_bonus =
                            if w.contains('_') || w.chars().any(|c| c.is_uppercase()) {
                                100
                            } else {
                                0
                            };
                        identifier_bonus + w.len() as i32
                    });
                let pattern = candidate.unwrap_or(&term);
                self.tool_grep(&serde_json::json!({
                    "pattern": pattern,
                    "ranked": true,
                    "max_results": 5,
                }))
                .await
            }
        }
    }

    pub(super) fn detect_query_type(&self, query: &str) -> String {
        if query.contains("who calls")
            || query.contains("what calls")
            || query.contains("callers of")
        {
            "callers".to_string()
        } else if query.contains("does") && query.contains("call") {
            "callees".to_string()
        } else if query.starts_with("find")
            || query.starts_with("search")
            || query.starts_with("where is")
        {
            "find".to_string()
        } else if query.contains("structure")
            || query.contains("layout")
            || query.contains("files in")
        {
            "structure".to_string()
        } else if query.contains("overview")
            || query.contains("stats")
            || query.starts_with("how big")
        {
            "overview".to_string()
        } else if query.starts_with("show")
            || query.starts_with("get")
            || query.contains("implementation")
            || query.contains("code of")
        {
            "get".to_string()
        } else if query.contains("pattern") || query.contains("regex") || query.starts_with("grep")
        {
            "grep".to_string()
        } else {
            "search".to_string()
        }
    }

    pub(super) fn extract_symbol_name(&self, query: &str, skip_words: &[&str]) -> Option<String> {
        let words: Vec<&str> = query.split_whitespace().collect();

        // Find symbol name - usually a camelCase or snake_case identifier
        for word in words.iter().rev() {
            let clean = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
            if clean.len() > 2 && !skip_words.contains(&clean.to_lowercase().as_str()) {
                // Check if it looks like a code identifier
                if clean.contains('_')
                    || clean.chars().any(|c| c.is_uppercase())
                    || clean.chars().all(|c| c.is_alphanumeric() || c == '_')
                {
                    return Some(clean.to_string());
                }
            }
        }

        // Fallback: last significant word
        words
            .iter()
            .rev()
            .find(|w| w.len() > 2 && !skip_words.contains(&w.to_lowercase().as_str()))
            .map(|s| {
                s.trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
                    .to_string()
            })
    }

    pub(super) fn extract_search_term(&self, query: &str) -> String {
        let stop_words = [
            "find", "search", "where", "is", "the", "a", "an", "how", "does", "what", "show",
            "get", "for",
        ];
        query
            .split_whitespace()
            .filter(|w| !stop_words.contains(&w.to_lowercase().as_str()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Get everything related to a symbol in ONE call

    pub(super) async fn tool_related(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' parameter")?;
        let depth = args.get("depth").and_then(|v| v.as_i64()).unwrap_or(1) as usize;

        let store = self.store.read().await;
        let mut output = String::new();

        // 1. Get the symbol itself
        let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;
        let target = nodes
            .iter()
            .find(|(_, n, _, _, _, _)| n.eq_ignore_ascii_case(name));

        let (node_id, node_name, node_type, file_path, start_line, end_line) = match target {
            Some(t) => t,
            None => {
                return Ok(format!(
                    "Symbol '{}' not found. Use code_search to find similar names.",
                    name
                ));
            }
        };

        output.push_str(&format!("=== {} ({}) ===\n", node_name, node_type));
        output.push_str(&format!("📍 {}:{}-{}\n\n", file_path, start_line, end_line));

        // 2. Get the code
        let start_usize = (*start_line).max(0) as usize;
        let end_usize = (*end_line).max(0) as usize;
        if let Ok(code) = self.read_lines(file_path, start_usize, end_usize) {
            output.push_str("--- Code ---\n");
            output.push_str(&code);
            output.push_str("\n\n");
        }

        // 3. Get callers
        let callers = store
            .get_callers(node_name)
            .await
            .map_err(|e| e.to_string())?;
        if !callers.is_empty() {
            output.push_str(&format!("--- Callers ({}) ---\n", callers.len()));
            for caller_name in callers.iter().take(10) {
                output.push_str(&format!("• {}\n", caller_name));
            }
            if callers.len() > 10 {
                output.push_str(&format!("... and {} more\n", callers.len() - 10));
            }
            output.push('\n');
        }

        // 4. Get callees
        let callees = store
            .get_callees(node_name)
            .await
            .map_err(|e| e.to_string())?;
        if !callees.is_empty() {
            output.push_str(&format!("--- Calls ({}) ---\n", callees.len()));
            for callee_name in callees.iter().take(10) {
                output.push_str(&format!("• {}\n", callee_name));
            }
            if callees.len() > 10 {
                output.push_str(&format!("... and {} more\n", callees.len() - 10));
            }
            output.push('\n');
        }

        // 5. Get siblings (other functions in same file)
        let siblings: Vec<_> = nodes
            .iter()
            .filter(|(_, _, t, f, _, _)| f == file_path && t != "FILE" && t != "IMPORT")
            .filter(|(id, _, _, _, _, _)| id != node_id)
            .take(5)
            .collect();

        if !siblings.is_empty() {
            output.push_str("--- Same file ---\n");
            for (_, sib_name, sib_type, _, sib_line, _) in siblings {
                output.push_str(&format!("• {} ({}) :{}\n", sib_name, sib_type, sib_line));
            }
        }

        // 6. If depth > 1, get caller's callers
        if depth > 1 && !callers.is_empty() {
            output.push_str("\n--- Extended context (callers of callers) ---\n");
            for caller_name in callers.iter().take(3) {
                let caller_callers = store.get_callers(caller_name).await.unwrap_or_default();
                if !caller_callers.is_empty() {
                    output.push_str(&format!("{} ← ", caller_name));
                    let names: Vec<&str> =
                        caller_callers.iter().take(3).map(|s| s.as_str()).collect();
                    output.push_str(&names.join(", "));
                    output.push('\n');
                }
            }
        }

        // 7. Surface any knowledge linked to this symbol
        if let Ok(knowledge) = store.knowledge_for_symbol(node_name).await
            && !knowledge.is_empty()
        {
            output.push_str("\n--- Knowledge ---\n");
            for k in &knowledge {
                output.push_str(&format!("[{}] {}\n", k.subject, k.note));
                if !k.linked_nodes.is_empty() {
                    output.push_str(&format!("  -> {}\n", k.linked_nodes.join(", ")));
                }
            }
        }

        // 8. Surface smelted insights (tier 1 only)
        if let Ok(insights) = store.insights_for_symbol(node_name).await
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

    /// Visual ASCII dependency map

    pub(super) async fn tool_map(&self, args: &Value) -> Result<String, String> {
        let path_filter = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let depth = args.get("depth").and_then(|v| v.as_i64()).unwrap_or(2) as usize;

        let store = self.store.read().await;
        let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;
        let edges = store.query_all_edges().await.map_err(|e| e.to_string())?;

        // O(1) id→name lookup — avoids the O(n²) inner scan
        let id_to_name: HashMap<&str, &str> = nodes
            .iter()
            .map(|(id, name, _, _, _, _)| (id.as_str(), name.as_str()))
            .collect();

        // Pre-bucket edges by source id for O(1) callee lookup
        let mut callee_map: HashMap<&str, Vec<&str>> = HashMap::new();
        for (from, to, edge_type, _) in &edges {
            if edge_type == "CALLS" {
                callee_map
                    .entry(from.as_str())
                    .or_default()
                    .push(to.as_str());
            }
        }

        // Build file → functions map
        let mut file_functions: HashMap<String, Vec<(String, String, String)>> = HashMap::new();
        for (id, name, node_type, file_path, _, _) in &nodes {
            if node_type == "FILE" || node_type == "IMPORT" {
                continue;
            }
            if !path_filter.is_empty() && !file_path.contains(path_filter) {
                continue;
            }
            let short_path = file_path.split('/').next_back().unwrap_or(file_path);
            file_functions
                .entry(short_path.to_string())
                .or_default()
                .push((id.clone(), name.clone(), node_type.clone()));
        }

        let mut output = String::new();
        output.push_str("=== Dependency Map ===\n\n");

        let mut files: Vec<_> = file_functions.iter().collect();
        files.sort_by(|a, b| b.1.len().cmp(&a.1.len()));

        for (file, funcs) in files.iter().take(depth * 5) {
            output.push_str(&format!("📄 {} ({} items)\n", file, funcs.len()));

            for (id, name, node_type) in funcs.iter().take(depth * 3) {
                let icon = match node_type.as_str() {
                    "CLASS" | "STRUCT" => "🔷",
                    "FUNCTION" => "🔸",
                    "METHOD" => "🔹",
                    _ => "  ",
                };
                output.push_str(&format!("  {} {}\n", icon, name));

                let callees: Vec<&str> = callee_map
                    .get(id.as_str())
                    .map(|v| {
                        v.iter()
                            .filter_map(|to| id_to_name.get(to).copied())
                            .take(3)
                            .collect()
                    })
                    .unwrap_or_default();

                if !callees.is_empty() {
                    output.push_str(&format!("      └→ {}\n", callees.join(", ")));
                }
            }
            output.push('\n');
        }

        // Summary
        let total_files = file_functions.len();
        let total_funcs: usize = file_functions.values().map(|v| v.len()).sum();
        output.push_str(&format!(
            "Total: {} files, {} symbols\n",
            total_files, total_funcs
        ));

        Ok(output)
    }

    /// Find most important/complex code
    /// Find most important/complex code

    pub(super) async fn tool_hotspots(&self, args: &Value) -> Result<String, String> {
        let hotspot_type = args
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("called");
        let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(10) as usize;

        let store = self.store.read().await;
        let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;
        let edges = store.query_all_edges().await.map_err(|e| e.to_string())?;

        let mut output = String::new();

        match hotspot_type {
            "called" => {
                // Most called functions (most incoming CALLS edges)
                output.push_str("=== Most Called Functions ===\n\n");

                let mut call_counts: HashMap<String, usize> = HashMap::new();
                for (_, to, edge_type, _) in &edges {
                    if edge_type == "CALLS" {
                        *call_counts.entry(to.clone()).or_default() += 1;
                    }
                }

                let mut sorted: Vec<_> = call_counts.into_iter().collect();
                sorted.sort_by(|a, b| b.1.cmp(&a.1));

                for (node_id, count) in sorted.into_iter().take(limit) {
                    if let Some((_, name, node_type, file, line, _)) =
                        nodes.iter().find(|(id, _, _, _, _, _)| id == &node_id)
                    {
                        output.push_str(&format!(
                            "{:3} calls │ {} ({}) │ {}:{}\n",
                            count, name, node_type, file, line
                        ));
                    }
                }
            }
            "complex" => {
                // Most connected (most edges in + out)
                output.push_str("=== Most Connected Code ===\n\n");

                let mut connection_counts: HashMap<String, (usize, usize)> = HashMap::new();
                for (from, to, _, _) in &edges {
                    connection_counts.entry(from.clone()).or_default().0 += 1; // outgoing
                    connection_counts.entry(to.clone()).or_default().1 += 1; // incoming
                }

                let mut sorted: Vec<_> = connection_counts
                    .into_iter()
                    .map(|(id, (out, inc))| (id, out + inc, out, inc))
                    .collect();
                sorted.sort_by(|a, b| b.1.cmp(&a.1));

                for (node_id, total, out, inc) in sorted.into_iter().take(limit) {
                    if let Some((_, name, node_type, file, line, _)) =
                        nodes.iter().find(|(id, _, _, _, _, _)| id == &node_id)
                    {
                        output.push_str(&format!(
                            "{:3} connections (→{} ←{}) │ {} ({}) │ {}:{}\n",
                            total, out, inc, name, node_type, file, line
                        ));
                    }
                }
            }
            "large" => {
                // Largest functions (most lines)
                output.push_str("=== Largest Code Blocks ===\n\n");

                let mut by_size: Vec<_> = nodes
                    .iter()
                    .filter(|(_, _, t, _, _, _)| t != "FILE" && t != "IMPORT")
                    .map(|(id, name, node_type, file, start, end)| {
                        let size = (end - start).max(0) as usize;
                        (
                            id.clone(),
                            name.clone(),
                            node_type.clone(),
                            file.clone(),
                            *start,
                            size,
                        )
                    })
                    .collect();
                by_size.sort_by(|a, b| b.5.cmp(&a.5));

                for (_, name, node_type, file, line, size) in by_size.into_iter().take(limit) {
                    output.push_str(&format!(
                        "{:4} lines │ {} ({}) │ {}:{}\n",
                        size, name, node_type, file, line
                    ));
                }
            }
            _ => {
                return Ok("Unknown type. Use: 'called', 'complex', or 'large'".to_string());
            }
        }

        Ok(output)
    }

    /// AI-optimized project summary

    /// Classify a free-form prompt → recommended MCP tool. See `crate::intent`.
    pub(super) async fn tool_intent_classify(
        &self,
        args: &serde_json::Value,
    ) -> Result<String, String> {
        let prompt = args
            .get("prompt")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'prompt' parameter")?;
        match crate::intent::classify(prompt) {
            Some(intent) => serde_json::to_string(&intent).map_err(|e| e.to_string()),
            None => Ok("null".to_string()),
        }
    }

    pub(super) async fn tool_summary(&self) -> Result<String, String> {
        let store = self.store.read().await;
        let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;
        let edges = store.query_all_edges().await.map_err(|e| e.to_string())?;
        let stats = store.get_stats().await.map_err(|e| e.to_string())?;

        if stats.nodes == 0 {
            return Ok("Project not indexed. Run: gng watch <path>".to_string());
        }

        let mut output = String::new();
        output.push_str("=== PROJECT SUMMARY ===\n\n");

        // 1. Overview stats
        let mut type_counts: HashMap<String, usize> = HashMap::new();
        let mut lang_counts: HashMap<String, usize> = HashMap::new();

        for (_, _, node_type, file_path, _, _) in &nodes {
            *type_counts.entry(node_type.clone()).or_default() += 1;
            if node_type == "FILE" {
                let ext = file_path.rsplit('.').next().unwrap_or("unknown");
                *lang_counts.entry(ext.to_string()).or_default() += 1;
            }
        }

        output.push_str(&format!(
            "📊 Scale: {} nodes, {} edges\n",
            stats.nodes, stats.edges
        ));
        output.push_str(&format!(
            "📁 Files: {}\n",
            type_counts.get("FILE").unwrap_or(&0)
        ));
        output.push_str(&format!(
            "🔷 Classes/Structs: {}\n",
            type_counts.get("CLASS").unwrap_or(&0) + type_counts.get("STRUCT").unwrap_or(&0)
        ));
        output.push_str(&format!(
            "🔸 Functions: {}\n",
            type_counts.get("FUNCTION").unwrap_or(&0)
        ));
        output.push_str(&format!(
            "🔹 Methods: {}\n\n",
            type_counts.get("METHOD").unwrap_or(&0)
        ));

        // 2. Languages
        if !lang_counts.is_empty() {
            output.push_str("📝 Languages: ");
            let mut langs: Vec<_> = lang_counts.iter().collect();
            langs.sort_by(|a, b| b.1.cmp(a.1));
            let lang_str: Vec<_> = langs
                .iter()
                .take(5)
                .map(|(ext, count)| format!("{} ({})", ext, count))
                .collect();
            output.push_str(&lang_str.join(", "));
            output.push_str("\n\n");
        }

        // 3. Entry points (functions with no callers but many callees)
        let mut incoming: HashMap<String, usize> = HashMap::new();
        let mut outgoing: HashMap<String, usize> = HashMap::new();
        for (from, to, edge_type, _) in &edges {
            if edge_type == "CALLS" {
                *incoming.entry(to.clone()).or_default() += 1;
                *outgoing.entry(from.clone()).or_default() += 1;
            }
        }

        let entry_points: Vec<_> = nodes
            .iter()
            .filter(|(id, _, t, _, _, _)| {
                (t == "FUNCTION" || t == "METHOD")
                    && incoming.get(id).unwrap_or(&0) == &0
                    && outgoing.get(id).unwrap_or(&0) > &2
            })
            .take(5)
            .collect();

        if !entry_points.is_empty() {
            output.push_str("🚀 Entry Points (no callers, many calls):\n");
            for (_, name, _, file, line, _) in entry_points {
                let short_file = file.split('/').next_back().unwrap_or(file);
                output.push_str(&format!("  • {} ({}:{})\n", name, short_file, line));
            }
            output.push('\n');
        }

        // 4. Core modules (most connections)
        let mut connection_counts: HashMap<String, usize> = HashMap::new();
        for (from, to, _, _) in &edges {
            *connection_counts.entry(from.clone()).or_default() += 1;
            *connection_counts.entry(to.clone()).or_default() += 1;
        }

        let mut core: Vec<_> = connection_counts.iter().collect();
        core.sort_by(|a, b| b.1.cmp(a.1));

        // O(1) lookup instead of O(n) scan per core item
        let node_meta: HashMap<&str, (&str, &str, &str, i64)> = nodes
            .iter()
            .map(|(id, name, nt, file, line, _)| {
                (
                    id.as_str(),
                    (name.as_str(), nt.as_str(), file.as_str(), *line),
                )
            })
            .collect();

        output.push_str("🎯 Core Components (most connected):\n");
        for (node_id, count) in core.iter().take(5) {
            if let Some((name, node_type, file, line)) = node_meta.get(node_id.as_str()) {
                let short_file = file.split('/').next_back().unwrap_or(file);
                output.push_str(&format!(
                    "  • {} ({}) - {} connections ({}:{})\n",
                    name, node_type, count, short_file, line
                ));
            }
        }
        output.push('\n');

        // 5. Architecture patterns detected
        output.push_str("🏗️ Patterns Detected:\n");

        // Detect common patterns
        let has_main = nodes
            .iter()
            .any(|(_, n, _, _, _, _)| n == "main" || n == "Main");
        let has_tests = nodes
            .iter()
            .any(|(_, _, _, f, _, _)| f.contains("test") || f.contains("spec"));
        let has_models = nodes
            .iter()
            .any(|(_, _, _, f, _, _)| f.contains("model") || f.contains("entity"));
        let has_api = nodes.iter().any(|(_, _, _, f, _, _)| {
            f.contains("api") || f.contains("route") || f.contains("handler")
        });

        if has_main {
            output.push_str("  • Entry point (main)\n");
        }
        if has_tests {
            output.push_str("  • Test suite\n");
        }
        if has_models {
            output.push_str("  • Data models\n");
        }
        if has_api {
            output.push_str("  • API layer\n");
        }

        // Suggest next tools
        output.push_str("\nNext: code_hotspots, code_map, code_quick\n");

        Ok(output)
    }

    // === THE BOOK: Unified read/write interface ===

    /// Table of Contents - shows entire codebase structure in one view

    pub(super) async fn tool_toc(&self, args: &Value) -> Result<String, String> {
        let path_filter = args.get("path").and_then(|v| v.as_str());
        let compact = args
            .get("compact")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let offset = args.get("offset").and_then(|v| v.as_i64()).unwrap_or(0) as usize;
        let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(30) as usize;

        let store = self.store.read().await;
        let nodes = store
            .query_nodes_path_contains(path_filter.unwrap_or(""))
            .await
            .map_err(|e| e.to_string())?;

        // Group nodes by file
        let mut files: HashMap<String, Vec<(String, String, i64, i64)>> = HashMap::new();
        let mut file_order: Vec<String> = Vec::new();

        for (_, name, node_type, file_path, start_line, end_line) in &nodes {
            // Apply path filter if specified
            if let Some(filter) = path_filter
                && !file_path.contains(filter)
            {
                continue;
            }

            if node_type == "FILE" {
                if !files.contains_key(file_path) {
                    files.insert(file_path.clone(), Vec::new());
                    file_order.push(file_path.clone());
                }
            } else {
                files
                    .entry(file_path.clone())
                    .or_insert_with(|| {
                        file_order.push(file_path.clone());
                        Vec::new()
                    })
                    .push((name.clone(), node_type.clone(), *start_line, *end_line));
            }
        }

        // Sort files and their symbols
        file_order.sort();
        for symbols in files.values_mut() {
            symbols.sort_by_key(|(_, _, start, _)| *start);
        }

        let total_files = file_order.len();
        let page: Vec<_> = file_order.iter().skip(offset).take(limit).collect();

        let mut output = String::new();
        output.push_str("TABLE OF CONTENTS\n");
        output.push_str(&format!(
            "Files: {} | Symbols: {} | Showing: {}-{}\n",
            total_files,
            nodes.len(),
            offset + 1,
            offset + page.len()
        ));
        output.push_str(&"─".repeat(50));
        output.push_str("\n\n");

        for file_path in &page {
            let symbols = files.get(*file_path).unwrap();
            let short_path = file_path.split('/').skip(1).collect::<Vec<_>>().join("/");
            let display_path = if short_path.is_empty() {
                (*file_path).clone()
            } else {
                short_path
            };

            if compact {
                output.push_str(&format!("{} ({} symbols)\n", display_path, symbols.len()));
            } else {
                output.push_str(&format!("{}\n", display_path));
                for (name, stype, start, end) in symbols {
                    let icon = match stype.as_str() {
                        "CLASS" | "STRUCT" => " C",
                        "FUNCTION" => " F",
                        "METHOD" => "  M",
                        _ => "  .",
                    };
                    output.push_str(&format!("  {} {} [{}:{}]\n", icon, name, start, end));
                }
                output.push('\n');
            }
        }

        if offset + page.len() < total_files {
            output.push_str(&format!(
                "\n... {} more files (use offset={} for next page)\n",
                total_files - offset - page.len(),
                offset + limit
            ));
        }

        output.push_str("\nUse code_get(name) to read any symbol");

        Ok(output)
    }
}

fn is_external_callee(name: &str) -> bool {
    const EXTERNALS: &[&str] = &[
        "Promise",
        "Object",
        "Array",
        "JSON",
        "Math",
        "console",
        "Error",
        "Set",
        "Map",
        "Date",
        "parseInt",
        "parseFloat",
        "setTimeout",
        "clearTimeout",
        "setInterval",
        "clearInterval",
        "fetch",
        "Symbol",
        "Number",
        "String",
        "Boolean",
        "RegExp",
        "WeakMap",
        "WeakSet",
        "WeakRef",
        "Proxy",
        "Reflect",
        "Infinity",
        "NaN",
        "undefined",
        "null",
        "isNaN",
        "isFinite",
        "decodeURI",
        "decodeURIComponent",
        "encodeURI",
        "encodeURIComponent",
        "queueMicrotask",
        "requestAnimationFrame",
        "cancelAnimationFrame",
        "structuredClone",
        "globalThis",
        "crypto",
    ];
    if EXTERNALS.contains(&name) {
        return true;
    }
    let prefix_externals = &[
        "console.",
        "Object.",
        "Array.",
        "Promise.",
        "Math.",
        "JSON.",
        "Error.",
        "String.",
        "Number.",
        "Boolean.",
        "Symbol.",
        "Reflect.",
        "Proxy.",
        "Set.",
        "Map.",
        "Date.",
        "RegExp.",
        "WeakMap.",
        "WeakSet.",
        "process.",
        "Buffer.",
        "global.",
        "window.",
        "document.",
        "navigator.",
        "performance.",
        "URL.",
        "URLSearchParams.",
    ];
    for prefix in prefix_externals {
        if name.starts_with(prefix) {
            return true;
        }
    }
    false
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

    // ── tool_overview ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn callers_cache_invalidated_on_graph_switch() {
        use crate::graph::{EdgeRelation, GraphEdge, GraphNode};
        fn n(id: &str, name: &str, file: &str) -> GraphNode {
            GraphNode {
                id: id.to_string(),
                name: name.to_string(),
                kind: "FUNCTION".to_string(),
                file_path: file.to_string(),
                start_line: 1,
                end_line: 10,
                start_col: 0,
                end_col: 0,
                signature: None,
                return_type: None,
                decorators: vec![],
                framework_role: None,
            }
        }
        fn e(src: &str, tgt: &str) -> GraphEdge {
            GraphEdge {
                source_id: src.to_string(),
                target_id: tgt.to_string(),
                relation: EdgeRelation::Calls,
                target_name: None,
                call_line: 0,
            }
        }
        let s = make_server();
        {
            let store = s.store.read().await;
            match &*store {
                crate::backend::Store::Cozo(c) => {
                    c.bulk_insert_nodes(&[
                        n("a", "alpha", "src/a.rs"),
                        n("t", "target", "src/t.rs"),
                    ])
                    .unwrap();
                    c.bulk_insert_edges(&[e("a", "t")]).unwrap();
                }
                _ => panic!("expected cozo store"),
            }
        }
        *s.active_graph_id.write().await = Some("p1".to_string());
        let r1 = s.tool_callers(&json!({ "name": "target" })).await.unwrap();
        assert!(
            r1.contains("alpha"),
            "p1 callers should include alpha: {r1}"
        );

        let cozo2 = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        cozo2
            .bulk_insert_nodes(&[n("b", "beta", "src/b.rs"), n("t", "target", "src/t.rs")])
            .unwrap();
        cozo2.bulk_insert_edges(&[e("b", "t")]).unwrap();
        *s.store.write().await = crate::backend::Store::Cozo(cozo2);
        *s.active_graph_id.write().await = Some("p2".to_string());

        // Regression: with generation unchanged, only the graph-id cache key forces a
        // rebuild after the project switch. Without it the stale p1 cache returns alpha.
        let r2 = s.tool_callers(&json!({ "name": "target" })).await.unwrap();
        assert!(
            r2.contains("beta"),
            "p2 callers should include beta after switch: {r2}"
        );
        assert!(
            !r2.contains("alpha"),
            "stale cross-project cache served alpha: {r2}"
        );
    }

    #[tokio::test]
    async fn tool_overview_smoke() {
        let s = make_server();
        let result = s.tool_overview().await;
        assert!(result.is_ok(), "{:?}", result);
    }

    // ── tool_structure ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_structure_smoke() {
        let s = make_server();
        let result = s.tool_structure(&json!({})).await;
        assert!(result.is_ok(), "{:?}", result);
    }

    // ── tool_signature ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_signature_missing_name_errors() {
        let s = make_server();
        let err = s.tool_signature(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    // Regression for the over-fuzzy resolver (GANGLIA_TEST_REPORT §5c): a short
    // node name like `a` is a substring of most queries; the old
    // `name.contains(node_name)` loop returned it for `reactive`/`toReactive`.
    #[test]
    fn resolve_node_by_name_prefers_exact_over_substring() {
        let row = |name: &str| {
            (
                name.to_string(),
                name.to_string(),
                "function".to_string(),
                "src/x.ts".to_string(),
                1i64,
                2i64,
            )
        };
        // `a` is listed first and is a substring of "reactive" — must NOT win.
        let nodes = vec![row("a"), row("reactive"), row("toReactive")];

        let exact = McpServer::resolve_node_by_name(&nodes, "reactive").unwrap();
        assert_eq!(exact.1, "reactive", "exact match must beat substring `a`");

        // Different queries must resolve to different symbols (the old bug
        // collapsed both `reactive` and `toReactive` to `a`).
        let other = McpServer::resolve_node_by_name(&nodes, "toReactive").unwrap();
        assert_eq!(other.1, "toReactive");

        // `::name` suffix (qualified/method) beats a looser substring.
        let nodes2 = vec![row("createReactiveObject"), row("Foo::reactive")];
        let suffix = McpServer::resolve_node_by_name(&nodes2, "reactive").unwrap();
        assert_eq!(
            suffix.1, "Foo::reactive",
            "`::name` suffix must beat substring"
        );

        assert!(McpServer::resolve_node_by_name(&nodes, "nope").is_none());
    }

    // ── tool_get_code ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_get_code_missing_name_errors() {
        let s = make_server();
        let err = s.tool_get_code(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    // Audit issue 05: code_get on a huge symbol must never cost more tokens
    // than reading the file — default to the signature with a hint, force the
    // body only on explicit section="full", and offer section="code" (prose
    // stripped) as the cheap middle ground.
    #[tokio::test]
    async fn tool_get_code_large_symbol_guard_and_sections() {
        use crate::graph::{GraphChanges, GraphNode};
        let dir = tempfile::tempdir().unwrap();
        let mut body = String::from(
            "class Big:\n    \"\"\"Class docstring.\n    spanning lines\n    \"\"\"\n",
        );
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

        // Default (no section): the guard fires — signature + hint, not 30k+.
        let out = s.tool_get_code(&json!({ "name": "Big" })).await.unwrap();
        assert!(out.contains("is large"), "guard did not fire");
        assert!(
            out.len() < 2_000,
            "guard output too large: {} chars",
            out.len()
        );

        // Explicit section="full" forces the whole body.
        let full = s
            .tool_get_code(&json!({ "name": "Big", "section": "full" }))
            .await
            .unwrap();
        assert!(
            full.len() > 32_000,
            "section=full must return the whole body"
        );

        // section="code" strips the docstring but keeps the code.
        let codeonly = s
            .tool_get_code(&json!({ "name": "Big", "section": "code" }))
            .await
            .unwrap();
        assert!(
            !codeonly.contains("Class docstring"),
            "docstring not stripped"
        );
        assert!(codeonly.contains("def m0"), "code lost while stripping");
    }

    #[test]
    fn strip_docstrings_and_comments_removes_prose_keeps_code() {
        let code = "   1 | def f():\n   2 |     \"\"\"docs\n   3 |     more docs\n   4 |     \"\"\"\n   5 |     # a note\n   6 |     return 1\n   7 | /* block\n   8 | prose */\n   9 | let y = 3;";
        let out = McpServer::strip_docstrings_and_comments(code);
        assert!(!out.contains("docs"), "docstring survived: {out}");
        assert!(!out.contains("a note"), "# comment survived: {out}");
        assert!(!out.contains("prose"), "block comment survived: {out}");
        assert!(out.contains("return 1"));
        assert!(out.contains("let y = 3"));
    }

    // ── tool_context ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_context_missing_name_errors() {
        let s = make_server();
        let err = s.tool_context(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    // ── tool_biography ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_biography_missing_name_errors() {
        let s = make_server();
        let err = s.tool_biography(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    #[tokio::test]
    async fn tool_biography_invalid_level_errors() {
        let s = make_server();
        let err = s
            .tool_biography(&json!({"name": "foo", "level": "package"}))
            .await
            .unwrap_err();
        assert!(
            err.contains("Invalid level"),
            "expected invalid level error, got: {}",
            err
        );
    }

    #[tokio::test]
    async fn tool_biography_no_biography_returns_guidance() {
        let s = make_server();
        let out = s
            .tool_biography(&json!({"name": "nonexistent_fn_xyz", "level": "function"}))
            .await
            .unwrap();
        assert!(
            out.contains("No biography"),
            "expected no-biography message, got: {}",
            out
        );
    }

    #[tokio::test]
    async fn tool_biography_returns_stored_biography() {
        use crate::graph::{GraphChanges, GraphNode};
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        // Insert a real graph node so query_symbols_for_embedding can find
        // "my_function" and return its node id — synthesis uses the node id as
        // the biography key, not the old "fn:<name>" prefix.
        let node_id = "src_auth_rs_function_my_function".to_string();
        let changes = GraphChanges {
            nodes: vec![GraphNode {
                id: node_id.clone(),
                name: "my_function".to_string(),
                kind: "FUNCTION".to_string(),
                file_path: "src/auth.rs".to_string(),
                start_line: 1,
                end_line: 10,
                start_col: 0,
                end_col: 0,
                signature: Some("() -> bool".to_string()),
                return_type: None,
                decorators: vec![],
                framework_role: None,
            }],
            edges: vec![],
            file_path: "src/auth.rs".to_string(),
        };
        cozo.apply_changes(&changes).unwrap();
        let store = crate::backend::Store::Cozo(cozo);
        // Pre-populate a biography keyed by the real node id.
        store
            .upsert_biography(
                &node_id,
                "function",
                "This function authenticates users.",
                &[],
                "hash123",
                "test-model",
            )
            .await
            .unwrap();
        let s = McpServer::new(store, std::env::temp_dir());
        let out = s
            .tool_biography(&json!({"name": "my_function", "level": "function"}))
            .await
            .unwrap();
        assert!(
            out.contains("This function authenticates users."),
            "expected bio text in output, got: {}",
            out
        );
        assert!(
            out.contains("test-model"),
            "expected model name in output, got: {}",
            out
        );
    }

    #[tokio::test]
    async fn tool_biography_file_level_uses_path_as_entity_id() {
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let store = crate::backend::Store::Cozo(cozo);
        store
            .upsert_biography(
                "src/auth.rs",
                "file",
                "Handles auth logic.",
                &[],
                "fhash1",
                "test-model",
            )
            .await
            .unwrap();
        let s = McpServer::new(store, std::env::temp_dir());
        let out = s
            .tool_biography(&json!({"name": "src/auth.rs", "level": "file"}))
            .await
            .unwrap();
        assert!(
            out.contains("Handles auth logic."),
            "expected bio text in output, got: {}",
            out
        );
    }

    #[tokio::test]
    async fn tool_biography_default_level_is_function() {
        use crate::graph::{GraphChanges, GraphNode};
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        // Insert a real graph node so resolve_function_biography can find
        // the "greet" symbol via query_symbols_for_embedding.
        let node_id = "src_lib_rs_function_greet".to_string();
        let changes = GraphChanges {
            nodes: vec![GraphNode {
                id: node_id.clone(),
                name: "greet".to_string(),
                kind: "FUNCTION".to_string(),
                file_path: "src/lib.rs".to_string(),
                start_line: 1,
                end_line: 5,
                start_col: 0,
                end_col: 0,
                signature: None,
                return_type: None,
                decorators: vec![],
                framework_role: None,
            }],
            edges: vec![],
            file_path: "src/lib.rs".to_string(),
        };
        cozo.apply_changes(&changes).unwrap();
        let store = crate::backend::Store::Cozo(cozo);
        store
            .upsert_biography(&node_id, "function", "Greets the user.", &[], "ghash", "m")
            .await
            .unwrap();
        let s = McpServer::new(store, std::env::temp_dir());
        // No level specified — should default to "function"
        let out = s.tool_biography(&json!({"name": "greet"})).await.unwrap();
        assert!(
            out.contains("Greets the user."),
            "expected bio text, got: {}",
            out
        );
    }

    /// Integration test: synthesize using real graph node ids (produced by
    /// CodeParser + GraphBuilder) then retrieve via the same code path that
    /// `code_biography` / `tool_biography` uses. This catches the entity_id
    /// key mismatch that existed between synthesis (graph node id) and the old
    /// retrieval code (`"fn:<name>"`).
    #[tokio::test]
    async fn tool_biography_real_node_ids_roundtrip() {
        use crate::graph::GraphBuilder;
        use crate::llm::mock::MockTextProvider;
        use crate::parser::CodeParser;
        use std::sync::Arc;

        // Parse a tiny Rust fixture so node ids are generated by the real
        // GraphBuilder (e.g. "src_lib_rs_function_add").
        let source = r#"
pub fn add(a: i32, b: i32) -> i32 { a + b }
pub fn double(x: i32) -> i32 { add(x, x) }
"#;
        let mut parser = CodeParser::new();
        let parse_result = parser
            .parse(std::path::Path::new("src/lib.rs"), source)
            .expect("parse must succeed");
        let builder = GraphBuilder::new();
        let changes = builder.build(&parse_result);

        // Sanity: the builder must have produced real-style ids (not "fn:…").
        let fn_nodes: Vec<_> = changes
            .nodes
            .iter()
            .filter(|n| n.kind == "FUNCTION")
            .collect();
        assert!(
            !fn_nodes.is_empty(),
            "parser must find at least one function"
        );
        for n in &fn_nodes {
            assert!(
                !n.id.starts_with("fn:"),
                "real node ids must not start with 'fn:' — got: {}",
                n.id
            );
        }

        // Index into an in-memory store.
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        cozo.apply_changes(&changes).unwrap();
        let store = crate::backend::Store::Cozo(cozo);

        // Synthesize with a mock provider.
        let provider: Arc<dyn crate::llm::TextProvider> =
            Arc::new(MockTextProvider::new("Adds two integers together."));
        crate::synthesize::run(
            &store,
            Some(provider),
            None,
            true, // force
            crate::synthesize::SynthesisLevels::functions(),
        )
        .await
        .expect("synthesis must succeed");

        // Retrieve via the McpServer — same code path as `code_biography`.
        let server = McpServer::new(store, std::env::temp_dir());
        let out = server
            .tool_biography(&json!({"name": "add", "level": "function"}))
            .await
            .unwrap();
        assert!(
            out.contains("Adds two integers together."),
            "tool_biography must return synthesized narrative, got: {}",
            out
        );

        // The other function must also be retrievable.
        let out2 = server
            .tool_biography(&json!({"name": "double", "level": "function"}))
            .await
            .unwrap();
        assert!(
            out2.contains("Adds two integers together."),
            "tool_biography must return narrative for 'double', got: {}",
            out2
        );
    }

    // ── tool_search ───────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_search_missing_query_errors() {
        let s = make_server();
        let err = s.tool_search(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'query' argument");
    }

    #[tokio::test]
    async fn tool_search_empty_graph_returns_ok() {
        let s = make_server();
        let out = s
            .tool_search(&json!({"query": "nonexistent_fn_xyz"}))
            .await
            .unwrap();
        assert!(
            out.contains("No") || out.is_empty() || out.contains("nonexistent"),
            "{}",
            out
        );
    }

    // ── tool_callers ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_callers_missing_name_errors() {
        let s = make_server();
        let err = s.tool_callers(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    // ── tool_callees ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_callees_missing_name_errors() {
        let s = make_server();
        let err = s.tool_callees(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' argument");
    }

    // ── tool_error_context ────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_error_context_missing_file_errors() {
        let s = make_server();
        let err = s
            .tool_error_context(&json!({"line": 10}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'file' argument");
    }

    #[tokio::test]
    async fn tool_error_context_missing_line_errors() {
        let s = make_server();
        let err = s
            .tool_error_context(&json!({"file": "src/lib.rs"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'line' argument");
    }

    // ── tool_grep ─────────────────────────────────────────────────────────────

    fn grep_fixture() -> (tempfile::TempDir, McpServer) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/inner")).unwrap();
        std::fs::write(
            dir.path().join("src/inner/a.rs"),
            "fn alpha_signup() {\n    let x = std::env::var(\"X\");\n}\nfn beta() {\n    alpha_signup();\n}\n",
        )
        .unwrap();
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let s = McpServer::new(crate::backend::Store::Cozo(cozo), dir.path().to_path_buf());
        (dir, s)
    }

    async fn grep(args: serde_json::Value) -> String {
        let (_dir, s) = grep_fixture();
        s.tool_grep(&args).await.unwrap()
    }

    #[tokio::test]
    async fn tool_grep_finds_regex_matches() {
        let out = grep(json!({ "pattern": "nothing_here|alpha_\\w+\\(" })).await;
        assert!(out.contains("Found 2 matches"), "got: {out}");
    }

    #[tokio::test]
    async fn tool_grep_kind_filter_works_with_a_regex() {
        let out = grep(json!({ "pattern": "alpha_(signup)", "kind": "def" })).await;
        assert!(out.contains("Found 1 matches"), "got: {out}");
        assert!(out.contains("[fn def]"), "got: {out}");
    }

    #[tokio::test]
    async fn tool_grep_does_not_report_context_lines_as_matches() {
        let out = grep(json!({ "pattern": "beta", "context": 3 })).await;
        assert!(out.contains("Found 1 matches"), "got: {out}");
    }

    #[tokio::test]
    async fn tool_grep_can_be_limited_to_a_folder_or_a_file() {
        for path in ["src/inner", "src/inner/a.rs", "a.rs", "inner/a.rs"] {
            let out = grep(json!({ "pattern": "beta", "path": path })).await;
            assert!(out.contains("Found 1 matches"), "path {path}: {out}");
        }
    }

    #[tokio::test]
    async fn tool_grep_missing_pattern_errors() {
        let s = make_server();
        let err = s.tool_grep(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'pattern' argument");
    }

    #[tokio::test]
    async fn tool_grep_invalid_regex_surfaces_error() {
        // An unbalanced parenthesis is an invalid regex: ripgrep/grep exit
        // with code 2 and write the diagnostic to stderr, leaving stdout
        // empty. The handler must report the error instead of silently
        // claiming "No matches found".
        let s = make_server();
        let err = s
            .tool_grep(&json!({ "pattern": "@Post(" }))
            .await
            .unwrap_err();
        assert!(
            err.contains("Invalid search pattern"),
            "expected an invalid-pattern error, got: {err}"
        );
    }

    // ── tool_files ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_files_smoke() {
        let s = make_server();
        let result = s.tool_files(&json!({})).await;
        assert!(result.is_ok(), "{:?}", result);
    }

    // ── tool_projects ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_projects_smoke() {
        let s = make_server();
        let result = s.tool_projects().await;
        assert!(result.is_ok(), "{:?}", result);
    }

    // ── tool_switch_project ───────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_switch_project_missing_project_errors() {
        let s = make_server();
        let err = s.tool_switch_project(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'project' parameter");
    }

    // ── tool_quick ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_quick_missing_query_errors() {
        let s = make_server();
        let err = s.tool_quick(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'query' parameter");
    }

    #[tokio::test]
    async fn tool_quick_preserves_camelcase_symbol_for_callers() {
        // Regression: tool_quick lowercased the whole query before extracting
        // the symbol, so "who calls generateAuthTokens" looked up
        // `generateauthtokens` and missed the case-sensitive caller lookup.
        use crate::graph::{EdgeRelation, GraphEdge, GraphNode};
        let mk = |id: &str, name: &str, file: &str| GraphNode {
            id: id.into(),
            name: name.into(),
            kind: "FUNCTION".into(),
            file_path: file.into(),
            start_line: 1,
            end_line: 5,
            start_col: 0,
            end_col: 0,
            signature: None,
            return_type: None,
            decorators: vec![],
            framework_role: None,
        };
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        cozo.bulk_insert_nodes(&[
            mk("caller", "verifyHandler", "src/a.ts"),
            mk("callee", "generateAuthTokens", "src/b.ts"),
        ])
        .unwrap();
        cozo.bulk_insert_edges(&[GraphEdge {
            source_id: "caller".into(),
            target_id: "callee".into(),
            relation: EdgeRelation::Calls,
            target_name: None,
            call_line: 3,
        }])
        .unwrap();
        let server = McpServer::new(crate::backend::Store::Cozo(cozo), std::env::temp_dir());
        let out = server
            .tool_quick(&json!({ "query": "who calls generateAuthTokens" }))
            .await
            .unwrap();
        assert!(
            out.contains("verifyHandler"),
            "case-sensitive symbol must survive routing; got: {out}"
        );
    }

    // ── tool_related ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_related_missing_name_errors() {
        let s = make_server();
        let err = s.tool_related(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name' parameter");
    }

    // ── tool_map ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_map_smoke() {
        let s = make_server();
        let result = s.tool_map(&json!({})).await;
        assert!(result.is_ok(), "{:?}", result);
    }

    // ── tool_hotspots ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_hotspots_smoke() {
        let s = make_server();
        let result = s.tool_hotspots(&json!({})).await;
        assert!(result.is_ok(), "{:?}", result);
    }

    // ── tool_summary ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_summary_smoke() {
        let s = make_server();
        let result = s.tool_summary().await;
        assert!(result.is_ok(), "{:?}", result);
    }

    // ── tool_toc ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_toc_smoke() {
        let s = make_server();
        let result = s.tool_toc(&json!({})).await;
        assert!(result.is_ok(), "{:?}", result);
    }

    // ── detect_query_type ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn detect_query_type_who_calls_is_callers() {
        let s = make_server();
        assert_eq!(s.detect_query_type("who calls processPayment"), "callers");
    }

    #[tokio::test]
    async fn detect_query_type_what_calls_is_callers() {
        let s = make_server();
        assert_eq!(s.detect_query_type("what calls login"), "callers");
    }

    #[tokio::test]
    async fn detect_query_type_callers_of_is_callers() {
        let s = make_server();
        assert_eq!(s.detect_query_type("callers of render"), "callers");
    }

    #[tokio::test]
    async fn detect_query_type_does_call_is_callees() {
        let s = make_server();
        assert_eq!(s.detect_query_type("does render call setState"), "callees");
    }

    #[tokio::test]
    async fn detect_query_type_find_is_find() {
        let s = make_server();
        assert_eq!(s.detect_query_type("find the login function"), "find");
    }

    #[tokio::test]
    async fn detect_query_type_search_is_find() {
        let s = make_server();
        assert_eq!(s.detect_query_type("search for auth"), "find");
    }

    #[tokio::test]
    async fn detect_query_type_structure_is_structure() {
        let s = make_server();
        assert_eq!(s.detect_query_type("project structure"), "structure");
    }

    #[tokio::test]
    async fn detect_query_type_overview_is_overview() {
        let s = make_server();
        assert_eq!(s.detect_query_type("give me an overview"), "overview");
    }

    #[tokio::test]
    async fn detect_query_type_show_is_get() {
        let s = make_server();
        assert_eq!(s.detect_query_type("show the UserService"), "get");
    }

    #[tokio::test]
    async fn detect_query_type_grep_is_grep() {
        let s = make_server();
        assert_eq!(s.detect_query_type("grep for TODO"), "grep");
    }

    #[tokio::test]
    async fn detect_query_type_unknown_defaults_to_search() {
        let s = make_server();
        assert_eq!(s.detect_query_type("something unrecognised"), "search");
    }

    // ── extract_symbol_name ───────────────────────────────────────────────────

    #[tokio::test]
    async fn extract_symbol_name_picks_camel_case() {
        let s = make_server();
        let result = s.extract_symbol_name("show me processPayment", &[]);
        assert_eq!(result.as_deref(), Some("processPayment"));
    }

    #[tokio::test]
    async fn extract_symbol_name_picks_snake_case() {
        let s = make_server();
        let result = s.extract_symbol_name("find user_service", &[]);
        assert_eq!(result.as_deref(), Some("user_service"));
    }

    #[tokio::test]
    async fn extract_symbol_name_skips_stop_words() {
        let s = make_server();
        let result = s.extract_symbol_name("find the login", &["the", "find"]);
        assert_eq!(result.as_deref(), Some("login"));
    }

    #[tokio::test]
    async fn extract_symbol_name_returns_none_for_all_short_words() {
        let s = make_server();
        let result = s.extract_symbol_name("a b c", &[]);
        assert!(result.is_none());
    }

    // ── extract_search_term ───────────────────────────────────────────────────

    #[tokio::test]
    async fn extract_search_term_removes_stop_words() {
        let s = make_server();
        let result = s.extract_search_term("find the login function");
        assert!(!result.contains("find"));
        assert!(!result.contains("the"));
        assert!(result.contains("login"));
    }

    #[tokio::test]
    async fn extract_search_term_preserves_non_stop_words() {
        let s = make_server();
        let result = s.extract_search_term("UserService authentication");
        assert!(result.contains("UserService"));
        assert!(result.contains("authentication"));
    }

    #[tokio::test]
    async fn extract_search_term_empty_gives_empty() {
        let s = make_server();
        assert_eq!(s.extract_search_term(""), "");
    }
}
