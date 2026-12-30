use super::*;
use serde_json::{Value, json};

impl McpServer {
    pub(super) async fn tool_safe_move(&self, arguments: &Value) -> Result<String, String> {
        use std::path::Path;
        self.require_same_project_root()?;

        let symbol = arguments
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing name")?;
        let project_root = self.project_root.clone();
        let dst_rel = arguments
            .get("to")
            .and_then(|v| v.as_str())
            .ok_or("Missing to")?
            .trim_start_matches("./")
            .to_string();
        // Normalize from-hint to absolute so the suffix check below requires a
        // path-separator boundary and won't match ghost worktree paths like
        // "npm/cli-plan-worker-a/src/foo.ts" when the user passes "src/foo.ts".
        let from_hint: Option<String> = arguments.get("from").and_then(|v| v.as_str()).map(|s| {
            let stripped = s.trim_start_matches("./");
            let p = std::path::Path::new(stripped);
            if p.is_absolute() {
                stripped.to_string()
            } else {
                project_root.join(stripped).to_string_lossy().into_owned()
            }
        });
        let dry_run = arguments
            .get("dry_run")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        // code_safe_move only understands TS/JS imports. On a project with no
        // TS/JS sources at all (any of .ts/.tsx/.js/.jsx/.mjs/.cjs — keep in
        // sync with is_ts_or_js), short-circuit with the same clean message
        // code_type_usages uses instead of failing deeper with a generic error.
        let has_ts_or_js = std::process::Command::new("rg")
            .args([
                "--files", "--glob", "*.ts", "--glob", "*.tsx", "--glob", "*.js", "--glob",
                "*.jsx", "--glob", "*.mjs", "--glob", "*.cjs",
            ])
            .current_dir(&project_root)
            .output()
            .map(|o| !o.stdout.is_empty())
            .unwrap_or(false);
        if !has_ts_or_js {
            return Ok(format!(
                "code_safe_move is TypeScript/JavaScript only (moves symbols between .ts/.tsx/.js/.jsx files, rewriting imports). No TS/JS files found in this project. To move a symbol in another language, edit the file directly or use code_apply_batch for symbol \"{}\".",
                symbol
            ));
        }
        let dst_abs = project_root.join(&dst_rel);
        let dst_is_new = !dst_abs.exists();

        // Danger-zone enforcement (Project Viewport policy). Only block on
        // an actual apply — dry-run previews are pure reads. We check both
        // the source hint (if provided) and the destination so the user
        // can't dodge the rule by moving FROM a danger zone or INTO one.
        if !dry_run {
            let mut paths: Vec<&str> = vec![dst_rel.as_str()];
            if let Some(h) = from_hint.as_deref() {
                paths.push(h);
            }
            self.check_danger_zone(&paths)?;
        }

        if dst_is_new && !dry_run {
            // In apply mode, create an empty destination file so the move works.
            if let Some(parent) = dst_abs.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create dir {}: {}", parent.display(), e))?;
            }
            std::fs::write(&dst_abs, "").map_err(|e| format!("create {}: {}", dst_rel, e))?;
        }
        if !is_ts_or_js(&dst_rel) {
            return Err(format!(
                "Destination must be a TS/JS file ({}); other languages aren't supported yet.",
                dst_rel
            ));
        }

        // Find symbol's source file + span via the graph.
        let store = self.store.read().await;
        let fns = store.query_fn_nodes().await.map_err(|e| e.to_string())?;
        drop(store);

        let mut candidates: Vec<(String, usize, usize)> = fns
            .iter()
            .filter(|(_, name, file, _, _)| {
                name == symbol
                    && is_ts_or_js(file)
                    && match &from_hint {
                        Some(f) => file == f || file.ends_with(f.as_str()),
                        None => true,
                    }
            })
            .map(|(_, _name, file, s, e)| (file.to_string(), *s as usize, *e as usize))
            .collect();
        candidates.sort();
        candidates.dedup();

        if candidates.is_empty() {
            return Err(format!(
                "Symbol '{}' not found in TS/JS files{}.",
                symbol,
                if from_hint.is_some() {
                    format!(" (filtered to {})", from_hint.as_deref().unwrap_or(""))
                } else {
                    String::new()
                }
            ));
        }
        if candidates.len() > 1 {
            let list: Vec<String> = candidates
                .iter()
                .map(|(f, s, _)| format!("  - {}:{}", f, s))
                .collect();
            return Err(format!(
                "Symbol '{}' is defined in {} files. Pass `from` to disambiguate:\n{}",
                symbol,
                candidates.len(),
                list.join("\n")
            ));
        }
        let (src_raw, start_line, end_line) = candidates.into_iter().next().unwrap();
        if end_line < start_line {
            return Err(format!(
                "Invalid span for {}: {}..{}",
                symbol, start_line, end_line
            ));
        }
        // Normalize source path: graph may store absolute or relative; we want
        // relative-to-project-root for display + comparison.
        let src_abs_unc = std::path::PathBuf::from(&src_raw);
        let src_abs = if src_abs_unc.is_absolute() {
            src_abs_unc
        } else {
            project_root.join(&src_raw)
        };
        let src_rel = match src_abs.strip_prefix(&project_root) {
            Ok(p) => p.to_string_lossy().to_string(),
            Err(_) => src_raw.clone(),
        };
        if src_rel == dst_rel {
            return Err(format!(
                "Source and destination are the same file: {}",
                src_rel
            ));
        }

        // Read source file. Slice the symbol body. Walk backwards to capture
        // doc comments / leading export keyword on the same logical block.
        let src_text =
            std::fs::read_to_string(&src_abs).map_err(|e| format!("read {}: {}", src_rel, e))?;
        let src_lines: Vec<&str> = src_text.lines().collect();
        // Indexer uses 0-indexed inclusive line numbers. Convert to slice
        // bounds: [start_line .. end_line + 1].
        if end_line >= src_lines.len() {
            return Err(format!(
                "Span {}..{} exceeds {} ({} lines).",
                start_line,
                end_line,
                src_rel,
                src_lines.len()
            ));
        }
        // Walk backwards from start_line over contiguous comment / decorator
        // lines, stopping at any non-comment / blank. Captures the doc block.
        let mut block_start = start_line;
        while block_start > 0 {
            let prev = src_lines[block_start - 1].trim();
            let is_doc = prev.starts_with("//")
                || prev.starts_with("/*")
                || prev.starts_with("*")
                || prev.ends_with("*/")
                || prev.starts_with('@'); // decorator
            if is_doc {
                block_start -= 1;
            } else {
                break;
            }
        }
        let block_end = end_line + 1; // exclusive
        let body: String = src_lines[block_start..block_end].join("\n");

        // Build new src content with the symbol removed (drop preceding blank
        // line if present so we don't leave double blanks).
        let mut new_src_lines: Vec<&str> = Vec::with_capacity(src_lines.len());
        for (i, l) in src_lines.iter().enumerate() {
            if i >= block_start && i < block_end {
                continue;
            }
            new_src_lines.push(*l);
        }
        // Collapse runs of >2 blank lines that the cut may have created.
        let mut new_src_text = new_src_lines.join("\n");
        while new_src_text.contains("\n\n\n") {
            new_src_text = new_src_text.replace("\n\n\n", "\n\n");
        }
        if !new_src_text.ends_with('\n') {
            new_src_text.push('\n');
        }

        // Build new dst content: existing content (empty for new files) + blank line + body.
        let dst_text = if dst_is_new {
            String::new()
        } else {
            std::fs::read_to_string(&dst_abs).map_err(|e| format!("read {}: {}", dst_rel, e))?
        };
        let mut new_dst_text = dst_text.clone();
        if !new_dst_text.ends_with('\n') {
            new_dst_text.push('\n');
        }
        if !new_dst_text.ends_with("\n\n") {
            new_dst_text.push('\n');
        }
        // Ensure the moved body is exported so importers can still import it.
        let body_for_dst = if body.lines().any(|l| l.trim_start().starts_with("export ")) {
            body.clone()
        } else {
            // Prefix `export ` to the first def line that doesn't already have it.
            let mut lines: Vec<String> = body.lines().map(|s| s.to_string()).collect();
            for l in lines.iter_mut() {
                let trimmed = l.trim_start();
                if trimmed.starts_with("function ")
                    || trimmed.starts_with("class ")
                    || trimmed.starts_with("async ")
                    || trimmed.starts_with("const ")
                    || trimmed.starts_with("let ")
                    || trimmed.starts_with("var ")
                    || trimmed.starts_with("interface ")
                    || trimmed.starts_with("type ")
                {
                    let pad_len = l.len() - trimmed.len();
                    let pad = &l[..pad_len];
                    *l = format!("{}export {}", pad, trimmed);
                    break;
                }
            }
            lines.join("\n")
        };
        new_dst_text.push_str(&body_for_dst);
        if !new_dst_text.ends_with('\n') {
            new_dst_text.push('\n');
        }

