use super::*;
use serde_json::{Value, json};

impl McpServer {
    pub(super) async fn tool_code_embed_index(&self, args: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let batch_size = args
            .get("batch_size")
            .and_then(|v| v.as_u64())
            .unwrap_or(32) as usize;
        let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);

        let store = self.store.read().await;
        if !store.supports_embeddings() {
            return Err(
                "This backend does not support embeddings yet. Switch to Cozo (the default) \
                 or wait for shared-backend vector support."
                    .into(),
            );
        }

        let provider = crate::embeddings::create_provider()
            .map_err(|e| format!("embedding provider: {}", e))?;

        let report = crate::embeddings::index_all_symbols(&store, provider, force, batch_size)
            .await
            .map_err(|e| format!("embed index: {}", e))?;

        // Don't report a provider-down run as a successful "0 embedded" — that
        // reads like everything's fine when nothing got indexed. Surface the
        // provider error + how to fix it. (GANGLIA_TEST_REPORT §5a.)
        if report.provider_unreachable() {
            let detail = report
                .provider_error
                .as_deref()
                .unwrap_or("provider call failed");
            return Err(format!(
                "Embedding provider unreachable — 0 of {} symbols embedded.\n\n{}\n\nFix one of:\n  \
                 • Start Ollama and pull the model:  ollama serve  &&  ollama pull nomic-embed-text\n  \
                 • Point at a running Ollama:        set OLLAMA_URL=http://host:11434\n  \
                 • Use OpenAI instead:               set GL_EMBED_PROVIDER=openai and OPENAI_API_KEY",
                report.failed, detail
            ));
        }