        // Find importers via ripgrep — any line mentioning the symbol *and*
        // the word `import`. Cheap pre-filter; we re-parse below to confirm.
        let rg = std::process::Command::new("rg")
            .args([
                "-l",
                "--word-regexp",
                "--glob",
                "*.ts",
                "--glob",
                "*.tsx",
                "--glob",
                "*.js",
                "--glob",
                "*.jsx",
                "--glob",
                "*.mjs",
                "--glob",
                "*.cjs",
                symbol,
            ])
            .current_dir(&project_root)
            .output();
        let candidate_files: Vec<String> = match rg {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| !l.is_empty())
                .map(|s| s.to_string())
                .collect(),
            _ => Vec::new(),
        };

        // Resolve a TS/JS import path against the importer's directory.
        let resolve_import = |importer_dir: &Path, raw: &str| -> Option<std::path::PathBuf> {
            if !raw.starts_with('.') {
                return None;
            }
            let candidate = importer_dir.join(raw);
            for ext in [".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ""] {
                let p = if ext.is_empty() {
                    candidate.clone()
                } else {
                    let mut s = candidate.as_os_str().to_os_string();
                    s.push(ext);
                    std::path::PathBuf::from(s)
                };
                if p.exists() {
                    return p.canonicalize().ok();
                }
                let idx = p.join("index.ts");
                if idx.exists() {
                    return idx.canonicalize().ok();
                }
            }
            None
        };

        let src_canon = src_abs.canonicalize().ok();
        let dst_canon = dst_abs.canonicalize().ok();

        // Match `import { ... } from "..."` and `import {...} from '...'`.
        let import_re = regex::Regex::new(
            r#"(?m)^(?P<indent>\s*)import\s*(?P<spec>\{[^}]*\})\s*from\s*['"](?P<path>[^'"]+)['"]\s*;?\s*$"#,
        )
        .map_err(|e| e.to_string())?;

        #[derive(Debug)]
        struct ImportEdit {
            file: String,
            new_text: String,
            summary: String,
        }
        let mut import_edits: Vec<ImportEdit> = Vec::new();

        for f in &candidate_files {
            if *f == src_rel || *f == dst_rel {
                continue;
            }
            let p = project_root.join(f);
            let txt = match std::fs::read_to_string(&p) {
                Ok(t) => t,
                Err(_) => continue,
            };
            let importer_dir = match p.parent() {
                Some(d) => d.to_path_buf(),
                None => continue,
            };
            let mut updated = String::with_capacity(txt.len());
            let mut last_end = 0;
            let mut changed = false;
            let mut summary = String::new();
            for cap in import_re.captures_iter(&txt) {
                let m = cap.get(0).unwrap();
                updated.push_str(&txt[last_end..m.start()]);
                last_end = m.end();
                let spec_raw = cap.name("spec").unwrap().as_str();
                let import_path = cap.name("path").unwrap().as_str();
                let indent = cap.name("indent").map(|s| s.as_str()).unwrap_or("");

                let resolved = resolve_import(&importer_dir, import_path);
                let importing_from_src = matches!(
                    (&resolved, &src_canon),
                    (Some(r), Some(s)) if r == s
                );

                let names: Vec<String> = spec_raw
                    .trim_start_matches('{')
                    .trim_end_matches('}')
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let mentions_symbol = names.iter().any(|n| {
                    let core = n.split_whitespace().next().unwrap_or(n);
                    core == symbol
                });

                if !mentions_symbol {
                    updated.push_str(m.as_str());
                    continue;
                }

                if !importing_from_src {
                    // Different file already provides this symbol — leave alone.
                    updated.push_str(m.as_str());
                    continue;
                }

                let new_path = match dst_canon
                    .as_ref()
                    .map(|dc| relative_import_path(&importer_dir, dc))
                {
                    Some(s) => s,
                    None => {
                        updated.push_str(m.as_str());
                        continue;
                    }
                };

                if names.len() == 1 {
                    let replacement =
                        format!("{}import {{ {} }} from '{}';", indent, names[0], new_path);
                    summary = format!("rewrite path: {} → {}", import_path, new_path);
                    updated.push_str(&replacement);
                    changed = true;
                } else {
                    // Split: keep others on the original path, add a new line for moved symbol.
                    let others: Vec<String> = names
                        .iter()
                        .filter(|n| {
                            let core = n.split_whitespace().next().unwrap_or(n);
                            core != symbol
                        })
                        .cloned()
                        .collect();
                    let kept = format!(
                        "{}import {{ {} }} from '{}';",
                        indent,
                        others.join(", "),
                        import_path
                    );
                    let added = format!("\n{}import {{ {} }} from '{}';", indent, symbol, new_path);
                    summary = format!(
                        "split import: keep {{ {} }} on '{}', add {{ {} }} from '{}'",
                        others.join(", "),
                        import_path,
                        symbol,
                        new_path
                    );
                    updated.push_str(&kept);
                    updated.push_str(&added);
                    changed = true;
                }
            }
            updated.push_str(&txt[last_end..]);

            if changed {
                import_edits.push(ImportEdit {
                    file: f.clone(),
                    new_text: updated,
                    summary,
                });
            }
        }

        // Build report.
        let mut out = String::new();
        out.push_str(&format!(
            "🚚 SAFE MOVE — {} ({}:{}) → {}\nMode: {}\n",
            symbol,
            src_rel,
            start_line + 1, // display as 1-indexed for humans
            dst_rel,
            if dry_run { "DRY RUN" } else { "APPLY" }
        ));
        out.push_str(&format!(
            "  source span: lines {}..{} ({} lines including doc/decorators)\n",
            block_start + 1,
            block_end,
            block_end - block_start
        ));
        out.push_str(&format!("  importers to rewrite: {}\n", import_edits.len()));
        for e in &import_edits {
            out.push_str(&format!("    - {}: {}\n", e.file, e.summary));
        }
        if import_edits.is_empty() {
            out.push_str("    (none — symbol is internal to its file)\n");
        }

        if dry_run {
            if dst_is_new {
                out.push_str(&format!(
                    "\n  destination '{}' will be created (does not exist yet)\n",
                    dst_rel
                ));
            }
            out.push_str("\nDRY RUN — no files written. Pass dry_run=false to apply.\n");
            return Ok(out);
        }

        // Apply: src, dst, then importers. Atomic per-file via tmp + rename.
        let write_atomic = |path: &Path, content: &str| -> Result<(), String> {
            let tmp = path.with_extension(format!(
                "{}.move.tmp",
                path.extension().and_then(|s| s.to_str()).unwrap_or("")
            ));
            std::fs::write(&tmp, content).map_err(|e| format!("write {}: {}", tmp.display(), e))?;
            std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {}", path.display(), e))?;
            Ok(())
        };

        write_atomic(&src_abs, &new_src_text)?;
        write_atomic(&dst_abs, &new_dst_text)?;
        for e in &import_edits {
            let p = project_root.join(&e.file);
            write_atomic(&p, &e.new_text)?;
        }
        self.log_provenance(
            "safe_move",
            "",
            "safe_move",
            import_edits.iter().map(|e| e.file.clone()).collect(),
            2 + import_edits.len(),
            "ok",
        );
        out.push_str(&format!(
            "\n✅ Applied: {} files updated (src, dst, {} importer{}).\n",
            2 + import_edits.len(),
            import_edits.len(),
            if import_edits.len() == 1 { "" } else { "s" }
        ));
        Ok(out)
    }

    /// code_verify_edit — pre-flight static safety check before applying an
    /// edit. Reports balance mismatches, syntax errors, signature drift, and
    /// callers that would break. Read-only.

    pub(super) async fn tool_verify_edit(&self, arguments: &Value) -> Result<String, String> {
        let name = arguments.get("name").and_then(|v| v.as_str());
        let new_body = arguments.get("new_body").and_then(|v| v.as_str());
        let file_arg = arguments.get("file").and_then(|v| v.as_str());
        let new_content = arguments.get("new_content").and_then(|v| v.as_str());

        let project_root = self.project_root.clone();

        let from_hint: Option<String> = arguments.get("from").and_then(|v| v.as_str()).map(|s| {
            let stripped = s.trim_start_matches("./");
            let p = std::path::Path::new(stripped);
            if p.is_absolute() {
                stripped.to_string()
            } else {
                project_root.join(stripped).to_string_lossy().into_owned()
            }
        });

        // Decide mode and produce: file_rel, old_text, new_text, optional_symbol
        struct Resolved {
            file_rel: String,
            old_text: String,
            new_text: String,
            symbol: Option<String>,
            old_signature: Option<Signature>,
            new_signature: Option<Signature>,
            old_param_count: Option<usize>,
            new_param_count: Option<usize>,
        }

        let resolved: Resolved = if let (Some(name), Some(new_body)) = (name, new_body) {
            // Mode 1: symbol replacement
            let store = self.store.read().await;
            let fns = store.query_fn_nodes().await.map_err(|e| e.to_string())?;
            drop(store);

            let mut candidates: Vec<(String, usize, usize)> = fns
                .iter()
                .filter(|(_, n, _, _, _)| n == name)
                .filter(|(_, _, file, _, _)| match &from_hint {
                    Some(f) => {
                        let rel = file.trim_start_matches("./");
                        file == f || file.ends_with(f.as_str()) || f.ends_with(rel)
                    }
                    None => true,
                })
                .map(|(_, _, file, s, e)| (file.clone(), *s as usize, *e as usize))
                .collect();
            candidates.sort();
            candidates.dedup();
            if candidates.is_empty() {
                return Err(format!("Symbol '{}' not found.", name));
            }
            if candidates.len() > 1 {
                let list: Vec<String> = candidates
                    .iter()
                    .map(|(f, s, _)| format!("  - {}:{}", f, s + 1))
                    .collect();
                return Err(format!(
                    "Symbol '{}' is defined in {} files. Pass `from` to disambiguate:\n{}",
                    name,
                    candidates.len(),
                    list.join("\n")
                ));
            }
            let (raw, start, end) = candidates.into_iter().next().unwrap();
            let abs = std::path::PathBuf::from(&raw);
            let abs = if abs.is_absolute() {
                abs
            } else {
                project_root.join(&raw)
            };
            let rel = abs
                .strip_prefix(&project_root)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or(raw.clone());
            let old_text =
                std::fs::read_to_string(&abs).map_err(|e| format!("read {}: {}", rel, e))?;
            let lines: Vec<&str> = old_text.lines().collect();
            if end >= lines.len() {
                return Err(format!("Span exceeds file length for {}.", rel));
            }
            // Build new file content: [..start) + new_body + (end..]
            let mut new_text = String::new();
            for l in &lines[..start] {
                new_text.push_str(l);
                new_text.push('\n');
            }
            new_text.push_str(new_body);
            if !new_body.ends_with('\n') {
                new_text.push('\n');
            }
            for l in &lines[end + 1..] {
                new_text.push_str(l);
                new_text.push('\n');
            }

            let old_body = lines[start..=end].join("\n");
            let old_sigs = extract_signatures(&rel, &old_body);
            let new_sigs = extract_signatures(&rel, new_body);
            let old_signature = old_sigs.iter().find(|s| s.name == name).cloned();
            let new_signature = new_sigs.iter().find(|s| s.name == name).cloned();
            let old_param_count = old_signature.as_ref().map(|s| count_params(&s.signature));
            let new_param_count = new_signature.as_ref().map(|s| count_params(&s.signature));

            Resolved {
                file_rel: rel,
                old_text,
                new_text,
                symbol: Some(name.to_string()),
                old_signature,
                new_signature,
                old_param_count,
                new_param_count,
            }
        } else if let (Some(file), Some(new_content)) = (file_arg, new_content) {
            // Mode 2: whole-file replacement
            let rel = file.trim_start_matches("./").to_string();
            let abs = project_root.join(&rel);
            let old_text =
                std::fs::read_to_string(&abs).map_err(|e| format!("read {}: {}", rel, e))?;
            Resolved {
                file_rel: rel,
                old_text,
                new_text: new_content.to_string(),
                symbol: None,
                old_signature: None,
                new_signature: None,
                old_param_count: None,
                new_param_count: None,
            }
        } else {
            return Err(
                "Either (name + new_body) or (file + new_content) must be provided.".to_string(),
            );
        };

        // ── Checks ─────────────────────────────────────────────────────────
        let mut issues: Vec<(&'static str, String)> = Vec::new(); // (severity, msg)

        // 1. Bracket balance — language-aware (skip braces inside strings/comments).
        let stripped_old = strip_strings_and_comments(&resolved.old_text, &resolved.file_rel);
        let stripped_new = strip_strings_and_comments(&resolved.new_text, &resolved.file_rel);
        for (open, close, name) in [
            ('{', '}', "braces"),
            ('(', ')', "parens"),
            ('[', ']', "brackets"),
        ] {
            let old_diff = stripped_old.matches(open).count() as i64
                - stripped_old.matches(close).count() as i64;
            let new_diff = stripped_new.matches(open).count() as i64
                - stripped_new.matches(close).count() as i64;
            if new_diff != old_diff {
                issues.push((
                    "FAIL",
                    format!(
                        "{} unbalanced (was {:+}, now {:+}) — likely truncated edit",
                        name, old_diff, new_diff
                    ),
                ));
            }
        }

        // 2. Tree-sitter parse: count error nodes before vs after. If the new
        //    content has more errors than the old, flag it.
        if let Ok((old_errs, new_errs)) =
            count_parse_errors(&resolved.file_rel, &resolved.old_text, &resolved.new_text)
            && new_errs > old_errs
        {
            issues.push((
                "FAIL",
                format!(
                    "tree-sitter detected {} new parse error{} ({} → {})",
                    new_errs - old_errs,
                    if new_errs - old_errs == 1 { "" } else { "s" },
                    old_errs,
                    new_errs
                ),
            ));
        }

        // 3. Signature drift (mode 1 only): compare param counts.
        if let (Some(old_n), Some(new_n)) = (resolved.old_param_count, resolved.new_param_count) {
            if new_n < old_n {
                issues.push((
                    "WARN",
                    format!(
                        "param count dropped from {} to {} — existing callers may pass extra args",
                        old_n, new_n
                    ),
                ));
            } else if new_n > old_n {
                issues.push((
                    "WARN",
                    format!(
                        "param count grew from {} to {} — existing callers may be missing args",
                        old_n, new_n
                    ),
                ));
            }
        }

        // 4. If signature changed at all and there are callers, list them.
        let mut callers_info = String::new();
        if let (Some(old_s), Some(new_s)) = (&resolved.old_signature, &resolved.new_signature)
            && old_s.signature != new_s.signature
            && let Some(sym) = &resolved.symbol
        {
            let store = self.store.read().await;
            let cs = store.get_callers(sym).await.map_err(|e| e.to_string())?;
            drop(store);
            if !cs.is_empty() {
                issues.push((
                    "WARN",
                    format!(
                        "signature changed; {} caller{} reference this symbol",
                        cs.len(),
                        if cs.len() == 1 { "" } else { "s" }
                    ),
                ));
                callers_info.push_str("\nCallers that may need updates:\n");
                for c in cs.iter().take(20) {
                    callers_info.push_str(&format!("  - {}\n", c));
                }
            }
        }

        // 5. Symbol still present? (catches accidental deletion in mode 1.)
        if let Some(sym) = &resolved.symbol {
            let new_sigs = extract_signatures(&resolved.file_rel, &resolved.new_text);
            if !new_sigs.iter().any(|s| &s.name == sym) {
                issues.push((
                    "FAIL",
                    format!("symbol '{}' is no longer defined in the new content", sym),
                ));
            }
        }

        // ── Format report ──────────────────────────────────────────────────
        let has_fail = issues.iter().any(|(s, _)| *s == "FAIL");
        let has_warn = issues.iter().any(|(s, _)| *s == "WARN");
        let verdict = if has_fail {
            "FAIL"
        } else if has_warn {
            "WARN"
        } else {
            "PASS"
        };

        let mut out = String::new();
        out.push_str(&format!("✅ VERIFY EDIT — {}\n", verdict));
        out.push_str(&format!(
            "  target: {}{}\n",
            resolved.file_rel,
            resolved
                .symbol
                .as_deref()
                .map(|s| format!(" ({})", s))
                .unwrap_or_default()
        ));
        out.push_str(&format!(
            "  size: {} → {} bytes\n",
            resolved.old_text.len(),
            resolved.new_text.len()
        ));

        if let (Some(old), Some(new)) = (&resolved.old_signature, &resolved.new_signature) {
            if old.signature != new.signature {
                out.push_str(&format!(
                    "  signature: {}  →  {}\n",
                    old.signature, new.signature
                ));
            } else {
                out.push_str("  signature: unchanged\n");
            }
        }

        if issues.is_empty() {
            out.push_str("\nNo issues detected. Safe to apply.\n");
        } else {
            out.push_str(&format!("\n{} issue(s):\n", issues.len()));
            for (sev, msg) in &issues {
                let icon = if *sev == "FAIL" { "❌" } else { "⚠️ " };
                out.push_str(&format!("  {} [{}] {}\n", icon, sev, msg));
            }
        }
        out.push_str(&callers_info);

        Ok(out)
    }

    /// code_slice — backward data-flow slice over a single function. Walks
    /// backward from `line`, building the set of lines whose right-hand-side
    /// identifiers transitively contribute to `variable`'s value at `line`.

    pub(super) async fn tool_slice(&self, arguments: &Value) -> Result<String, String> {
        use std::collections::HashSet;

        let fn_name = arguments
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing name")?;
        let variable = arguments
            .get("variable")
            .and_then(|v| v.as_str())
            .ok_or("Missing variable")?;
        let target_line = arguments
            .get("line")
            .and_then(|v| v.as_u64())
            .ok_or("Missing line")? as usize;
        let project_root = self.project_root.clone();

        let from_hint: Option<String> = arguments.get("from").and_then(|v| v.as_str()).map(|s| {
            let stripped = s.trim_start_matches("./");
            let p = std::path::Path::new(stripped);
            if p.is_absolute() {
                stripped.to_string()
            } else {
                project_root.join(stripped).to_string_lossy().into_owned()
            }
        });

        let store = self.store.read().await;
        let fns = store.query_fn_nodes().await.map_err(|e| e.to_string())?;
        drop(store);

        let mut candidates: Vec<(String, usize, usize)> = fns
            .iter()
            .filter(|(_, n, _, _, _)| n == fn_name)
            .filter(|(_, _, file, _, _)| match &from_hint {
                Some(f) => {
                    let rel = file.trim_start_matches("./");
                    file == f || file.ends_with(f.as_str()) || f.ends_with(rel)
                }
                None => true,
            })
            .map(|(_, _, file, s, e)| (file.clone(), *s as usize, *e as usize))
            .collect();
        candidates.sort();
        candidates.dedup();
        if candidates.is_empty() {
            return Err(format!("Function '{}' not found.", fn_name));
        }
        if candidates.len() > 1 {
            let list: Vec<String> = candidates
                .iter()
                .map(|(f, s, _)| format!("  - {}:{}", f, s + 1))
                .collect();
            return Err(format!(
                "Function '{}' is defined in {} files. Pass `from`:\n{}",
                fn_name,
                candidates.len(),
                list.join("\n")
            ));
        }
        let (raw, fn_start_0, fn_end_0) = candidates.into_iter().next().unwrap();
        let abs = std::path::PathBuf::from(&raw);
        let abs = if abs.is_absolute() {
            abs
        } else {
            project_root.join(&raw)
        };
        let rel = abs
            .strip_prefix(&project_root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or(raw.clone());

        let text = std::fs::read_to_string(&abs).map_err(|e| format!("read {}: {}", rel, e))?;
        let lines: Vec<&str> = text.lines().collect();
        let fn_start_1 = fn_start_0 + 1;
        let fn_end_1 = fn_end_0 + 1;
        if target_line < fn_start_1 || target_line > fn_end_1 {
            return Err(format!(
                "Line {} is outside function '{}' span (lines {}..{}).",
                target_line, fn_name, fn_start_1, fn_end_1
            ));
        }

        // Backward walk. We work on lines fn_start_1..=target_line (inclusive).
        // Keep a set of "live" identifiers we still need to trace. Start with
        // the target variable. For each line walked backward, if it assigns to
        // a live variable, the line goes into the slice and the RHS identifiers
        // become live too. Conditionals that surround an assigning block are
        // also pulled in (if/else/while/for guards on the assignment's parent).
        let mut live: HashSet<String> = HashSet::new();
        live.insert(variable.to_string());
        let mut slice_lines: HashSet<usize> = HashSet::new();
        let mut control_lines: HashSet<usize> = HashSet::new();

        // Pre-compute where each control structure starts; we attribute any
        // control-flow header to all assignments it dominates within the slice.
        // MVP heuristic: any line ending with "{" or ":" within the function
        // is a candidate header. We attach the most recent such header above
        // each kept line.

        let assign_re = regex::Regex::new(
            r"^(?P<indent>\s*)(?:(?:let|const|var)\s+(?:mut\s+)?)?(?P<lhs>[A-Za-z_$][\w$]*)\s*(?::[^=]*)?\s*(?P<op>[+\-*/%&|^]?=)\s*(?P<rhs>.+?)\s*;?\s*$",
        )
        .map_err(|e| e.to_string())?;
        let ident_re = regex::Regex::new(r"[A-Za-z_$][\w$]*").map_err(|e| e.to_string())?;

        let keywords: HashSet<&'static str> = [
            "true",
            "false",
            "null",
            "undefined",
            "None",
            "True",
            "False",
            "this",
            "self",
            "if",
            "else",
            "elif",
            "for",
            "while",
            "return",
            "let",
            "const",
            "var",
            "function",
            "def",
            "class",
            "new",
            "in",
            "of",
            "as",
            "and",
            "or",
            "not",
            "typeof",
            "instanceof",
            "void",
            "throw",
            "await",
            "async",
            "yield",
            "import",
            "from",
            "export",
            "default",
            "switch",
            "case",
            "break",
            "continue",
            "do",
            "try",
            "catch",
            "finally",
            "with",
            "lambda",
            "pass",
            "raise",
            "is",
            "global",
            "nonlocal",
            "fn",
            "pub",
            "use",
            "mut",
            "ref",
        ]
        .into_iter()
        .collect();

        let extract_idents = |s: &str| -> Vec<String> {
            ident_re
                .find_iter(s)
                .map(|m| m.as_str().to_string())
                .filter(|i| !keywords.contains(i.as_str()))
                .collect()
        };

        let mut idx = target_line;
        while idx >= fn_start_1 {
            let line = lines.get(idx - 1).copied().unwrap_or("");
            let trimmed = line.trim_start();
            // Match assignments (only contributes if LHS is live).
            if let Some(cap) = assign_re.captures(trimmed) {
                let lhs = cap.name("lhs").unwrap().as_str().to_string();
                let rhs = cap.name("rhs").unwrap().as_str();
                if live.contains(&lhs) {
                    slice_lines.insert(idx);
                    for id in extract_idents(rhs) {
                        live.insert(id);
                    }
                    // For mutating ops (`+=` etc.), the LHS itself is a dependency.
                    let op = cap.name("op").unwrap().as_str();
                    if op != "=" {
                        live.insert(lhs);
                    }
                }
            }
            // Track control headers (if/for/while) — pull them in if a
            // currently-kept slice line falls inside their body.
            let is_control_header = trimmed.starts_with("if ")
                || trimmed.starts_with("if(")
                || trimmed.starts_with("for ")
                || trimmed.starts_with("for(")
                || trimmed.starts_with("while ")
                || trimmed.starts_with("while(")
                || trimmed.starts_with("else");
            if is_control_header {
                // If any kept line is below this header and the function body
                // surrounding the header is still indented further, we'll
                // include this header too. Cheap heuristic: if any slice line
                // is below idx and within ~indent + body distance.
                let header_indent = line.len() - trimmed.len();
                let mut affects = false;
                for &kept in &slice_lines {
                    if kept > idx {
                        let kept_indent = lines
                            .get(kept - 1)
                            .map(|l| l.len() - l.trim_start().len())
                            .unwrap_or(0);
                        if kept_indent > header_indent {
                            affects = true;
                            break;
                        }
                    }
                }
                if affects {
                    control_lines.insert(idx);
                    // Pull control-condition idents into live set so we can
                    // trace what determined the conditional.
                    if let Some(p) = trimmed.find('(')
                        && let Some(q) = trimmed.rfind(')')
                        && q > p
                    {
                        for id in extract_idents(&trimmed[p + 1..q]) {
                            live.insert(id);
                        }
                    }
                }
            }
            if idx == 0 {
                break;
            }
            idx -= 1;
        }

        // ── Object-literal fallback ────────────────────────────────────────
        // If the regular backward walk found nothing and the target line
        // looks like an object-literal field (`name: value,`), the user is
        // probably asking "what value is being constructed at this point?"
        // — common pattern in TS where a function returns an inline literal.
        // We find the enclosing `{` and pull in every preceding sibling
        // field as a contributor; their RHS identifiers expand the slice
        // outward (control-flow + earlier let-assignments above the literal).
        let target_l = lines.get(target_line - 1).copied().unwrap_or("");
        let target_trim = target_l.trim_start();
        let target_indent = target_l.len() - target_trim.len();
        let looks_like_field = regex::Regex::new(r"^[A-Za-z_$][\w$]*\s*:")
            .map(|re| re.is_match(target_trim))
            .unwrap_or(false);

        if slice_lines.is_empty() && looks_like_field {
            // Walk backward from target_line to find the enclosing `{` —
            // it's the first line whose indent is less than target_indent
            // and ends with `{` (or `({`/`= {`/`return {`).
            let mut brace_open: Option<usize> = None;
            let mut i = target_line - 1;
            while i >= fn_start_1 {
                let l = lines.get(i - 1).copied().unwrap_or("");
                let lt = l.trim_start();
                let ind = l.len() - lt.len();
                if ind < target_indent && lt.contains('{') {
                    brace_open = Some(i);
                    break;
                }
                if i == 0 {
                    break;
                }
                i -= 1;
            }
            if let Some(open_line) = brace_open {
                // Pull in every "name: …" sibling field between (open_line, target_line].
                let field_re = regex::Regex::new(r"^\s*[A-Za-z_$][\w$]*\s*:").unwrap();
                for j in open_line..=target_line {
                    let l = lines.get(j - 1).copied().unwrap_or("");
                    let lt = l.trim_start();
                    let ind = l.len() - lt.len();
                    // Only direct fields (same indent as target), not nested objects
                    // unless they're the opening of the enclosing literal.
                    if j == open_line {
                        slice_lines.insert(j);
                        // Pull RHS idents from `let X = { ... ` or `return {` etc.
                        for id in extract_idents(lt) {
                            live.insert(id);
                        }
                    } else if ind == target_indent && field_re.is_match(lt) {
                        slice_lines.insert(j);
                        // RHS of the field — everything after the first `:`
                        if let Some(colon) = lt.find(':') {
                            for id in extract_idents(&lt[colon + 1..]) {
                                live.insert(id);
                            }
                        }
                    }
                }
                // Now do a second backward pass over the live set to capture
                // any `let X = …` declarations earlier in the function that
                // any field's RHS depends on (e.g. `i18nManifest`, `csp`).
                let mut idx2 = open_line;
                while idx2 > fn_start_1 {
                    idx2 -= 1;
                    let l = lines.get(idx2 - 1).copied().unwrap_or("");
                    let lt = l.trim_start();
                    if let Some(cap) = assign_re.captures(lt) {
                        let lhs = cap.name("lhs").unwrap().as_str();
                        if live.contains(lhs) {
                            slice_lines.insert(idx2);
                            if let Some(rhs) = cap.name("rhs") {
                                for id in extract_idents(rhs.as_str()) {
                                    live.insert(id);
                                }
                            }
                        }
                    }
                }
            }
        }

        // Combine slice + control lines, sort ascending.
        let mut all: Vec<usize> = slice_lines.union(&control_lines).copied().collect();
        all.sort();

        let mut out = String::new();
        out.push_str(&format!(
            "🔪 SLICE — variable `{}` at {}:{} inside `{}`\n",
            variable, rel, target_line, fn_name
        ));
        out.push_str(&format!(
            "  function span: lines {}..{} ({} lines)\n",
            fn_start_1,
            fn_end_1,
            fn_end_1 - fn_start_1 + 1
        ));
        if all.is_empty() {
            out.push_str(&format!(
                "\nNo contributing lines found. Either `{}` is a parameter, an import, or this MVP missed the assignment shape.\n",
                variable
            ));
            // Pass-through: at least show the target line so the answer is
            // useful even when our assignment regex didn't match.
            if target_line >= fn_start_1
                && target_line <= fn_end_1
                && let Some(l) = lines.get(target_line - 1)
            {
                out.push_str(&format!("  {:>5}: {}\n", target_line, l));
            }
            return Ok(out);
        }
        out.push_str(&format!(
            "\nContributing lines ({} of {} in function — {:.0}%):\n",
            all.len(),
            fn_end_1 - fn_start_1 + 1,
            100.0 * all.len() as f64 / (fn_end_1 - fn_start_1 + 1).max(1) as f64
        ));
        for ln in &all {
            let marker = if control_lines.contains(ln) {
                "↳"
            } else {
                " "
            };
            let body = lines.get(ln - 1).copied().unwrap_or("");
            out.push_str(&format!("  {} {:>5}: {}\n", marker, ln, body));
        }
        Ok(out)
    }

    /// code_dataflow - Intra-procedural def-use (data-flow) dependencies within
    /// a function. Reports, per variable, where it is defined (parameter or
    /// assignment) and every line that reads that definition. Language-aware:
    /// works for every language with a data-flow spec (Python, JS/TS/TSX, Rust,
    /// Go, Java, C#, Ruby, PHP, C, C++); others return a clear note. Read-only.
    pub(super) async fn tool_dataflow(&self, arguments: &Value) -> Result<String, String> {
        let fn_name = arguments
            .get("symbol")
            .or_else(|| arguments.get("name"))
            .and_then(|v| v.as_str())
            .ok_or("Missing symbol")?;
        let project_root = self.project_root.clone();

        let from_hint: Option<String> = arguments.get("from").and_then(|v| v.as_str()).map(|s| {
            let stripped = s.trim_start_matches("./");
            let p = std::path::Path::new(stripped);
            if p.is_absolute() {
                stripped.to_string()
            } else {
                project_root.join(stripped).to_string_lossy().into_owned()
            }
        });

        let store = self.store.read().await;
        let fns = store.query_fn_nodes().await.map_err(|e| e.to_string())?;
        drop(store);

        let mut candidates: Vec<(String, usize, usize)> = fns
            .iter()
            .filter(|(_, n, _, _, _)| n == fn_name)
            .filter(|(_, _, file, _, _)| match &from_hint {
                Some(f) => {
                    let rel = file.trim_start_matches("./");
                    file == f || file.ends_with(f.as_str()) || f.ends_with(rel)
                }
                None => true,
            })
            .map(|(_, _, file, s, e)| (file.clone(), *s as usize, *e as usize))
            .collect();
        candidates.sort();
        candidates.dedup();
        if candidates.is_empty() {
            return Err(format!("Function '{}' not found.", fn_name));
        }
        if candidates.len() > 1 {
            let list: Vec<String> = candidates
                .iter()
                .map(|(f, s, _)| format!("  - {}:{}", f, s + 1))
                .collect();
            return Err(format!(
                "Function '{}' is defined in {} files. Pass `from`:\n{}",
                fn_name,
                candidates.len(),
                list.join("\n")
            ));
        }
        let (raw, fn_start_0, fn_end_0) = candidates.into_iter().next().unwrap();
        let abs = std::path::PathBuf::from(&raw);
        let abs = if abs.is_absolute() {
            abs
        } else {
            project_root.join(&raw)
        };
        let rel = abs
            .strip_prefix(&project_root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or(raw.clone());

        // Language-aware: detect from the file extension and resolve with the
        // matching per-language spec. Unsupported languages return a clear note.
        let ext = rel.rsplit('.').next().unwrap_or("");
        let lang = crate::config::Language::from_extension(ext);
        if crate::dataflow_resolver::spec_for(lang).is_none() {
            return Ok(format!(
                "data-flow not yet supported for {:?} ('{}').",
                lang, rel
            ));
        }

        let text = std::fs::read_to_string(&abs).map_err(|e| format!("read {}: {}", rel, e))?;

        // Resolve def-use pairs for the target function, keeping only those
        // whose sites fall inside the function's line span (guards against a
        // same-named nested/sibling function elsewhere in the file).
        let fn_start_1 = fn_start_0 + 1;
        let fn_end_1 = fn_end_0 + 1;
        let mut pairs = crate::dataflow_resolver::resolve_named(&text, fn_name, lang);
        pairs.retain(|d| {
            d.def_line >= fn_start_1
                && d.def_line <= fn_end_1
                && d.use_line >= fn_start_1
                && d.use_line <= fn_end_1
        });

        if pairs.is_empty() {
            return Ok(format!(
                "No intra-function data-flow (def-use) edges found for `{}` in {} (lines {}..{}).",
                fn_name, rel, fn_start_1, fn_end_1
            ));
        }

        // Group by variable, preserving first-seen order.
        let mut order: Vec<String> = Vec::new();
        let mut by_var: std::collections::HashMap<String, (usize, Vec<usize>)> =
            std::collections::HashMap::new();
        for d in &pairs {
            let entry = by_var
                .entry(d.variable.clone())
                .or_insert_with(|| (d.def_line, Vec::new()));
            if entry.1.is_empty() && !order.contains(&d.variable) {
                order.push(d.variable.clone());
            }
            if !entry.1.contains(&d.use_line) {
                entry.1.push(d.use_line);
            }
        }

        let mut out = String::new();
        out.push_str(&format!(
            "Data-flow (def-use) for `{}` in {}:\n",
            fn_name, rel
        ));
        for var in &order {
            if let Some((def_line, uses)) = by_var.get(var) {
                let mut uses = uses.clone();
                uses.sort_unstable();
                let use_str: Vec<String> = uses.iter().map(|l| format!("L{}", l)).collect();
                out.push_str(&format!(
                    "  {}: def L{} -> use {}\n",
                    var,
                    def_line,
                    use_str.join(", ")
                ));
            }
        }
        out.push_str(&format!(
            "{} variable(s), {} def-use edge(s).\n",
            order.len(),
            pairs.len()
        ));
        Ok(out)
    }

    /// code_cfg - Intra-procedural control-flow (CFG) for a function. Reports the
    /// basic blocks and control edges — sequential/loop `FLOWS_TO`, `TRUE_BRANCH`/
    /// `FALSE_BRANCH` off conditionals, and `THROWS_TO` from a try region to its
    /// handlers. Language-aware: Python, JS/TS/TSX, Rust, Go, Java; others return
    /// a clear note. Read-only.
    pub(super) async fn tool_cpg(&self, arguments: &Value) -> Result<String, String> {
        let fn_name = arguments
            .get("symbol")
            .or_else(|| arguments.get("name"))
            .and_then(|v| v.as_str())
            .ok_or("Missing symbol")?;
        let project_root = self.project_root.clone();
        let from_hint: Option<String> = arguments.get("from").and_then(|v| v.as_str()).map(|s| {
            let stripped = s.trim_start_matches("./");
            let p = std::path::Path::new(stripped);
            if p.is_absolute() {
                stripped.to_string()
            } else {
                project_root.join(stripped).to_string_lossy().into_owned()
            }
        });
        let (fns, callees) = {
            let store = self.store.read().await;
            let fns = store.query_fn_nodes().await.map_err(|e| e.to_string())?;
            let callees = match &*store {
                crate::backend::Store::Cozo(cozo) => cozo.get_callees(fn_name).unwrap_or_default(),
                _ => Vec::new(),
            };
            (fns, callees)
        };
        let mut candidates: Vec<(String, usize, usize)> = fns
            .iter()
            .filter(|(_, n, _, _, _)| n == fn_name)
            .filter(|(_, _, file, _, _)| match &from_hint {
                Some(f) => {
                    let rel = file.trim_start_matches("./");
                    file == f || file.ends_with(f.as_str()) || f.ends_with(rel)
                }
                None => true,
            })
            .map(|(_, _, file, s, e)| (file.clone(), *s as usize, *e as usize))
            .collect();
        candidates.sort();
        candidates.dedup();
        if candidates.is_empty() {
            return Err(format!("Function '{}' not found.", fn_name));
        }
        if candidates.len() > 1 {
            let list: Vec<String> = candidates
                .iter()
                .map(|(f, s, _)| format!("  - {}:{}", f, s + 1))
                .collect();
            return Err(format!(
                "Function '{}' is defined in {} files. Pass `from`:\n{}",
                fn_name,
                candidates.len(),
                list.join("\n")
            ));
        }
        let (raw, _s0, _e0) = candidates.into_iter().next().unwrap();
        let abs = std::path::PathBuf::from(&raw);
        let abs = if abs.is_absolute() {
            abs
        } else {
            project_root.join(&raw)
        };
        let rel = abs
            .strip_prefix(&project_root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or(raw.clone());
        let ext = rel.rsplit('.').next().unwrap_or("");
        let lang = crate::config::Language::from_extension(ext);
        let text = std::fs::read_to_string(&abs).map_err(|e| format!("read {}: {}", rel, e))?;
        let view = crate::cpg::assemble(fn_name, lang, &text, callees);
        Ok(crate::cpg::format_cpg(&view))
    }

    pub(super) async fn tool_cfg(&self, arguments: &Value) -> Result<String, String> {
        let fn_name = arguments
            .get("symbol")
            .or_else(|| arguments.get("name"))
            .and_then(|v| v.as_str())
            .ok_or("Missing symbol")?;
        let project_root = self.project_root.clone();

        let from_hint: Option<String> = arguments.get("from").and_then(|v| v.as_str()).map(|s| {
            let stripped = s.trim_start_matches("./");
            let p = std::path::Path::new(stripped);
            if p.is_absolute() {
                stripped.to_string()
            } else {
                project_root.join(stripped).to_string_lossy().into_owned()
            }
        });

        let store = self.store.read().await;
        let fns = store.query_fn_nodes().await.map_err(|e| e.to_string())?;
        drop(store);

        let mut candidates: Vec<(String, usize, usize)> = fns
            .iter()
            .filter(|(_, n, _, _, _)| n == fn_name)
            .filter(|(_, _, file, _, _)| match &from_hint {
                Some(f) => {
                    let rel = file.trim_start_matches("./");
                    file == f || file.ends_with(f.as_str()) || f.ends_with(rel)
                }
                None => true,
            })
            .map(|(_, _, file, s, e)| (file.clone(), *s as usize, *e as usize))
            .collect();
        candidates.sort();
        candidates.dedup();
        if candidates.is_empty() {
            return Err(format!("Function '{}' not found.", fn_name));
        }
        if candidates.len() > 1 {
            let list: Vec<String> = candidates
                .iter()
                .map(|(f, s, _)| format!("  - {}:{}", f, s + 1))
                .collect();
            return Err(format!(
                "Function '{}' is defined in {} files. Pass `from`:\n{}",
                fn_name,
                candidates.len(),
                list.join("\n")
            ));
        }
        let (raw, fn_start_0, fn_end_0) = candidates.into_iter().next().unwrap();
        let abs = std::path::PathBuf::from(&raw);
        let abs = if abs.is_absolute() {
            abs
        } else {
            project_root.join(&raw)
        };
        let rel = abs
            .strip_prefix(&project_root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or(raw.clone());

        let ext = rel.rsplit('.').next().unwrap_or("");
        let lang = crate::config::Language::from_extension(ext);
        if crate::cfg_resolver::spec_for(lang).is_none() {
            return Ok(format!(
                "control-flow not yet supported for {:?} ('{}').",
                lang, rel
            ));
        }

        let text = std::fs::read_to_string(&abs).map_err(|e| format!("read {}: {}", rel, e))?;

        // Build the CFG for the target function, keeping only blocks whose line
        // falls inside the function's span (guards against a same-named sibling).
        let fn_start_1 = fn_start_0 + 1;
        let fn_end_1 = fn_end_0 + 1;
        let cfgs = crate::cfg_resolver::resolve_cfg_named(&text, fn_name, lang);
        let cfg = cfgs.into_iter().find(|c| {
            c.blocks
                .iter()
                .any(|b| b.line >= fn_start_1 && b.line <= fn_end_1)
        });
        let cfg = match cfg {
            Some(c) => c,
            None => {
                return Ok(format!(
                    "No control-flow blocks found for `{}` in {} (lines {}..{}).",
                    fn_name, rel, fn_start_1, fn_end_1
                ));
            }
        };

        // A short id → "label@line" map for readable edge rendering.
        let name_of = |id: &str| -> String {
            cfg.blocks
                .iter()
                .find(|b| b.id == id)
                .map(|b| format!("{}@L{}", b.label, b.line))
                .unwrap_or_else(|| id.to_string())
        };

        let mut out = String::new();
        out.push_str(&format!(
            "Control-flow (CFG) for `{}` in {}:\n",
            fn_name, rel
        ));
        out.push_str(&format!("Blocks ({}):\n", cfg.blocks.len()));
        for b in &cfg.blocks {
            out.push_str(&format!(
                "  {} — {}\n",
                format!("{}@L{}", b.label, b.line),
                b.id
            ));
        }
        out.push_str(&format!("Edges ({}):\n", cfg.edges.len()));
        for e in &cfg.edges {
            out.push_str(&format!(
                "  {} --{}--> {}\n",
                name_of(&e.source),
                e.relation.as_str(),
                name_of(&e.target)
            ));
        }
        Ok(out)
    }

    /// code_dead - Find potentially dead/unreachable code

    pub(super) async fn tool_rename_symbol(&self, arguments: &Value) -> Result<String, String> {
        let old_name = arguments
            .get("old_name")
            .and_then(|v| v.as_str())
            .ok_or("Missing old_name")?;
        let new_name = arguments
            .get("new_name")
            .and_then(|v| v.as_str())
            .ok_or("Missing new_name")?;
        let dry_run = arguments
            .get("dry_run")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        // Cross-project guard: only block writes; preview (dry_run) is fine.
        if !dry_run {
            self.require_same_project_root()?;
        }

        let mut output = String::new();
        output.push_str("🔄 RENAME SYMBOL\n");
        output.push_str("─".repeat(50).as_str());
        output.push_str("\n\n");

        output.push_str(&format!("Renaming: {} → {}\n", old_name, new_name));
        output.push_str(&format!(
            "Mode: {}\n\n",
            if dry_run {
                "DRY RUN (preview)"
            } else {
                "APPLY CHANGES"
            }
        ));

        // Find all references using graph
        let store = self.store.read().await;
        let refs = store
            .find_all_references(old_name)
            .await
            .map_err(|e| e.to_string())?;

        // Also search source files directly for references the graph may have missed
        let grep_result = std::process::Command::new("rg")
            .args([
                "-n",
                "--word-regexp",
                "--glob",
                "*.ts",
                "--glob",
                "*.tsx",
                "--glob",
                "*.js",
                "--glob",
                "*.jsx",
                "--glob",
                "*.rs",
                "--glob",
                "*.go",
                "--glob",
                "*.py",
                old_name,
            ])
            .current_dir(&self.project_root)
            .output();

        let mut locations: Vec<(String, usize, usize, String)> = Vec::new();

        // Add graph references
        for r in &refs {
            locations.push((
                r.file_path.clone(),
                r.start_line,
                r.start_col,
                r.ref_type.clone(),
            ));
        }

        // Add grep results (file-based references)
        if let Ok(result) = grep_result {
            let stdout = String::from_utf8_lossy(&result.stdout);
            for line in stdout.lines() {
                let parts: Vec<&str> = line.splitn(3, ':').collect();
                if parts.len() >= 3 {
                    let file = parts[0];
                    let line_num: usize = parts[1].parse().unwrap_or(0);
                    let content = parts[2];

                    // Calculate column
                    let col = content.find(old_name).unwrap_or(0);

                    // Deduplicate
                    if !locations
                        .iter()
                        .any(|(f, l, _, _)| f == file && *l == line_num)
                    {
                        locations.push((file.to_string(), line_num, col, "source".to_string()));
                    }
                }
            }
        }

        if locations.is_empty() {
            output.push_str("❌ No references found for symbol.\n");
            return Ok(output);
        }

        // Sort by file, then line (descending for safe editing)
        locations.sort_by(|a, b| {
            match a.0.cmp(&b.0) {
                std::cmp::Ordering::Equal => b.1.cmp(&a.1), // Descending line for safe edit
                other => other,
            }
        });

        output.push_str(&format!("Found {} locations:\n\n", locations.len()));

        // Group by file
        let mut by_file: HashMap<String, Vec<(usize, usize, String)>> = HashMap::new();
        for (file, line, col, ref_type) in &locations {
            by_file
                .entry(file.clone())
                .or_default()
                .push((*line, *col, ref_type.clone()));
        }

        for (file, refs) in &by_file {
            output.push_str(&format!("## {}\n", file));
            for (line, col, ref_type) in refs {
                output.push_str(&format!("  • Line {}, Col {} [{}]\n", line, col, ref_type));
            }
            output.push('\n');
        }

        if dry_run {
            output.push_str("─".repeat(50).as_str());
            output.push('\n');
            output.push_str("⚠️  DRY RUN - No changes made.\n");
            output.push_str("Set dry_run=false to apply changes.\n");
            return Ok(output);
        }

        // Apply: word-boundary regex replace per affected file. Word
        // boundaries protect against substring hits (e.g. renaming `greet`
        // shouldn't touch `greeting`). Files are read once, replaced in
        // memory, then atomic-rewritten via tmp + rename.
        let pattern = match regex::Regex::new(&format!(r"\b{}\b", regex::escape(old_name))) {
            Ok(re) => re,
            Err(e) => {
                output.push_str(&format!("Failed to build rename regex: {}\n", e));
                return Ok(output);
            }
        };

        let mut applied: Vec<(String, usize)> = Vec::new();
        let mut errors: Vec<(String, String)> = Vec::new();
        for file in by_file.keys() {
            let path = self.project_root.join(file);
            let content = match std::fs::read_to_string(&path) {
                Ok(s) => s,
                Err(e) => {
                    errors.push((file.clone(), e.to_string()));
                    continue;
                }
            };
            let replaced = pattern.replace_all(&content, new_name).into_owned();
            if replaced == content {
                continue;
            }
            let count = pattern.find_iter(&content).count();
            let tmp = path.with_extension(format!(
                "{}.rename.tmp",
                path.extension().and_then(|s| s.to_str()).unwrap_or("")
            ));
            if let Err(e) = std::fs::write(&tmp, replaced) {
                errors.push((file.clone(), e.to_string()));
                continue;
            }
            if let Err(e) = std::fs::rename(&tmp, &path) {
                errors.push((file.clone(), e.to_string()));
                continue;
            }
            applied.push((file.clone(), count));
        }

        output.push_str("─".repeat(50).as_str());
        output.push('\n');
        if applied.is_empty() && errors.is_empty() {
            output.push_str("⚠️  No files were modified — symbol may already use the new name.\n");
        } else {
            if !applied.is_empty() {
                self.log_provenance(
                    "rename_symbol",
                    "",
                    &format!("rename {} -> {}", old_name, new_name),
                    applied.iter().map(|(f, _)| f.clone()).collect(),
                    applied.len(),
                    "ok",
                );
            }
            output.push_str(&format!("✅ APPLIED — {} file(s) edited:\n", applied.len()));
            for (f, c) in &applied {
                output.push_str(&format!(
                    "  • {} ({} occurrence{})\n",
                    f,
                    c,
                    if *c == 1 { "" } else { "s" }
                ));
            }
            if !errors.is_empty() {
                output.push_str("\n❌ Errors:\n");
                for (f, e) in &errors {
                    output.push_str(&format!("  • {}: {}\n", f, e));
                }
            }
            output
                .push_str("\nReindex with `gng watch .` (or restart MCP) to refresh the graph.\n");
        }

        Ok(output)
    }

    /// code_propagate v2 — full-coverage callsite surface.
    ///
    /// Tags every match instead of silently filtering. Output buckets:
    /// `callsites` (full ctx — for kind=call/method_def), `definitions`
    /// (signature line), `mentions` (in_comment/in_string/indirect — short
    /// snippet only), `import_lines` (per-file). Drops the language-glob
    /// whitelist; relies on ripgrep's default `.gitignore` behavior. Pass
    /// `compact=true` for the 0.8.2 shape (callsites only).

    /// True when `path` is prose/documentation rather than source code. A
    /// `symbol(` hit in such a file is descriptive text — e.g. "`reactive(...)`
    /// now does X" in a CHANGELOG — not a real invocation, so propagate must
    /// report it as a `mention`, never a `call`/`method_def` to rewrite.
    /// (GANGLIA_TEST_REPORT §3 / P1#5: prose false positives.)
    fn is_prose_file(path: &str) -> bool {
        let p = std::path::Path::new(path);
        if let Some(ext) = p.extension().and_then(|e| e.to_str())
            && matches!(
                ext.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "mdx" | "rst" | "txt" | "text" | "adoc" | "asciidoc" | "org"
            )
        {
            return true;
        }
        // Extensionless docs (CHANGELOG, README, LICENSE, …).
        let stem = p
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        matches!(
            stem.as_str(),
            "changelog"
                | "readme"
                | "license"
                | "licence"
                | "contributing"
                | "authors"
                | "notice"
                | "code_of_conduct"
        )
    }

    pub(super) async fn tool_propagate(&self, arguments: &Value) -> Result<String, String> {
        let symbol = arguments
            .get("symbol")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'symbol'")?;
        let file_filter = arguments.get("file").and_then(|v| v.as_str());
        let context_lines = arguments
            .get("context_lines")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(100) as usize;
        let include_indirect = arguments
            .get("include_indirect")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let compact = arguments
            .get("compact")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Preflight: rg is required — check availability before any search.
        if std::process::Command::new("rg")
            .arg("--version")
            .output()
            .is_err()
        {
            return Err(format!(
                "code_propagate requires ripgrep (rg) which is not installed or not on PATH.\n{}",
                Self::install_hint("rg")
            ));
        }

        // Primary pattern — `symbol(`. Drop the language-glob whitelist; rely
        // on rg's default .gitignore exclusion. This picks up Markdown, YAML,
        // .vue, .svelte, exotic languages that 0.8.2 silently skipped.
        let pattern = format!(r"\b{}\s*\(", regex::escape(symbol));
        let rg = std::process::Command::new("rg")
            .args(["--vimgrep", "--no-heading", &pattern])
            .current_dir(&self.project_root)
            .output()
            .map_err(|e| format!("ripgrep failed: {}", e))?;
        let primary = String::from_utf8_lossy(&rg.stdout).into_owned();

        // Secondary pattern (opt-in) — `symbol.call(` / `.apply(` / `.bind(`.
        let indirect_raw = if include_indirect {
            let pat2 = format!(r"\b{}\.(?:call|apply|bind)\s*\(", regex::escape(symbol));
            std::process::Command::new("rg")
                .args(["--vimgrep", "--no-heading", &pat2])
                .current_dir(&self.project_root)
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };

        let mut file_cache: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        let mut callsites: Vec<Value> = Vec::new();
        let mut definitions: Vec<Value> = Vec::new();
        let mut mentions: Vec<Value> = Vec::new();
        let mut by_file_count: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut summary_counts = serde_json::Map::new();
        let bump = |k: &str, m: &mut serde_json::Map<String, Value>| {
            let cur = m.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
            m.insert(k.to_string(), Value::from(cur + 1));
        };

        // Process primary hits (kind=call / definition / method_def / mention).
        for line in primary.lines() {
            let mut parts = line.splitn(4, ':');
            let file = match parts.next() {
                Some(f) => f,
                None => continue,
            };
            let lineno: usize = match parts.next().and_then(|s| s.parse().ok()) {
                Some(n) => n,
                None => continue,
            };
            let col: usize = match parts.next().and_then(|s| s.parse().ok()) {
                Some(n) => n,
                None => continue,
            };
            let _matched = parts.next().unwrap_or("");
            if file_filter.map(|f| !file.contains(f)).unwrap_or(false) {
                continue;
            }

            let lines_vec: &Vec<String> = match file_cache.get(file) {
                Some(v) => v,
                None => {
                    let path = self.project_root.join(file);
                    let content = match std::fs::read_to_string(&path) {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    let owned: Vec<String> = content.lines().map(|s| s.to_string()).collect();
                    file_cache.insert(file.to_string(), owned);
                    file_cache.get(file).unwrap()
                }
            };
            if lineno == 0 || lineno > lines_vec.len() {
                continue;
            }
            let main_line = &lines_vec[lineno - 1];

            // Prose/docs (CHANGELOG.md, README, …) never contain real calls —
            // a `symbol(` there is descriptive text. Report as a mention so a
            // propagate rewrite never tries to patch documentation.
            if Self::is_prose_file(file) {
                bump("in_doc", &mut summary_counts);
                mentions.push(json!({
                    "file": file,
                    "line": lineno,
                    "kind": "in_doc",
                    "snippet": main_line.trim(),
                }));
                continue;
            }

            // Classify.
            let kind = classify_match(main_line, col.saturating_sub(1));

            match kind {
                MatchKind::Definition => {
                    bump("definitions", &mut summary_counts);
                    definitions.push(json!({
                        "file": file,
                        "line": lineno,
                        "signature": main_line.trim(),
                    }));
                }
                MatchKind::MethodDef => {
                    bump("method_defs", &mut summary_counts);
                    // Method defs go into callsites too — agent rewrites the
                    // body alongside callers when the signature shifts.
                    let ctx_start = (lineno - 1).saturating_sub(context_lines);
                    let ctx_end = (lineno + context_lines).min(lines_vec.len());
                    callsites.push(json!({
                        "file": file,
                        "line": lineno,
                        "col": col,
                        "kind": "method_def",
                        "current_call": main_line.trim(),
                        "args_text": "",
                        "ctx_before": lines_vec[ctx_start..lineno - 1].to_vec(),
                        "ctx_after":  lines_vec[lineno..ctx_end].to_vec(),
                    }));
                    *by_file_count.entry(file.to_string()).or_insert(0) += 1;
                }
                MatchKind::InComment => {
                    bump("in_comment", &mut summary_counts);
                    mentions.push(json!({
                        "file": file,
                        "line": lineno,
                        "kind": "in_comment",
                        "snippet": main_line.trim(),
                    }));
                }
                MatchKind::InString => {
                    bump("in_string", &mut summary_counts);
                    mentions.push(json!({
                        "file": file,
                        "line": lineno,
                        "kind": "in_string",
                        "snippet": main_line.trim(),
                    }));
                }
                MatchKind::Call => {
                    if callsites.len() >= limit {
                        continue;
                    }
                    let (current_call, args_text) =
                        extract_call_at(lines_vec, lineno - 1, col.saturating_sub(1), symbol)
                            .unwrap_or_else(|| (main_line.trim().to_string(), String::new()));
                    let ctx_start = (lineno - 1).saturating_sub(context_lines);
                    let ctx_end = (lineno + context_lines).min(lines_vec.len());
                    bump("callsites", &mut summary_counts);
                    *by_file_count.entry(file.to_string()).or_insert(0) += 1;
                    callsites.push(json!({
                        "file": file,
                        "line": lineno,
                        "col": col,
                        "kind": "call",
                        "current_call": current_call,
                        "args_text": args_text,
                        "ctx_before": lines_vec[ctx_start..lineno - 1].to_vec(),
                        "ctx_after":  lines_vec[lineno..ctx_end].to_vec(),
                    }));
                }
            }
        }

        // Process indirect hits (.call/.apply/.bind).
        for line in indirect_raw.lines() {
            let mut parts = line.splitn(4, ':');
            let file = match parts.next() {
                Some(f) => f,
                None => continue,
            };
            let lineno: usize = match parts.next().and_then(|s| s.parse().ok()) {
                Some(n) => n,
                None => continue,
            };
            let _col: usize = match parts.next().and_then(|s| s.parse().ok()) {
                Some(n) => n,
                None => continue,
            };
            let _matched = parts.next().unwrap_or("");
            if file_filter.map(|f| !file.contains(f)).unwrap_or(false) {
                continue;
            }
            // Reuse cache if we already loaded this file.
            let lines_vec: &Vec<String> = match file_cache.get(file) {
                Some(v) => v,
                None => {
                    let path = self.project_root.join(file);
                    let content = match std::fs::read_to_string(&path) {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    let owned: Vec<String> = content.lines().map(|s| s.to_string()).collect();
                    file_cache.insert(file.to_string(), owned);
                    file_cache.get(file).unwrap()
                }
            };
            if lineno == 0 || lineno > lines_vec.len() {
                continue;
            }
            bump("indirect", &mut summary_counts);
            mentions.push(json!({
                "file": file,
                "line": lineno,
                "kind": "indirect",
                "snippet": lines_vec[lineno - 1].trim(),
            }));
        }

        // Per-file import lines — small ripgrep query for `import|from|use|require`
        // referencing the symbol. One pass over the affected file set.
        let mut import_lines = serde_json::Map::new();
        if !compact {
            let import_pat = format!(
                r"^\s*(?:import|from|use|require|using).*\b{}\b",
                regex::escape(symbol)
            );
            for file in file_cache.keys() {
                if let Some(content) = file_cache.get(file)
                    && let Ok(re) = regex::Regex::new(&import_pat)
                {
                    for ln in content.iter() {
                        if re.is_match(ln) {
                            import_lines.insert(file.clone(), Value::String(ln.trim().to_string()));
                            break;
                        }
                    }
                }
            }
        }

        // Excluded count (gitignored files that DO contain the symbol). Cheap
        // aggregate via `rg --no-ignore --count` minus the visible count.
        let mut excluded_count: u64 = 0;
        if !compact {
            let total = std::process::Command::new("rg")
                .args(["--no-ignore", "--count-matches", &pattern])
                .current_dir(&self.project_root)
                .output()
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .filter_map(|l| l.rsplit(':').next()?.parse::<u64>().ok())
                        .sum::<u64>()
                })
                .unwrap_or(0);
            let visible: u64 = primary.lines().count() as u64;
            excluded_count = total.saturating_sub(visible);
            if excluded_count > 0 {
                summary_counts.insert(
                    "excluded_by_gitignore".to_string(),
                    Value::from(excluded_count),
                );
            }
        }

        // Current signature lookup from the graph.
        let store = self.store.read().await;
        let nodes = store.query_all_nodes().await.map_err(|e| e.to_string())?;
        drop(store);
        let current_signature = nodes
            .iter()
            .find(|n| n.1 == symbol && (n.2 == "FUNCTION" || n.2 == "METHOD" || n.2 == "CLASS"))
            .map(|n| format!("{} (defined at {}:{})", n.1, n.3, n.4))
            .unwrap_or_else(|| format!("{} (definition not found in graph)", symbol));

        // Build the response. compact=true returns the 0.8.2 shape exactly;
        // default returns the full v2 structure.
        let payload = if compact {
            json!({
                "symbol": symbol,
                "current_signature": current_signature,
                "total_callsites": callsites.len(),
                "files_affected": by_file_count.len(),
                "by_file": by_file_count,
                "callsites": callsites,
            })
        } else {
            json!({
                "symbol": symbol,
                "current_signature": current_signature,
                "summary": Value::Object(summary_counts.clone()),
                "callsites": callsites,
                "definitions": definitions,
                "mentions": mentions,
                "import_lines": Value::Object(import_lines),
                "files_affected": by_file_count.len(),
                "by_file": by_file_count,
            })
        };

        let body =
            serde_json::to_string_pretty(&payload).map_err(|e| format!("serialize: {}", e))?;
        Ok(format!(
            "🔁 CODE_PROPAGATE — {} callsites · {} defs · {} mentions across {} files{}\n{}\n{}",
            callsites.len(),
            definitions.len(),
            mentions.len(),
            by_file_count.len(),
            if excluded_count > 0 {
                format!(" (+{} in .gitignored)", excluded_count)
            } else {
                String::new()
            },
            "─".repeat(50),
            body
        ))
    }

    /// code_apply_batch — atomic multi-file edit primitive.
    ///
    /// Replaces the 1000×Edit() pattern. Validates every edit before writing
    /// any of them. On success, snapshots pre-edit content under
    /// `.gng/snapshots/<op_id>/`, applies all edits, optionally re-parses
    /// each touched file to catch syntax breakage, appends to history.
    /// Returns the op_id and a `revert_command` the agent can invoke if
    /// the batch turns out to be wrong.

    pub(super) async fn tool_apply_batch(&self, arguments: &Value) -> Result<String, String> {
        use serde::Deserialize;
        self.require_same_project_root()?;

        #[derive(Deserialize)]
        struct EditSpec {
            file: String,
            line: usize,
            #[serde(default)]
            old: String,
            #[serde(default)]
            new: String,
        }

        let message = arguments
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("apply_batch")
            .to_string();
        let verify = arguments
            .get("verify")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let edits_val = arguments.get("edits").ok_or("Missing 'edits' array")?;
        let edits: Vec<EditSpec> = serde_json::from_value(edits_val.clone())
            .map_err(|e| format!("invalid 'edits' shape: {}", e))?;
        if edits.is_empty() {
            return Err("'edits' array is empty".to_string());
        }

        // Danger-zone enforcement (Project Viewport policy). Refuse the
        // entire batch when ANY edited file matches a danger-zone glob —
        // partial application is worse than no application.
        let edit_paths: Vec<&str> = edits.iter().map(|e| e.file.as_str()).collect();
        self.check_danger_zone(&edit_paths)?;

        let project_root = self.project_root.clone();

        // Group by file. Within each file, collect (line, old, new) tuples.
        let mut by_file: std::collections::BTreeMap<String, Vec<(usize, String, String)>> =
            std::collections::BTreeMap::new();
        for e in edits.iter() {
            by_file
                .entry(e.file.clone())
                .or_default()
                .push((e.line, e.old.clone(), e.new.clone()));
        }

        // PASS 1: validate every edit against the current file content.
        // Build the post-edit buffer in memory; if anything fails, abort
        // before touching disk.
        let mut staged: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        let mut validation_errors: Vec<String> = Vec::new();
        for (rel, file_edits) in by_file.iter_mut() {
            let abs = project_root.join(rel);
            let original = match std::fs::read_to_string(&abs) {
                Ok(s) => s,
                Err(e) => {
                    validation_errors.push(format!("{}: read failed ({})", rel, e));
                    continue;
                }
            };

            // Sort edits by line DESC so applying earlier ones doesn't shift
            // the lines of later ones. Stable sort preserves agent-supplied
            // order within a single line (rare but possible).
            file_edits.sort_by(|a, b| b.0.cmp(&a.0));

            let mut lines: Vec<String> = original.split('\n').map(|s| s.to_string()).collect();
            let mut file_ok = true;
            for (line, old, new) in file_edits.iter() {
                if *line == 0 || *line > lines.len() {
                    validation_errors.push(format!(
                        "{}:{} — line out of range (file has {} lines)",
                        rel,
                        line,
                        lines.len()
                    ));
                    file_ok = false;
                    continue;
                }
                // Multi-line `old`? Match across the slice of lines starting
                // at `line - 1`, length = number of lines in `old`. Single-line
                // `old` keeps the original fast path.
                let old_line_count = old.matches('\n').count() + 1;
                if old_line_count > 1 {
                    let end = (*line - 1).saturating_add(old_line_count);
                    if end > lines.len() {
                        validation_errors.push(format!(
                            "{}:{} — multi-line old needs {} lines but file only has {}",
                            rel,
                            line,
                            old_line_count,
                            lines.len()
                        ));
                        file_ok = false;
                        continue;
                    }
                    let target_block = lines[*line - 1..end].join("\n");
                    let occurrences = target_block.matches(old.as_str()).count();
                    if occurrences == 0 {
                        validation_errors.push(format!(
                            "{}:{} — multi-line old not found in {}-line block starting here. \
                             Looking for: {:?}",
                            rel, line, old_line_count, old
                        ));
                        file_ok = false;
                        continue;
                    }
                    if occurrences > 1 {
                        validation_errors.push(format!(
                            "{}:{} — multi-line old appears {} times in target block",
                            rel, line, occurrences
                        ));
                        file_ok = false;
                        continue;
                    }
                    let replaced_block = target_block.replacen(old.as_str(), new.as_str(), 1);
                    let new_lines: Vec<String> =
                        replaced_block.split('\n').map(|s| s.to_string()).collect();
                    lines.splice(*line - 1..end, new_lines);
                    continue;
                }

                let target = &lines[*line - 1];
                let occurrences = target.matches(old.as_str()).count();
                if occurrences == 0 {
                    validation_errors.push(format!(
                        "{}:{} — old text not found on line. Looking for: {:?}",
                        rel, line, old
                    ));
                    file_ok = false;
                    continue;
                }
                if occurrences > 1 {
                    validation_errors.push(format!(
                        "{}:{} — old text appears {} times on the same line; need uniqueness for safe replace",
                        rel, line, occurrences
                    ));
                    file_ok = false;
                    continue;
                }
                let replaced = target.replacen(old.as_str(), new.as_str(), 1);
                lines[*line - 1] = replaced;
            }
            if file_ok {
                staged.insert(rel.clone(), lines.join("\n"));
            }
        }

        if !validation_errors.is_empty() {
            let body = serde_json::json!({
                "status": "validation_failed",
                "errors": validation_errors,
                "applied": 0,
                "files_modified": 0,
            });
            return Ok(format!(
                "❌ APPLY_BATCH — validation failed before any writes\n{}\n{}",
                "─".repeat(50),
                serde_json::to_string_pretty(&body).unwrap_or_default()
            ));
        }

        // PASS 2: snapshot pre-edit content so revert is one call.
        let op_id = crate::snapshot::Snapshot::new_op_id();
        let file_list: Vec<String> = staged.keys().cloned().collect();
        let _manifest =
            crate::snapshot::Snapshot::create(&project_root, &op_id, &message, &file_list)
                .map_err(|e| format!("snapshot failed (no edits applied): {}", e))?;

        // PASS 3: write the post-edit buffers.
        for (rel, content) in &staged {
            let abs = project_root.join(rel);
            std::fs::write(&abs, content).map_err(|e| format!("write {}: {}", rel, e))?;
        }

        // PASS 4: optional syntax verify. If a file no longer parses or
        // gained ERROR nodes, auto-revert and return the failure list.
        let mut verify_failures: Vec<String> = Vec::new();
        if verify {
            for rel in &file_list {
                let abs = project_root.join(rel);
                if let Some(err_count) = parse_error_count(&abs)
                    && err_count > 0
                {
                    verify_failures.push(format!(
                        "{}: {} parse error nodes after edit",
                        rel, err_count
                    ));
                }
            }
        }
        if !verify_failures.is_empty() {
            // Auto-revert: restore from the snapshot we just took.
            let _ = crate::snapshot::Snapshot::restore(&project_root, &op_id);
            self.log_provenance(
                "apply_batch",
                &op_id,
                &message,
                file_list.clone(),
                edits.len(),
                "verify_failed_reverted",
            );
            let body = serde_json::json!({
                "status": "verify_failed_reverted",
                "op_id": op_id,
                "errors": verify_failures,
            });
            return Ok(format!(
                "↩️  APPLY_BATCH — verify failed, all edits reverted\n{}\n{}",
                "─".repeat(50),
                serde_json::to_string_pretty(&body).unwrap_or_default()
            ));
        }

        // History entry + GC.
        let entry = crate::snapshot::HistoryEntry {
            op_id: op_id.clone(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            message: message.clone(),
            kind: "apply".to_string(),
            edit_count: edits.len(),
            file_count: file_list.len(),
            reverts: None,
        };
        crate::snapshot::History::append(&project_root, &entry)
            .map_err(|e| format!("history append: {}", e))?;
        let (max_ops, max_bytes) = crate::snapshot::gc_limits();
        let _ = crate::snapshot::History::gc(&project_root, max_ops, max_bytes);

        self.log_provenance(
            "apply_batch",
            &op_id,
            &message,
            file_list.clone(),
            edits.len(),
            "ok",
        );

        let body = serde_json::json!({
            "status": "ok",
            "op_id": op_id,
            "applied": edits.len(),
            "files_modified": file_list.len(),
            "verified": if verify { "all_pass" } else { "skipped" },
            "revert_command": format!("code_revert(op_id=\"{}\")", op_id),
        });
        Ok(format!(
            "✅ APPLY_BATCH — {} edits across {} files (op_id: {})\n{}\n{}",
            edits.len(),
            file_list.len(),
            op_id,
            "─".repeat(50),
            serde_json::to_string_pretty(&body).unwrap_or_default()
        ))
    }

    /// code_history — list recent apply_batch operations from
    /// `.gng/history.jsonl`. Newest first. Pass `op_id` to dump the manifest
    /// of one specific op.

    pub(super) async fn tool_history(&self, arguments: &Value) -> Result<String, String> {
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(20) as usize;
        let op_id = arguments.get("op_id").and_then(|v| v.as_str());
        let project_root = self.project_root.clone();

        if let Some(op) = op_id {
            // Detail view — dump the manifest.
            let m = crate::snapshot::Snapshot::load(&project_root, op)
                .map_err(|e| format!("load manifest: {}", e))?;
            let body = serde_json::to_string_pretty(&m).unwrap_or_default();
            return Ok(format!("📄 OP {}\n{}\n{}", op, "─".repeat(50), body));
        }

        let entries = crate::snapshot::History::list(&project_root, limit)
            .map_err(|e| format!("read history: {}", e))?;
        if entries.is_empty() {
            return Ok(
                "🕓 OPERATION HISTORY\n(empty — no apply_batch operations recorded yet)"
                    .to_string(),
            );
        }
        let mut out = String::new();
        out.push_str("🕓 OPERATION HISTORY\n");
        out.push_str(&"─".repeat(50));
        out.push('\n');
        for e in &entries {
            let revert_marker = if e.kind == "revert" {
                format!(" ↩ reverts {}", e.reverts.as_deref().unwrap_or("?"))
            } else {
                String::new()
            };
            out.push_str(&format!(
                "{}  {} edits / {} files  \"{}\"{}\n",
                e.op_id, e.edit_count, e.file_count, e.message, revert_marker
            ));
        }
        out.push_str("\nUse code_history(op_id=\"...\") to inspect a specific op.\n");
        out.push_str("Use code_revert(op_id=\"...\") to roll back.\n");
        Ok(out)
    }

    /// code_revert — restore every file in the snapshot for `op_id`.
    /// Appends a `revert` entry to history so the action itself is logged.

    pub(super) async fn tool_revert(&self, arguments: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let op_id = arguments
            .get("op_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'op_id'")?;
        let project_root = self.project_root.clone();

        let manifest = crate::snapshot::Snapshot::load(&project_root, op_id)
            .map_err(|e| format!("load manifest: {}", e))?;

        // Danger-zone enforcement (Project Viewport policy). A revert
        // overwrites the current contents of every file in the snapshot
        // with the saved version — so it's a write to those exact paths
        // and must obey the same gate as apply_batch/safe_move.
        let revert_paths: Vec<&str> = manifest.files.iter().map(|e| e.rel.as_str()).collect();
        self.check_danger_zone(&revert_paths)?;

        let restored = crate::snapshot::Snapshot::restore(&project_root, op_id)
            .map_err(|e| format!("restore: {}", e))?;

        let entry = crate::snapshot::HistoryEntry {
            op_id: crate::snapshot::Snapshot::new_op_id(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            message: format!("revert of {}", op_id),
            kind: "revert".to_string(),
            edit_count: restored.len(),
            file_count: restored.len(),
            reverts: Some(op_id.to_string()),
        };
        let _ = crate::snapshot::History::append(&project_root, &entry);
        self.log_provenance(
            "revert",
            op_id,
            &format!("revert of {}", op_id),
            manifest.files.iter().map(|e| e.rel.clone()).collect(),
            restored.len(),
            "reverted",
        );

        let body = serde_json::json!({
            "status": "reverted",
            "op_id": op_id,
            "files_restored": restored.len(),
            "files": restored,
            "original_message": manifest.message,
            "original_timestamp": manifest.timestamp,
        });
        Ok(format!(
            "↩️  REVERTED — {} files restored from op {}\n{}\n{}",
            restored.len(),
            op_id,
            "─".repeat(50),
            serde_json::to_string_pretty(&body).unwrap_or_default()
        ))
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

    // Audit issue 06: language-restricted tools must return a clean
    // "unsupported" message on non-JS projects, never a hard error — and the
    // guard must not misfire on pure-JS projects (safe_move handles .js too).
    #[tokio::test]
    async fn safe_move_python_project_gets_clean_language_message() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.py"), "def url_for():\n    pass\n").unwrap();
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let s = McpServer::new(crate::backend::Store::Cozo(cozo), dir.path().to_path_buf());
        let out = s
            .tool_safe_move(&json!({ "name": "url_for", "to": "src/x.py", "dry_run": true }))
            .await
            .expect("must be a clean message, not a hard error");
        assert!(
            out.contains("TypeScript/JavaScript only"),
            "missing language hint: {out}"
        );
    }

    #[tokio::test]
    async fn safe_move_js_only_project_passes_language_guard() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.js"), "function f() {}\n").unwrap();
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let s = McpServer::new(crate::backend::Store::Cozo(cozo), dir.path().to_path_buf());
        // The symbol isn't in the (empty) graph so the call errs later — but it
        // must get PAST the language guard on a .js-only project.
        let res = s
            .tool_safe_move(&json!({ "name": "f", "to": "lib/f.js", "dry_run": true }))
            .await;
        let text = match res {
            Ok(t) => t,
            Err(e) => e,
        };
        assert!(
            !text.contains("TypeScript/JavaScript only"),
            "guard misfired on a JS-only project: {text}"
        );
    }

    // Regression: code_propagate must treat prose/doc hits as mentions, not
    // calls (GANGLIA_TEST_REPORT §3 — `reactive(...)` in CHANGELOG.md was a
    // false-positive callsite).
    #[test]
    fn is_prose_file_flags_docs_not_code() {
        for p in [
            "CHANGELOG.md",
            "docs/guide.md",
            "README",
            "README.markdown",
            "notes.mdx",
            "spec.rst",
            "scratch.txt",
            "LICENSE",
            "CONTRIBUTING",
            "./src/../CHANGELOG.md",
        ] {
            assert!(McpServer::is_prose_file(p), "{p} should be prose");
        }
        for p in [
            "src/main.rs",
            "src/reactive.ts",
            "app.py",
            "index.js",
            "lib.go",
            "Component.svelte",
            "config.yaml",
            "data.json",
        ] {
            assert!(!McpServer::is_prose_file(p), "{p} should be code/config");
        }
    }

    // End-to-end: a `symbol(` in CHANGELOG.md is a mention (in_doc), the one in
    // a .rs file is a callsite. Before the fix both were callsites.
    #[tokio::test]
    async fn propagate_routes_doc_hits_to_mentions_not_callsites() {
        if std::process::Command::new("rg")
            .arg("--version")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            return; // ripgrep required by code_propagate
        }
        let dir = std::env::temp_dir().join(format!("gng_prop_prose_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("CHANGELOG.md"),
            "- `widgetize(...)` now caches results\n",
        )
        .unwrap();
        std::fs::write(dir.join("app.rs"), "fn main() { widgetize(1); }\n").unwrap();

        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let store = crate::backend::Store::Cozo(cozo);
        let s = McpServer::new(store, dir.clone());
        let out = s
            .tool_propagate(&json!({"symbol": "widgetize", "include_indirect": false}))
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        // Header: "… — 1 callsites · 0 defs · 1 mentions …" — only the .rs call.
        assert!(
            out.contains("— 1 callsites"),
            "the .rs call must be the only callsite; header: {:?}",
            out.lines().next()
        );
        assert!(
            out.contains("1 mentions"),
            "the CHANGELOG hit must be a mention; header: {:?}",
            out.lines().next()
        );
        assert!(
            out.contains("\"kind\": \"in_doc\""),
            "CHANGELOG hit must be tagged in_doc:\n{out}"
        );
    }

    // ── tool_safe_move ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_safe_move_missing_name_errors() {
        let s = make_server();
        let err = s
            .tool_safe_move(&json!({"to": "dst.ts"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing name");
    }

    #[tokio::test]
    async fn tool_safe_move_missing_to_errors() {
        let s = make_server();
        let err = s
            .tool_safe_move(&json!({"name": "myFn"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing to");
    }

    #[tokio::test]
    async fn tool_safe_move_non_ts_destination_errors() {
        let s = make_server();
        let err = s
            .tool_safe_move(&json!({"name": "myFn", "to": "lib/utils.rs"}))
            .await
            .unwrap_err();
        assert!(err.contains("Destination must be a TS/JS file"), "{}", err);
    }

    #[tokio::test]
    async fn tool_safe_move_unknown_symbol_in_ts_destination_errors() {
        let s = make_server();
        let err = s
            .tool_safe_move(&json!({"name": "zzz_no_such_fn", "to": "lib/utils.ts"}))
            .await
            .unwrap_err();
        assert!(err.contains("not found"), "{}", err);
    }

    // ── tool_verify_edit ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_verify_edit_no_args_errors_with_mode_message() {
        let s = make_server();
        let err = s.tool_verify_edit(&json!({})).await.unwrap_err();
        assert!(
            err.contains("name") || err.contains("file") || err.contains("provided"),
            "unexpected err: {}",
            err
        );
    }

    #[tokio::test]
    async fn tool_verify_edit_name_without_new_body_errors() {
        let s = make_server();
        // Only `name` supplied, no `new_body` → falls through to the else branch.
        let err = s
            .tool_verify_edit(&json!({"name": "myFn"}))
            .await
            .unwrap_err();
        assert!(err.contains("provided"), "{}", err);
    }

    #[tokio::test]
    async fn tool_verify_edit_name_and_new_body_unknown_symbol_errors() {
        let s = make_server();
        let err = s
            .tool_verify_edit(&json!({
                "name": "zzz_no_such_fn",
                "new_body": "fn zzz_no_such_fn() {}"
            }))
            .await
            .unwrap_err();
        assert!(err.contains("not found"), "{}", err);
    }

    // ── tool_slice ───────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_slice_missing_name_errors() {
        let s = make_server();
        let err = s
            .tool_slice(&json!({"variable": "x", "line": 5}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing name");
    }

    #[tokio::test]
    async fn tool_slice_missing_variable_errors() {
        let s = make_server();
        let err = s
            .tool_slice(&json!({"name": "myFn", "line": 5}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing variable");
    }

    #[tokio::test]
    async fn tool_slice_missing_line_errors() {
        let s = make_server();
        let err = s
            .tool_slice(&json!({"name": "myFn", "variable": "x"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing line");
    }

    #[tokio::test]
    async fn tool_slice_unknown_function_errors() {
        let s = make_server();
        let err = s
            .tool_slice(&json!({
                "name": "zzz_no_such_fn",
                "variable": "x",
                "line": 1
            }))
            .await
            .unwrap_err();
        assert!(err.contains("not found"), "{}", err);
    }

    // ── tool_rename_symbol ───────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_rename_symbol_missing_old_name_errors() {
        let s = make_server();
        let err = s
            .tool_rename_symbol(&json!({"new_name": "bar"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing old_name");
    }

    #[tokio::test]
    async fn tool_rename_symbol_missing_new_name_errors() {
        let s = make_server();
        let err = s
            .tool_rename_symbol(&json!({"old_name": "foo"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing new_name");
    }

    #[tokio::test]
    async fn tool_rename_symbol_dry_run_unknown_symbol_returns_ok() {
        let s = make_server();
        // dry_run=true (default) — no graph matches, rg finds nothing → Ok with preview.
        let out = s
            .tool_rename_symbol(&json!({
                "old_name": "zzz_no_such_fn",
                "new_name": "yyy_renamed",
                "dry_run": true
            }))
            .await
            .unwrap();
        assert!(out.contains("RENAME"), "{}", out);
    }

    // ── tool_propagate ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_propagate_missing_symbol_errors() {
        let s = make_server();
        let err = s.tool_propagate(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'symbol'");
    }

    // ── tool_apply_batch ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_apply_batch_missing_edits_errors() {
        let s = make_server();
        let err = s.tool_apply_batch(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'edits' array");
    }

    #[tokio::test]
    async fn tool_apply_batch_empty_edits_errors() {
        let s = make_server();
        let err = s.tool_apply_batch(&json!({"edits": []})).await.unwrap_err();
        assert_eq!(err, "'edits' array is empty");
    }

    // ── tool_history ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_history_empty_returns_empty_message() {
        let s = make_server();
        let out = s.tool_history(&json!({})).await.unwrap();
        assert!(out.contains("OPERATION HISTORY"), "{}", out);
        assert!(out.contains("empty"), "{}", out);
    }

    #[tokio::test]
    async fn tool_history_unknown_op_id_errors() {
        let s = make_server();
        let err = s
            .tool_history(&json!({"op_id": "op_zzz_no_such"}))
            .await
            .unwrap_err();
        assert!(
            err.contains("load manifest") || err.contains("op_zzz_no_such"),
            "{}",
            err
        );
    }

    // ── tool_revert ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_revert_missing_op_id_errors() {
        let s = make_server();
        let err = s.tool_revert(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'op_id'");
    }

    #[tokio::test]
    async fn tool_revert_unknown_op_id_errors() {
        let s = make_server();
        let err = s
            .tool_revert(&json!({"op_id": "op_zzz_no_such"}))
            .await
            .unwrap_err();
        assert!(
            err.contains("load manifest") || err.contains("op_zzz_no_such"),
            "{}",
            err
        );
    }
}