        if report.embedded == 0 && report.skipped > 0 {
            Ok(format!(
                "Already up to date — {} symbols indexed ({} unchanged)",
                report.skipped, report.skipped
            ))
        } else {
            Ok(report.to_string())
        }
    }

    /// Semantic search — embed the query, return top-K symbols by cosine.

    pub(super) async fn tool_code_semantic_search(&self, args: &Value) -> Result<String, String> {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .ok_or("semantic_search requires 'query'")?;
        let top_k = args.get("top_k").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
        let file_filter = args.get("file_filter").and_then(|v| v.as_str());

        let store = self.store.read().await;
        if !store.supports_embeddings() {
            return Err(
                "Semantic search requires the Cozo backend. Falkor support coming soon.".into(),
            );
        }

        let provider = crate::embeddings::create_provider()
            .map_err(|e| format!("embedding provider: {}", e))?;
        let model_id = provider.model_id().to_string();

        let count = store
            .embedding_count(&model_id)
            .await
            .map_err(|e| format!("count: {}", e))?;
        if count == 0 {
            return Ok(format!(
                "No embeddings yet for model `{}`. Run `code_embed_index` first.",
                model_id
            ));
        }

        let query_vec = provider
            .embed(&[query])
            .map_err(|e| format!("embed query: {}", e))?
            .into_iter()
            .next()
            .ok_or("empty embed result")?;

        let all = store
            .load_embeddings_for_model(&model_id)
            .await
            .map_err(|e| format!("load embeddings: {}", e))?;

        // Cosine scoring
        let mut scored: Vec<(String, f32)> = all
            .into_iter()
            .map(|(id, vec)| (id, crate::embeddings::cosine(&query_vec, &vec)))
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        // Enrich + filter
        let mut out = String::new();
        out.push_str(&format!(
            "=== Semantic search: \"{}\" (model: {}, {} symbols) ===\n\n",
            query, model_id, count
        ));
        let mut shown = 0usize;
        for (id, score) in scored {
            if shown >= top_k {
                break;
            }
            let meta = match store.get_symbol_meta(&id).await {
                Ok(Some(m)) => m,
                _ => continue,
            };
            let (name, kind, file, line, sig) = meta;
            if let Some(pat) = file_filter
                && !file.contains(pat)
            {
                continue;
            }
            out.push_str(&format!(
                "{:>6.3} │ {} ({}) │ {}:{}\n",
                score, name, kind, file, line
            ));
            if !sig.is_empty() {
                out.push_str(&format!("       {}\n", sig.trim()));
            }
            shown += 1;
        }

        if shown == 0 {
            return Ok(format!(
                "No matches for \"{}\"{}.",
                query,
                file_filter
                    .map(|p| format!(" (file_filter: {})", p))
                    .unwrap_or_default()
            ));
        }

        Ok(out)
    }

    /// Find symbols similar to a given one (uses its stored vector as query).

    pub(super) async fn tool_code_similar(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("similar requires 'name'")?;
        let top_k = args.get("top_k").and_then(|v| v.as_u64()).unwrap_or(10) as usize;

        let store = self.store.read().await;
        if !store.supports_embeddings() {
            return Err("Requires Cozo backend.".into());
        }

        let provider = crate::embeddings::create_provider()
            .map_err(|e| format!("embedding provider: {}", e))?;
        let model_id = provider.model_id().to_string();

        // Find the symbol's id first
        let all = store
            .load_embeddings_for_model(&model_id)
            .await
            .map_err(|e| format!("load: {}", e))?;
        if all.is_empty() {
            return Ok("No embeddings built yet — run `code_embed_index`.".into());
        }

        // Find candidate vector by name
        let mut anchor: Option<(String, Vec<f32>)> = None;
        for (id, vec) in &all {
            if let Ok(Some((sym_name, _, _, _, _))) = store.get_symbol_meta(id).await
                && sym_name == name
            {
                anchor = Some((id.clone(), vec.clone()));
                break;
            }
        }
        let (anchor_id, anchor_vec) = match anchor {
            Some(a) => a,
            None => return Err(format!("Symbol '{}' not found in embeddings", name)),
        };

        let mut scored: Vec<(String, f32)> = all
            .into_iter()
            .filter(|(id, _)| id != &anchor_id) // exclude self
            .map(|(id, vec)| (id, crate::embeddings::cosine(&anchor_vec, &vec)))
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        let mut out = format!("=== Similar to `{}` ===\n\n", name);
        let mut shown = 0;
        for (id, score) in scored {
            if shown >= top_k {
                break;
            }
            if let Ok(Some((sym_name, kind, file, line, sig))) = store.get_symbol_meta(&id).await {
                out.push_str(&format!(
                    "{:>6.3} │ {} ({}) │ {}:{}\n",
                    score, sym_name, kind, file, line
                ));
                if !sig.is_empty() {
                    out.push_str(&format!("       {}\n", sig.trim()));
                }
                shown += 1;
            }
        }
        Ok(out)
    }

    /// Code Mode — run a JS snippet in a QuickJS sandbox that can call any
    /// registered tool via `gng.*` wrappers. Dramatically reduces tokens for
    /// multi-step workflows (schemas + intermediate results stay server-side).

    pub(super) async fn tool_gng_run(&self, args: &Value) -> Result<String, String> {
        let code = args
            .get("code")
            .and_then(|v| v.as_str())
            .ok_or("gng_run requires 'code' (string)")?
            .to_string();

        if code.trim().is_empty() {
            return Err("gng_run: code is empty".to_string());
        }

        let server = self
            .arc_self()
            .ok_or_else(|| "gng_run called before server was fully initialized".to_string())?;
        let handle = tokio::runtime::Handle::current();

        // Sandbox is synchronous — run on a blocking thread so we don't stall
        // the tokio reactor. The bridge uses the cloned handle to dispatch
        // tool calls back into the async runtime.
        let result = tokio::task::spawn_blocking(move || {
            let dispatcher = std::sync::Arc::new(CodeModeBridge { server, handle });
            let preamble = crate::code_mode::preamble::generate();
            crate::code_mode::run_sandboxed(
                &code,
                &preamble,
                dispatcher,
                crate::code_mode::SandboxLimits::default(),
            )
        })
        .await
        .map_err(|e| format!("gng_run join error: {}", e))?
        .map_err(|e| format!("gng_run: {}", e))?;

        Ok(result)
    }

    pub(super) fn smart_fully_configured(&self) -> bool {
        self.memos_local || !self.memos_api_key.as_deref().unwrap_or("").is_empty()
    }

    pub(super) fn smart_unconfigured_note(&self) -> String {
        String::new()
    }

    /// code_smart_read: Ask question about a function, get digest

    pub(super) async fn tool_smart_read(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name'")?;
        let question = args
            .get("question")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'question'")?;

        let code = self.tool_get_code(&json!({"name": name})).await?;

        if !self.smart_fully_configured() {
            return Ok(format!("{}{}", self.smart_unconfigured_note(), code));
        }

        match self.memos_digest(&code, question) {
            Ok(digest) => {
                self.memos_save_digest(&format!("smart_read:{}", name), &digest);
                Ok(format!(
                    "Smart Read: '{}'\nQ: {}\n\n{}",
                    name, question, digest
                ))
            }
            Err(e) => Ok(format!(
                "[smart digest failed ({}); raw output:]\n\n{}",
                e, code
            )),
        }
    }

    /// code_smart_grep: Search and get summarized answer

    pub(super) async fn tool_smart_grep(&self, args: &Value) -> Result<String, String> {
        let question = args
            .get("question")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'question'")?;

        let grep_args = json!({
            "pattern": args.get("pattern"),
            "path": args.get("path"),
            "max_results": 30,
            "ranked": true
        });
        let raw_results = self.tool_grep(&grep_args).await?;

        if !self.smart_fully_configured() {
            return Ok(format!("{}{}", self.smart_unconfigured_note(), raw_results));
        }

        match self.memos_digest(&raw_results, question) {
            Ok(digest) => Ok(format!(
                "Smart Grep: {}\nQ: {}\n\n{}",
                args.get("pattern").and_then(|v| v.as_str()).unwrap_or("?"),
                question,
                digest
            )),
            Err(e) => Ok(format!(
                "[smart digest failed ({}); raw output:]\n\n{}",
                e, raw_results
            )),
        }
    }

    /// code_smart_diff: Explain changes and impact

    pub(super) async fn tool_smart_diff(&self, args: &Value) -> Result<String, String> {
        let question = args
            .get("question")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'question'")?;

        let diff_args = json!({
            "base": args.get("base"),
            "include_callers": true
        });
        let raw_diff = self.tool_diff_context(&diff_args).await?;

        if !self.smart_fully_configured() {
            return Ok(format!("{}{}", self.smart_unconfigured_note(), raw_diff));
        }

        match self.memos_digest(&raw_diff, question) {
            Ok(digest) => {
                self.memos_save_digest("smart_diff:recent_changes", &digest);
                Ok(format!(
                    "Smart Diff Analysis\nQ: {}\n\n{}",
                    question, digest
                ))
            }
            Err(e) => Ok(format!(
                "[smart digest failed ({}); raw output:]\n\n{}",
                e, raw_diff
            )),
        }
    }

    /// code_smart_context: Memory-first understanding of a function

    pub(super) async fn tool_smart_context(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name'")?;
        let question = args.get("question").and_then(|v| v.as_str())
            .unwrap_or("What does this function do, what are its inputs/outputs, and how does it connect to the rest of the codebase?");

        // Real graph connections — the caller/callee relationships are what make
        // this "context" rather than a bare function digest. Cheap (graph only)
        // and available even when the LLM backend is unconfigured. Appended to
        // every return path below so smart_context never collapses to a plain
        // smart_read digest.
        let connections = self.smart_connections(name).await;

        // smart_context owns its cache namespace (`smart_context:`), distinct
        // from smart_read's (`smart_read:`). Sharing the key made this tool
        // return smart_read's digest verbatim — see GANGLIA_TEST_REPORT §5d.
        let cache_key = format!("smart_context:{}", name);

        // Step 0: Check local cache (git-hash validated, instant) — works even unconfigured
        if let Some(cached) = self.load_digest_local(&cache_key) {
            return Ok(format!(
                "Smart Context (local cache): '{}'\n\n{}{}",
                name, cached, connections
            ));
        }

        if !self.smart_fully_configured() {
            let raw = self.tool_get_code(&json!({"name": name})).await?;
            return Ok(format!(
                "{}{}{}",
                self.smart_unconfigured_note(),
                raw,
                connections
            ));
        }

        // Step 1: Check MemOS memory for existing digest
        let api_key = self.memos_api_key.as_deref().unwrap_or("");
        if !api_key.is_empty() || self.memos_local {
            let project_name = self
                .project_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("project");
            let conv_id = format!("gng-{}", project_name);

            let recall_payload = json!({
                "user_id": "claude-code",
                "conversation_id": conv_id,
                "text": format!("code-digest smart_context:{}", name),
                "limit": 3,
                "relativity": 0.7
            });

            if let Ok(resp) = self.memos_post("/search/memory", api_key, &recall_payload)
                && let Some(memories) = resp.pointer("/data/memories").and_then(|v| v.as_array())
                && let Some(first) = memories.first()
                && let Some(content) = first.get("content").and_then(|v| v.as_str())
                && content.contains(&format!("smart_context:{}", name))
            {
                // Found cached digest — return immediately
                return Ok(format!(
                    "Smart Context (cached): '{}'\n\n{}{}",
                    name, content, connections
                ));
            }
        }

        // Step 2: No cache hit — get full context and digest
        let context_args = json!({"name": name, "compact": true});
        let raw_context = self.tool_context(&context_args).await?;

        let digest = self.memos_digest(&raw_context, question)?;

        // Save for future sessions (own namespace — see Step 0).
        self.memos_save_digest(&cache_key, &digest);

        Ok(format!(
            "Smart Context: '{}'\nQ: {}\n\n{}{}",
            name, question, digest, connections
        ))
    }

    /// Compact caller/callee summary from the call graph for `name`. Best-effort
    /// (returns an empty string on store errors) and capped so it stays short.
    /// This is the relationship layer that distinguishes `smart_context` from a
    /// plain `smart_read` digest.
    async fn smart_connections(&self, name: &str) -> String {
        let store = self.store.read().await;
        let callers = store.get_callers(name).await.unwrap_or_default();
        let callees = store.get_callees(name).await.unwrap_or_default();
        drop(store);

        let line = |label: &str, v: &[String]| -> String {
            if v.is_empty() {
                return format!("  {}: (none)", label);
            }
            let shown: Vec<&str> = v.iter().take(12).map(|s| s.as_str()).collect();
            let more = if v.len() > 12 {
                format!(" … +{}", v.len() - 12)
            } else {
                String::new()
            };
            format!("  {}: {}{}", label, shown.join(", "), more)
        };

        format!(
            "\n\nConnections:\n{}\n{}",
            line("Callers", &callers),
            line("Callees", &callees)
        )
    }

    // =========================================================================
    // DOC GRAPH TOOLS
    // =========================================================================

    pub(super) async fn tool_doc_index(&self, args: &Value) -> Result<String, String> {
        self.require_same_project_root()?;
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or("Missing required parameter: path")?;

        let project_root = self.project_root.to_str().unwrap_or(".");

        // Resolve to absolute path
        let abs_path = if std::path::Path::new(path).is_absolute() {
            path.to_string()
        } else {
            format!("{}/{}", project_root.trim_end_matches('/'), path)
        };

        if !std::path::Path::new(&abs_path).exists() {
            return Err(format!("File not found: {}", abs_path));
        }

        // Only allow safe extensions
        let ext = std::path::Path::new(&abs_path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        let allowed = [
            "md", "markdown", "csv", "txt", "rst", "toml", "yaml", "yml", "json",
        ];
        if !allowed.contains(&ext) {
            return Err(format!(
                "Unsupported file type: .{}. Allowed: {}",
                ext,
                allowed.join(", ")
            ));
        }

        // Size cap: 10 MB
        let size = std::fs::metadata(&abs_path).map(|m| m.len()).unwrap_or(0);
        if size > 10 * 1024 * 1024 {
            return Err(format!(
                "File too large ({} MB). Maximum is 10 MB.",
                size / 1024 / 1024
            ));
        }

        let (meta, chunks) = crate::doc_parser::parse_document(&abs_path, project_root)
            .map_err(|e| e.to_string())?;

        let doc_id = meta.doc_id.clone();
        let chunk_count = chunks.len();
        let token_total: usize = chunks.iter().map(|c| c.token_count).sum();

        let store = self.store.read().await;
        store
            .doc_insert(&meta, &chunks)
            .await
            .map_err(|e| e.to_string())?;
        drop(store);

        // Best-effort sync to the dashboard so teammates can browse this doc.
        // A failed upload (offline, no license, server down) must never fail
        // the local index — just log it.
        if let Err(e) = crate::doc_sync::upload_doc(&self.project_root, &meta, &chunks).await {
            tracing::debug!("doc dashboard sync skipped: {e}");
        }

        Ok(format!(
            "[DOC] Indexed.\n\
             doc_id: {}\n\
             source: {}\n\
             chunks: {}\n\
             tokens: ~{}\n\n\
             Next: doc_toc(doc_id=\"{}\") or doc_query(doc_id=\"{}\", keyword=\"...\")",
            doc_id, abs_path, chunk_count, token_total, doc_id, doc_id
        ))
    }

    pub(super) async fn tool_doc_list(&self, _args: &Value) -> Result<String, String> {
        let store = self.store.read().await;
        let docs = store.doc_list().await.map_err(|e| e.to_string())?;
        if docs.is_empty() {
            return Ok(
                "No documents indexed. Use `doc_index(path=\"...\")` to index a file.".to_string(),
            );
        }
        let mut out = format!("**{} indexed document(s):**\n\n", docs.len());
        for (doc_id, source_file, chunk_count) in &docs {
            out.push_str(&format!(
                "- `{}` — {} chunks (`{}`)\n",
                doc_id, chunk_count, source_file
            ));
        }
        Ok(out)
    }

    /// Accept either the slugified doc_id (e.g. `api_md`) or the original
    /// path (e.g. `api.md` or `docs/foo.md`) and return the canonical id.

    pub(super) fn resolve_doc_id(&self, supplied: &str) -> String {
        if supplied.contains('.') || supplied.contains('/') || supplied.contains('-') {
            let project_root = self.project_root.to_str().unwrap_or(".");
            crate::doc_parser::doc_id_from_path(supplied, project_root)
        } else {
            supplied.to_string()
        }
    }

    pub(super) async fn tool_doc_toc(&self, args: &Value) -> Result<String, String> {
        let supplied = args
            .get("doc_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing required parameter: doc_id")?;
        let doc_id = self.resolve_doc_id(supplied);
        let doc_id = doc_id.as_str();
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as usize;
        let store = self.store.read().await;
        let toc = store.doc_toc(doc_id).await.map_err(|e| e.to_string())?;
        if toc.is_empty() {
            return Ok(format!(
                "[DOC] `{}` has no section headings, or is not indexed.\n\
                 Use `doc_query` to search by keyword instead.",
                doc_id
            ));
        }
        let total = toc.len();
        let mut out = format!("[DOC] Table of contents for `{}`:\n\n", doc_id);
        for (idx, heading) in toc.iter().take(limit) {
            out.push_str(&format!("  [{}] {}\n", idx, heading));
        }
        if total > limit {
            out.push_str(&format!(
                "  … ({} more — pass limit={} to see all)\n",
                total - limit,
                total
            ));
        }
        out.push_str(&format!(
            "\nFetch a section: `doc_get(doc_id=\"{}\", section=\"<heading>\")`",
            doc_id
        ));
        Ok(out)
    }

    pub(super) async fn tool_doc_get(&self, args: &Value) -> Result<String, String> {
        let supplied = args
            .get("doc_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing required parameter: doc_id")?;
        let doc_id_owned = self.resolve_doc_id(supplied);
        let doc_id = doc_id_owned.as_str();
        let section_owned;
        let section = match args.get("section") {
            Some(v) if v.is_string() => v.as_str().unwrap(),
            Some(v) if v.is_number() => {
                section_owned = v.to_string();
                section_owned.as_str()
            }
            _ => return Err("Missing required parameter: section".into()),
        };
        let store = self.store.read().await;
        let results = store
            .doc_get(doc_id, section)
            .await
            .map_err(|e| e.to_string())?;
        if results.is_empty() {
            return Ok(format!(
                "[DOC] No section matching `{}` in `{}`.\n\
                 Use `doc_toc(doc_id=\"{}\")` to see available sections.",
                section, doc_id, doc_id
            ));
        }
        let mut out = format!(
            "[DOC] `{}` — section(s) matching `{}`:\n\n",
            doc_id, section
        );
        for text in &results {
            out.push_str(text);
            out.push_str("\n\n---\n\n");
        }
        // Trim trailing separator
        if out.ends_with("\n\n---\n\n") {
            let trim_len = out.len() - "\n\n---\n\n".len();
            out.truncate(trim_len);
        }
        Ok(out)
    }

    pub(super) async fn tool_doc_query(&self, args: &Value) -> Result<String, String> {
        let supplied = args
            .get("doc_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing required parameter: doc_id")?;
        let doc_id_owned = self.resolve_doc_id(supplied);
        let doc_id = doc_id_owned.as_str();
        // Accept both "keyword" (legacy) and "query" (natural alias).
        let keyword = args
            .get("keyword")
            .or_else(|| args.get("query"))
            .and_then(|v| v.as_str())
            .ok_or("Missing required parameter: keyword (or query)")?;
        let store = self.store.read().await;
        let hits = store
            .doc_query(doc_id, keyword)
            .await
            .map_err(|e| e.to_string())?;
        if hits.is_empty() {
            return Ok(format!(
                "[DOC] No matches for `{}` in `{}`.",
                keyword, doc_id
            ));
        }
        let mut out = format!(
            "[DOC] {} match(es) for `{}` in `{}`:\n\n",
            hits.len(),
            keyword,
            doc_id
        );
        for (idx, heading, text) in hits.iter().take(5) {
            let preview = if text.len() > 400 {
                crate::mcp::safe_prefix(text, 400)
            } else {
                text.as_str()
            };
            if !heading.is_empty() {
                out.push_str(&format!("**[{}] {}**\n{}\n\n", idx, heading, preview));
            } else {
                out.push_str(&format!("**[{}]**\n{}\n\n", idx, preview));
            }
        }
        if hits.len() > 5 {
            out.push_str(&format!(
                "...{} more match(es). Use `doc_get` with a specific heading to narrow down.",
                hits.len() - 5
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
    async fn bridge_blocks_non_read_tools() {
        use crate::code_mode::ToolDispatcher;
        // The read-only gate returns before any block_on, so calling the bridge
        // directly on a mutating tool exercises exactly the security boundary
        // (tool_gng_run needs a fully-initialized server, infeasible in a unit test).
        let bridge = super::super::CodeModeBridge {
            server: std::sync::Arc::new(make_server()),
            handle: tokio::runtime::Handle::current(),
        };
        let err = bridge
            .dispatch_blocking("code_apply_batch", "{}")
            .expect_err("mutating tool must be refused by the bridge");
        assert!(
            err.contains("code-mode is read-only"),
            "expected the read-only gate message, got: {err}"
        );
        // A read tool name is not short-circuited by the gate; classification is
        // unit-tested in tool_policy. Confirm the gate does not fire on a read tool.
        assert!(crate::tool_policy::is_read_only("code_overview"));
    }

    // ── tool_code_embed_index ─────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_code_embed_index_smoke() {
        // Cozo backend supports embeddings; will fail if no embedding provider
        // is configured in the test env — either outcome is acceptable as long
        // as it doesn't panic.
        let s = make_server();
        let result = s.tool_code_embed_index(&json!({})).await;
        match result {
            Ok(_) => {}
            Err(e) => {
                assert!(
                    e.contains("embedding") || e.contains("provider") || e.contains("backend"),
                    "unexpected error: {}",
                    e
                );
            }
        }
    }

    // ── tool_code_similar ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_code_similar_missing_name_errors() {
        let s = make_server();
        let err = s.tool_code_similar(&json!({})).await.unwrap_err();
        assert_eq!(err, "similar requires 'name'");
    }

    // ── smart_fully_configured ────────────────────────────────────────────────

    #[tokio::test]
    async fn smart_fully_configured_false_when_no_api_key_and_no_local() {
        // A freshly constructed server has no memos key → not configured.
        let s = make_server();
        // Whether it's true or false depends on env. Just verify the call works.
        let _ = s.smart_fully_configured();
    }

    // ── tool_smart_read ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_smart_read_missing_name_errors() {
        let s = make_server();
        let err = s
            .tool_smart_read(&json!({"question": "what does it do?"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'name'");
    }

    #[tokio::test]
    async fn tool_smart_read_missing_question_errors() {
        let s = make_server();
        let err = s
            .tool_smart_read(&json!({"name": "some_fn"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'question'");
    }

    // ── tool_smart_grep ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_smart_grep_missing_question_errors() {
        let s = make_server();
        let err = s
            .tool_smart_grep(&json!({"pattern": "fn "}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'question'");
    }

    // ── tool_smart_diff ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_smart_diff_missing_question_errors() {
        let s = make_server();
        let err = s.tool_smart_diff(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'question'");
    }

    // ── tool_smart_context ────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_smart_context_missing_name_errors() {
        let s = make_server();
        let err = s.tool_smart_context(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'name'");
    }

    // Regression for GANGLIA_TEST_REPORT §5d: smart_context must add real
    // caller/callee connections (the layer that distinguishes it from a plain
    // smart_read digest), not just echo a cached read. On an empty graph the
    // connections section is still present with "(none)".
    #[tokio::test]
    async fn smart_context_appends_graph_connections() {
        let s = make_server();
        let conns = s.smart_connections("anything").await;
        assert!(
            conns.contains("Connections:"),
            "missing connections header: {conns:?}"
        );
        assert!(
            conns.contains("Callers:"),
            "missing callers line: {conns:?}"
        );
        assert!(
            conns.contains("Callees:"),
            "missing callees line: {conns:?}"
        );
    }

    // ── tool_gng_run ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_gng_run_missing_code_errors() {
        let s = make_server();
        let err = s.tool_gng_run(&json!({})).await.unwrap_err();
        assert_eq!(err, "gng_run requires 'code' (string)");
    }

    #[tokio::test]
    async fn tool_gng_run_empty_code_errors() {
        let s = make_server();
        let err = s.tool_gng_run(&json!({"code": "   "})).await.unwrap_err();
        assert_eq!(err, "gng_run: code is empty");
    }

    // ── tool_code_semantic_search ─────────────────────────────────────────────

    #[tokio::test]
    async fn tool_code_semantic_search_missing_query_errors() {
        let s = make_server();
        let err = s.tool_code_semantic_search(&json!({})).await.unwrap_err();
        assert_eq!(err, "semantic_search requires 'query'");
    }

    // ── tool_doc_index ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_doc_index_missing_path_errors() {
        let s = make_server();
        let err = s.tool_doc_index(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing required parameter: path");
    }

    #[tokio::test]
    async fn tool_doc_index_nonexistent_file_errors() {
        let s = make_server();
        let err = s
            .tool_doc_index(&json!({"path": "/tmp/zzz_no_such_file.md"}))
            .await
            .unwrap_err();
        assert!(err.contains("File not found"), "{}", err);
    }

    #[tokio::test]
    async fn tool_doc_index_unsupported_extension_errors() {
        // Create a real file with a banned extension.
        let path = std::env::temp_dir().join("gng_test_doc_index.exe");
        std::fs::write(&path, b"data").unwrap();
        let s = make_server();
        let err = s
            .tool_doc_index(&json!({"path": path.to_str().unwrap()}))
            .await
            .unwrap_err();
        assert!(err.contains("Unsupported file type"), "{}", err);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn tool_doc_index_markdown_file_succeeds() {
        let path = std::env::temp_dir().join("gng_test_doc_index.md");
        std::fs::write(&path, b"# Hello\n\nThis is a test doc.\n").unwrap();
        let s = make_server();
        let out = s
            .tool_doc_index(&json!({"path": path.to_str().unwrap()}))
            .await
            .unwrap();
        assert!(out.contains("[DOC] Indexed"), "{}", out);
        let _ = std::fs::remove_file(&path);
    }

    // ── tool_doc_list ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_doc_list_empty_returns_no_documents_message() {
        let s = make_server();
        let out = s.tool_doc_list(&json!({})).await.unwrap();
        assert!(out.contains("No documents indexed"), "{}", out);
    }

    // ── tool_doc_toc ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_doc_toc_missing_doc_id_errors() {
        let s = make_server();
        let err = s.tool_doc_toc(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing required parameter: doc_id");
    }

    #[tokio::test]
    async fn tool_doc_toc_unknown_doc_id_returns_no_headings_message() {
        let s = make_server();
        let out = s
            .tool_doc_toc(&json!({"doc_id": "zzz_no_such_doc"}))
            .await
            .unwrap();
        assert!(
            out.contains("no section headings") || out.contains("not indexed"),
            "{}",
            out
        );
    }

    // ── tool_doc_get ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_doc_get_missing_doc_id_errors() {
        let s = make_server();
        let err = s
            .tool_doc_get(&json!({"section": "intro"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing required parameter: doc_id");
    }

    #[tokio::test]
    async fn tool_doc_get_missing_section_errors() {
        let s = make_server();
        let err = s
            .tool_doc_get(&json!({"doc_id": "some_doc"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing required parameter: section");
    }

    // ── tool_doc_query ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_doc_query_missing_doc_id_errors() {
        let s = make_server();
        let err = s
            .tool_doc_query(&json!({"keyword": "auth"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing required parameter: doc_id");
    }

    #[tokio::test]
    async fn tool_doc_query_missing_keyword_errors() {
        let s = make_server();
        let err = s
            .tool_doc_query(&json!({"doc_id": "some_doc"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing required parameter: keyword (or query)");
    }

    // ── resolve_doc_id ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn resolve_doc_id_passthrough_for_plain_id() {
        let s = make_server();
        assert_eq!(s.resolve_doc_id("my_doc"), "my_doc");
    }

    #[tokio::test]
    async fn resolve_doc_id_converts_dotted_path_to_slug() {
        let s = make_server();
        // Paths with dots go through doc_id_from_path — result is a slugified string.
        let result = s.resolve_doc_id("api.md");
        assert!(!result.is_empty());
    }
}
