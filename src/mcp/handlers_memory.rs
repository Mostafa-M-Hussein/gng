use super::*;
use serde_json::{Value, json};

impl McpServer {
    pub(super) async fn tool_knowledge(&self, arguments: &Value) -> Result<String, String> {
        let action = arguments
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or("Missing action")?;

        let subject = arguments.get("subject").and_then(|v| v.as_str());
        let note = arguments.get("note").and_then(|v| v.as_str());
        let links: Vec<String> = arguments
            .get("links")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let tags: Vec<String> = arguments
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let store = self.store.read().await;

        match action {
            "save" => {
                let subj = subject.ok_or("Missing subject for save")?;
                let note_text = note.ok_or("Missing note for save")?;

                let count = store
                    .knowledge_save(subj, note_text, &links, &tags)
                    .await
                    .map_err(|e| e.to_string())?;

                let linked_msg = if links.is_empty() {
                    String::new()
                } else {
                    format!(" (linked to: {})", links.join(", "))
                };
                Ok(format!(
                    "Saved knowledge about '{}'{} ({} total entries)",
                    subj, linked_msg, count
                ))
            }

            "read" => {
                let subj = subject.ok_or("Missing subject for read")?;
                match store
                    .knowledge_read(subj)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    Some(entry) => {
                        let mut out = String::new();
                        out.push_str(&format!("## {}\n\n", entry.subject));
                        out.push_str(&format!("{}\n\n", entry.note));
                        if !entry.linked_nodes.is_empty() {
                            out.push_str(&format!(
                                "Linked to: {}\n",
                                entry.linked_nodes.join(", ")
                            ));
                        }
                        if !entry.tags.is_empty() {
                            out.push_str(&format!("Tags: {}\n", entry.tags.join(", ")));
                        }
                        out.push_str(&format!("Updated: {}\n", entry.updated_at));
                        Ok(out)
                    }
                    None => Ok(format!("No knowledge found for '{}'\n", subj)),
                }
            }

            "search" => {
                let query = subject.unwrap_or("");
                let entries = if query.is_empty() {
                    store.knowledge_list().await.map_err(|e| e.to_string())?
                } else {
                    store
                        .knowledge_search(query)
                        .await
                        .map_err(|e| e.to_string())?
                };

                if entries.is_empty() {
                    return Ok(format!("No knowledge matching '{}'\n", query));
                }

                let mut out = format!("Found {} entries matching '{}':\n\n", entries.len(), query);
                for entry in &entries {
                    out.push_str(&format!("## {}\n", entry.subject));
                    let display_note = if entry.note.len() > 150 {
                        format!("{}...", crate::mcp::safe_prefix(&entry.note, 147))
                    } else {
                        entry.note.clone()
                    };
                    out.push_str(&format!("{}\n", display_note));
                    if !entry.linked_nodes.is_empty() {
                        out.push_str(&format!("  -> {}\n", entry.linked_nodes.join(", ")));
                    }
                    out.push('\n');
                }
                Ok(out)
            }

            "delete" => {
                let subj = subject.ok_or("Missing subject for delete")?;
                let deleted = store
                    .knowledge_delete(subj)
                    .await
                    .map_err(|e| e.to_string())?;
                if deleted {
                    Ok(format!("Deleted knowledge about '{}'\n", subj))
                } else {
                    Ok(format!("No knowledge found for '{}'\n", subj))
                }
            }

            "list" => {
                let entries = store.knowledge_list().await.map_err(|e| e.to_string())?;
                if entries.is_empty() {
                    return Ok("No knowledge entries yet. Use action='save' to start building knowledge.\n".to_string());
                }

                let mut out = format!(
                    "Knowledge base: {} entries (graph-backed)\n\n",
                    entries.len()
                );

                // Group by tags
                let mut by_tag: HashMap<String, Vec<&crate::store::KnowledgeNode>> = HashMap::new();
                for entry in &entries {
                    if entry.tags.is_empty() {
                        by_tag
                            .entry("untagged".to_string())
                            .or_default()
                            .push(entry);
                    } else {
                        for tag in &entry.tags {
                            by_tag.entry(tag.clone()).or_default().push(entry);
                        }
                    }
                }

                for (tag, tag_entries) in &by_tag {
                    out.push_str(&format!("### [{}]\n", tag));
                    for entry in tag_entries {
                        let link_str = if !entry.linked_nodes.is_empty() {
                            format!(" -> {}", entry.linked_nodes.join(", "))
                        } else {
                            String::new()
                        };
                        out.push_str(&format!(
                            "  {} {}{}\n",
                            entry.subject,
                            entry.note.chars().take(60).collect::<String>(),
                            link_str
                        ));
                    }
                    out.push('\n');
                }
                Ok(out)
            }

            "smelt" => {
                let text = arguments.get("text").and_then(|v| v.as_str()).ok_or(
                    "Missing 'text' for smelt action — provide the prose to extract insights from",
                )?;

                let min_confidence = arguments
                    .get("min_confidence")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.5);

                // Extract triples from prose using LLM
                let triples = self.smelt_extract_triples(text)?;

                if triples.is_empty() {
                    return Ok("Smelt: no insights extracted (model returned empty or unparseable response)".to_string());
                }

                // Compute source hash for dedup
                let source_hash = format!("{:x}", md5::compute(text.as_bytes()));

                // Save each triple as an INSIGHT node
                let mut saved = 0usize;
                let mut skipped = 0usize;
                let mut discarded = 0usize;
                let mut linked_entities: Vec<String> = Vec::new();

                for triple in &triples {
                    if triple.confidence < min_confidence {
                        discarded += 1;
                        continue;
                    }
                    match store.insight_save(triple, &source_hash).await {
                        Ok(true) => {
                            saved += 1;
                            linked_entities.push(triple.subject.clone());
                            linked_entities.push(triple.object.clone());
                        }
                        Ok(false) => skipped += 1, // dedup
                        Err(e) => {
                            eprintln!("Smelt save error: {}", e);
                            skipped += 1;
                        }
                    }
                }

                linked_entities.sort();
                linked_entities.dedup();

                let (t1, t2, total_linked) = store.insight_stats().await.unwrap_or((0, 0, 0));

                let mut out = format!(
                    "Smelted {} insights from prose ({} skipped, {} below confidence)\n\n",
                    saved, skipped, discarded
                );
                out.push_str(&format!(
                    "Graph: {} tier-1, {} tier-2, {} linked to code\n",
                    t1, t2, total_linked
                ));

                if !linked_entities.is_empty() {
                    out.push_str(&format!("Entities: {}\n", linked_entities.join(", ")));
                }

                // Show extracted triples
                out.push_str("\n--- Extracted Triples ---\n");
                for t in &triples {
                    let status = if t.confidence < min_confidence {
                        "DISCARDED"
                    } else {
                        "SAVED"
                    };
                    out.push_str(&format!(
                        "  ({}) --[{}]--> ({})  confidence={:.2} [{}]\n",
                        t.subject, t.predicate, t.object, t.confidence, status
                    ));
                }

                Ok(out)
            }

            "smelt_recall" => {
                let query = arguments.get("text").and_then(|v| v.as_str()).unwrap_or("");

                let min_confidence = arguments
                    .get("min_confidence")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.5);

                let insights = store
                    .insight_search(query, min_confidence)
                    .await
                    .map_err(|e| e.to_string())?;

                if insights.is_empty() {
                    return Ok(format!("No smelted insights matching '{}'\n", query));
                }

                let mut out = format!("Found {} smelted insights:\n\n", insights.len());
                for i in &insights {
                    out.push_str(&format!(
                        "  ({}) --[{}]--> ({})  conf={:.2} tier={} recalls={}\n",
                        i.subject, i.predicate, i.object, i.confidence, i.tier, i.recall_count
                    ));
                    if !i.linked_nodes.is_empty() {
                        out.push_str(&format!("    -> linked: {}\n", i.linked_nodes.join(", ")));
                    }
                }
                Ok(out)
            }

            "smelt_prune" => {
                let min_confidence = arguments
                    .get("min_confidence")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.7);
                let max_age_days = arguments
                    .get("max_age_days")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(30) as u32;

                let pruned = store
                    .insight_prune(max_age_days, min_confidence)
                    .await
                    .map_err(|e| e.to_string())?;

                let (t1, t2, linked) = store.insight_stats().await.unwrap_or((0, 0, 0));
                Ok(format!(
                    "Pruned {} stale insights\nRemaining: {} tier-1, {} tier-2, {} linked to code\n",
                    pruned, t1, t2, linked
                ))
            }

            "smelt_stats" => {
                let (t1, t2, linked) = store.insight_stats().await.unwrap_or((0, 0, 0));
                Ok(format!(
                    "Smelt stats:\n  Tier 1 (high confidence, linked): {}\n  Tier 2 (medium, stored): {}\n  Linked to code nodes: {}\n  Total: {}\n",
                    t1,
                    t2,
                    linked,
                    t1 + t2
                ))
            }

            _ => Err(format!(
                "Unknown action: {}. Use: save, read, search, delete, list, smelt, smelt_recall, smelt_prune, smelt_stats",
                action
            )),
        }
    }

    /// Extract structured triples from prose using MemOS proxy (routes to Ollama/cloud models)

    pub(super) fn smelt_extract_triples(
        &self,
        text: &str,
    ) -> Result<Vec<crate::store::SmeltTriple>, String> {
        let question = "Extract structured knowledge triples from this text. \
            Output ONLY a JSON array of objects with: \
            \"subject\" (exact code identifiers when present), \
            \"predicate\" (calls, returns, validates, stores, reads, depends_on, creates, handles, contains, imports, extends, implements), \
            \"object\" (target entity), \
            \"confidence\" (0.0-1.0). \
            Rules: 3-10 triples max, use exact function/class names, skip vague statements, \
            confidence >0.8 for explicit, 0.5-0.8 for inferred. Output ONLY the JSON array.";

        // Use MemOS digest — routes through the proxy to Ollama or cloud models
        let response = self.memos_digest(text, question)?;

        self.smelt_parse_triples(&response).ok_or_else(|| {
            format!(
                "Smelt: failed to parse LLM response as JSON triples. Raw: {}",
                crate::mcp::safe_prefix(&response, 300)
            )
        })
    }

    /// Parse LLM response into structured triples

    pub(super) fn smelt_parse_triples(
        &self,
        response: &str,
    ) -> Option<Vec<crate::store::SmeltTriple>> {
        // Try to find JSON array in the response (LLM might add markdown fences)
        let cleaned = response
            .trim()
            .trim_start_matches("```json")
            .trim_start_matches("```")
            .trim_end_matches("```")
            .trim();

        // Find the array boundaries
        let start = cleaned.find('[')?;
        let end = cleaned.rfind(']')? + 1;
        let json_str = &cleaned[start..end];

        match serde_json::from_str::<Vec<crate::store::SmeltTriple>>(json_str) {
            Ok(triples) if !triples.is_empty() => Some(triples),
            _ => None,
        }
    }

    /// Ensure a project-specific KB exists in MemOS. Auto-creates on first use.
    /// Returns the KB ID. Caches in .gng/kb_id for persistence across sessions.

    pub(super) fn ensure_project_kb(
        &self,
        api_key: &str,
        project_name: &str,
    ) -> Result<String, String> {
        // Check cache first
        {
            let cached = self.project_kb_id.lock().unwrap();
            if let Some(ref id) = *cached {
                return Ok(id.clone());
            }
        }

        // Create a new KB for this project
        let kb_name = format!("gng-{}", project_name);
        let payload = json!({
            "knowledgebase_name": kb_name,
            "description": format!("Auto-created knowledge base for project: {}", project_name)
        });

        let resp = self.memos_post("/create/knowledgebase", api_key, &payload)?;

        if matches!(
            resp.get("code").and_then(|v| v.as_i64()),
            Some(0) | Some(200)
        ) {
            let kb_id = resp
                .pointer("/data/id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if !kb_id.is_empty() {
                // Cache in memory
                {
                    let mut cached = self.project_kb_id.lock().unwrap();
                    *cached = Some(kb_id.clone());
                }

                // Persist to .gng/kb_id
                let cg_dir = self.project_root.join(".gng");
                let _ = std::fs::create_dir_all(&cg_dir);
                let _ = std::fs::write(cg_dir.join("kb_id"), &kb_id);

                eprintln!("Created project KB '{}' (id: {})", kb_name, kb_id);
                return Ok(kb_id);
            }
        }

        // If creation fails (maybe already exists), check error message
        let msg = resp.get("message").and_then(|v| v.as_str()).unwrap_or("");
        Err(format!("Failed to create project KB: {}", msg))
    }

    /// Get project KB ID if available (doesn't create)

    pub(super) fn get_project_kb_id(&self) -> Option<String> {
        self.project_kb_id.lock().unwrap().clone()
    }

    /// Cross-session memory — local-first.
    ///
    /// Routing:
    /// 1. KB-management actions (kb_create, kb_upload, kb_files, kb_delete,
    ///    kb_delete_file) ALWAYS go to cloud — multi-tenant concepts that
    ///    don't make sense locally. Errors if no cloud configured.
    /// 2. Locally-supported actions (save, recall, browse, list, delete,
    ///    status) default to the local JSONL store unless the caller
    ///    explicitly opts into cloud via:
    ///       - args.cloud = true, OR
    ///       - GL_MEMOS_PREFER=cloud env var
    ///    Local store: ~/.gng/memory/<project>.jsonl with Ollama-backed
    ///    semantic recall. Cloud is the existing MemOS path.

    pub(super) async fn tool_memory(&self, arguments: &Value) -> Result<String, String> {
        let action = arguments
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or("Missing action")?;

        // A squad agent runs in its own worktree, so project_root.file_name() would
        // scope its memory to that worktree and isolate it from teammates. When
        // GNG_MEMORY_SCOPE is set (squad points it at the parent repo's name), every
        // agent shares one memory/config scope with each other and with the parent.
        let project_name = std::env::var("GNG_MEMORY_SCOPE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                self.project_root
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "default".to_string())
            });

        let cloud_configured = self.memos_local || self.memos_api_key.is_some();
        let local_supported = [
            "save", "recall", "browse", "list", "delete", "gc", "status", "related", "todos",
            "complete",
        ];
        let cloud_only = [
            "kb_create",
            "kb_upload",
            "kb_files",
            "kb_delete",
            "kb_delete_file",
        ];

        // `related` is graph-only (no flat JSONL fallback) — bypass the cloud
        // path entirely so it always lands on the local handler.
        if action == "related" {
            let store_guard = self.store.read().await;
            let cozo = match &*store_guard {
                crate::backend::Store::Cozo(c) => Some(c),
                _ => None,
            };
            return self
                .tool_memory_local_off_runtime(arguments, action, &project_name, cozo)
                .await;
        }

        // Cloud-only actions: must have cloud configured.
        if cloud_only.contains(&action) && !cloud_configured {
            return Err(format!(
                "code_memory action '{}' needs cloud memory (built-in). \
                 Local-supported actions: {}.",
                action,
                local_supported.join(", ")
            ));
        }

        // For locally-supported actions: local-first. Cloud only when the
        // caller opts in via args.cloud=true or GL_MEMOS_PREFER=cloud.
        if local_supported.contains(&action) {
            let prefer_cloud = arguments
                .get("cloud")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || std::env::var("GL_MEMOS_PREFER")
                    .map(|v| v.eq_ignore_ascii_case("cloud"))
                    .unwrap_or(false);
            if !(prefer_cloud && cloud_configured) {
                let store_guard = self.store.read().await;
                let cozo = match &*store_guard {
                    crate::backend::Store::Cozo(c) => Some(c),
                    _ => None,
                };
                return self
                    .tool_memory_local_off_runtime(arguments, action, &project_name, cozo)
                    .await;
            }
        }

        // Cloud path (kb_* always, or local action with cloud=true).
        if !self.memos_local {
            self.memos_api_key
                .as_deref()
                .ok_or("Cloud memory unavailable. Set GL_MEMOS_KEY or GL_MEMOS_SELF_HOSTED to enable it.")?;
        }
        let api_key = self.memos_api_key.as_deref().unwrap_or("");

        let conv_id = arguments
            .get("conversation_id")
            .and_then(|v| v.as_str())
            .unwrap_or(&project_name);

        // Auto-ensure project KB exists for memory-related actions
        let auto_kb_actions = ["save", "recall", "chat", "browse"];
        if auto_kb_actions.contains(&action) && !api_key.is_empty() {
            let _ = self.ensure_project_kb(api_key, &project_name);
        }

        match action {
            // ===== SAVE: Store memories =====
            "save" => {
                let text = arguments
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing text to save")?;

                let mut payload = json!({
                    "user_id": "claude-code",
                    "conversation_id": conv_id,
                    "messages": [
                        {"role": "user", "content": text}
                    ]
                });

                // Optional tags (cloud-side category piggybacks here as
                // "cat:<category>" so the cloud KB can filter on it without
                // a server-side schema change).
                let mut combined_tags: Vec<String> = arguments
                    .get("tags")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                // Cloud category: explicit > LLM > heuristic > opted out.
                let explicit_cat = arguments.get("category").and_then(|v| v.as_str());
                let cloud_category: String = match explicit_cat {
                    Some(raw) if !raw.trim().is_empty() => {
                        crate::local_memory::normalize_category(raw).map_err(|e| e.to_string())?
                    }
                    Some("") => String::new(),
                    _ => crate::local_memory::ollama_classify(text)
                        .unwrap_or_else(|| crate::local_memory::classify_text(text).to_string()),
                };
                if !cloud_category.is_empty() {
                    combined_tags.push(format!("cat:{}", cloud_category));
                }
                if !combined_tags.is_empty() {
                    payload
                        .as_object_mut()
                        .unwrap()
                        .insert("tags".to_string(), json!(combined_tags));
                }

                // Optional public access
                if let Some(public) = arguments.get("allow_public").and_then(|v| v.as_bool()) {
                    payload
                        .as_object_mut()
                        .unwrap()
                        .insert("allow_public".to_string(), json!(public));
                }

                // KB scope: explicit > auto-project KB
                if let Some(kb_ids) = arguments
                    .get("knowledgebase_ids")
                    .and_then(|v| v.as_array())
                {
                    payload
                        .as_object_mut()
                        .unwrap()
                        .insert("allow_knowledgebase_ids".to_string(), json!(kb_ids));
                } else if let Some(ref kb_id) = self.get_project_kb_id() {
                    payload
                        .as_object_mut()
                        .unwrap()
                        .insert("allow_knowledgebase_ids".to_string(), json!([kb_id]));
                }

                let resp = self.memos_post("/add/message", api_key, &payload)?;

                let code = resp.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
                let kb_note = self
                    .get_project_kb_id()
                    .map(|id| format!(" | KB: {}", id))
                    .unwrap_or_default();
                if code == 0 || code == 200 {
                    let task_id = resp
                        .pointer("/data/task_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("sync");
                    Ok(format!(
                        "Memorized (task: {}): \"{}\"\nProject: {}{}",
                        task_id,
                        if text.len() > 100 {
                            crate::mcp::safe_prefix(text, 100)
                        } else {
                            text
                        },
                        conv_id,
                        kb_note
                    ))
                } else {
                    let msg = resp
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown error");
                    Err(format!("Cloud memory save failed: {}", msg))
                }
            }

            // ===== RECALL: Semantic search =====
            "recall" => {
                let query = arguments
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("project context preferences decisions fixes patterns");

                let mem_limit = arguments
                    .get("limit")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(9)
                    .min(25) as usize;

                let include_prefs = arguments
                    .get("include_preferences")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);

                let include_tools = arguments
                    .get("include_tools")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let include_skills = arguments
                    .get("include_skills")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let mut payload = json!({
                    "query": query,
                    "user_id": "claude-code",
                    "conversation_id": conv_id,
                    "memory_limit_number": mem_limit,
                    "include_preference": include_prefs,
                    "preference_limit_number": 25,
                    "include_tool_memory": include_tools,
                    "tool_memory_limit_number": 25,
                    "include_skill": include_skills,
                    "skill_limit_number": 25
                });

                // Default relativity 0.5 filters noise (~78% savings) — use 0 for everything, 0.8 for precision
                let rel = arguments
                    .get("relativity")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.5);
                payload
                    .as_object_mut()
                    .unwrap()
                    .insert("relativity".to_string(), json!(rel));
                if let Some(kb_ids) = arguments
                    .get("knowledgebase_ids")
                    .and_then(|v| v.as_array())
                {
                    payload
                        .as_object_mut()
                        .unwrap()
                        .insert("knowledgebase_ids".to_string(), json!(kb_ids));
                } else if let Some(ref kb_id) = self.get_project_kb_id() {
                    // Auto-inject project KB for project-scoped recall
                    payload
                        .as_object_mut()
                        .unwrap()
                        .insert("knowledgebase_ids".to_string(), json!([kb_id]));
                }

                let resp = self.memos_post("/search/memory", api_key, &payload)?;
                let data = resp.get("data").ok_or("No data in response")?;
                self.format_memory_response(data, conv_id, query)
            }

            // ===== BROWSE: Paginated memory listing =====
            "browse" => {
                let page = arguments.get("page").and_then(|v| v.as_i64()).unwrap_or(1);
                let size = arguments
                    .get("limit")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(10)
                    .min(50);
                let include_prefs = arguments
                    .get("include_preferences")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let include_tools = arguments
                    .get("include_tools")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);

                let payload = json!({
                    "user_id": "claude-code",
                    "page": page,
                    "size": size,
                    "include_preference": include_prefs,
                    "include_tool_memory": include_tools
                });

                let resp = self.memos_post("/get/memory", api_key, &payload)?;
                let data = resp.get("data").ok_or("No data in response")?;

                let total = data.get("total").and_then(|v| v.as_i64()).unwrap_or(0);
                let pages = data.get("pages").and_then(|v| v.as_i64()).unwrap_or(0);
                let current = data.get("current").and_then(|v| v.as_i64()).unwrap_or(page);

                let mut out = format!(
                    "Memory Store (page {}/{}, {} total)\n\n",
                    current, pages, total
                );

                // Memories
                if let Some(mems) = data.get("memory_detail_list").and_then(|v| v.as_array()) {
                    out.push_str(&format!("## Memories ({})\n", mems.len()));
                    for mem in mems {
                        let id = mem.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let key = mem.get("memory_key").and_then(|v| v.as_str()).unwrap_or("");
                        let val = mem
                            .get("memory_value")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let mtype = mem
                            .get("memory_type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let conf = mem
                            .get("confidence")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        let status = mem.get("status").and_then(|v| v.as_str()).unwrap_or("");
                        let tags: Vec<&str> = mem
                            .get("tags")
                            .and_then(|v| v.as_array())
                            .map(|arr| arr.iter().filter_map(|t| t.as_str()).collect())
                            .unwrap_or_default();
                        let conv = mem
                            .get("conversation_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");

                        out.push_str(&format!(
                            "- **{}** [id:{} type:{} conf:{:.2} {}]\n",
                            key, id, mtype, conf, status
                        ));
                        out.push_str(&format!("  {}\n", val));
                        if !tags.is_empty() {
                            out.push_str(&format!(
                                "  tags: {} | conv: {}\n",
                                tags.join(", "),
                                conv
                            ));
                        }
                    }
                    out.push('\n');
                }

                // Preferences
                if let Some(prefs) = data
                    .get("preference_detail_list")
                    .and_then(|v| v.as_array())
                    && !prefs.is_empty()
                {
                    out.push_str(&format!("## Preferences ({})\n", prefs.len()));
                    for pref in prefs {
                        let id = pref.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let content = pref
                            .get("preference")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let ptype = pref
                            .get("preference_type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        out.push_str(&format!("- [{}|id:{}] {}\n", ptype, id, content));
                    }
                    out.push('\n');
                }

                // Tool memories
                if let Some(tools) = data
                    .get("tool_memory_detail_list")
                    .and_then(|v| v.as_array())
                    && !tools.is_empty()
                {
                    out.push_str(&format!("## Tool Memories ({})\n", tools.len()));
                    for tool in tools {
                        let id = tool.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let content = tool
                            .get("memory_value")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        out.push_str(&format!("- [id:{}] {}\n", id, content));
                    }
                    out.push('\n');
                }

                Ok(out)
            }

            // ===== DELETE: Remove memories by ID =====
            "delete" => {
                let memory_ids: Vec<String> = arguments
                    .get("memory_ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                if memory_ids.is_empty() {
                    return Err(
                        "Missing memory_ids. Use recall/browse first to find IDs.".to_string()
                    );
                }

                let payload = json!({ "memory_ids": memory_ids });
                let resp = self.memos_post("/delete/memory", api_key, &payload)?;

                if matches!(
                    resp.get("code").and_then(|v| v.as_i64()),
                    Some(0) | Some(200)
                ) {
                    Ok(format!(
                        "Deleted {} memories: {}",
                        memory_ids.len(),
                        memory_ids.join(", ")
                    ))
                } else {
                    let msg = resp
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown error");
                    Err(format!("Cloud memory delete failed: {}", msg))
                }
            }

            // ===== UPDATE: Modify via feedback =====
            "update" => {
                let text = arguments
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing text. Describe correction in natural language.")?;

                let payload = json!({
                    "user_id": "claude-code",
                    "conversation_id": conv_id,
                    "feedback_content": text
                });

                let resp = self.memos_post("/add/feedback", api_key, &payload)?;

                if matches!(
                    resp.get("code").and_then(|v| v.as_i64()),
                    Some(0) | Some(200)
                ) {
                    let task_id = resp
                        .pointer("/data/task_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("n/a");
                    Ok(format!(
                        "Memory updated (task: {}): \"{}\"",
                        task_id,
                        if text.len() > 100 {
                            crate::mcp::safe_prefix(text, 100)
                        } else {
                            text
                        }
                    ))
                } else {
                    let msg = resp
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown error");
                    Err(format!("Cloud memory update failed: {}", msg))
                }
            }

            // ===== HISTORY: Conversation messages =====
            "history" => {
                let limit = arguments
                    .get("limit")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(10)
                    .min(50);

                let payload = json!({
                    "user_id": "claude-code",
                    "conversation_id": conv_id,
                    "message_limit_number": limit
                });

                let resp = self.memos_post("/get/message", api_key, &payload)?;
                let data = resp.get("data").ok_or("No data in response")?;

                if let Some(msgs) = data.get("message_detail_list").and_then(|v| v.as_array()) {
                    if msgs.is_empty() {
                        return Ok(format!(
                            "No conversation history for project '{}'.\n",
                            conv_id
                        ));
                    }
                    let mut out = format!(
                        "Conversation history ({}, {} messages):\n\n",
                        conv_id,
                        msgs.len()
                    );
                    for msg in msgs {
                        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("?");
                        let content = msg.get("content").and_then(|v| v.as_str()).unwrap_or("");
                        let time = msg.get("create_time").and_then(|v| v.as_i64()).unwrap_or(0);
                        let display = if content.len() > 200 {
                            crate::mcp::safe_prefix(content, 200)
                        } else {
                            content
                        };
                        out.push_str(&format!("[{}] {}: {}\n", time, role, display));
                    }
                    Ok(out)
                } else {
                    Ok(format!("No messages found for '{}'.\n", conv_id))
                }
            }

            // ===== TASK_STATUS: Check async processing =====
            "task_status" => {
                let task_id = arguments
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing task_id")?;

                let payload = json!({ "task_id": task_id });
                let resp = self.memos_post("/get/status", api_key, &payload)?;

                if matches!(
                    resp.get("code").and_then(|v| v.as_i64()),
                    Some(0) | Some(200)
                ) {
                    let status = resp
                        .pointer("/data/0/status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    Ok(format!("Task {}: {}", task_id, status))
                } else {
                    let msg = resp
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    Err(format!("Status check failed: {}", msg))
                }
            }

            // ===== STATUS: Connection check =====
            "status" => {
                let payload = json!({"query": "status check", "user_id": "claude-code"});
                let resp = self.memos_post("/search/memory", api_key, &payload)?;

                if matches!(
                    resp.get("code").and_then(|v| v.as_i64()),
                    Some(0) | Some(200)
                ) {
                    // Also get total count via browse
                    let browse_payload = json!({"user_id": "claude-code", "page": 1, "size": 1});
                    let browse_resp = self
                        .memos_post("/get/memory", api_key, &browse_payload)
                        .ok();
                    let total = browse_resp
                        .as_ref()
                        .and_then(|r| r.pointer("/data/total"))
                        .and_then(|v| v.as_i64())
                        .unwrap_or(-1);

                    let kb_info = self
                        .get_project_kb_id()
                        .map(|id| format!("Project KB: {}", id))
                        .unwrap_or_else(|| "Project KB: not created yet".to_string());

                    Ok(format!(
                        "Ganglia Cloud: connected\nAPI key: valid\nTotal memories: {}\nProject: {}\n{}\n",
                        if total >= 0 {
                            total.to_string()
                        } else {
                            "unknown".to_string()
                        },
                        conv_id,
                        kb_info
                    ))
                } else {
                    let msg = resp
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    Ok(format!("Ganglia Cloud: error — {}\n", msg))
                }
            }

            // ===== KB_CREATE: Create knowledge base =====
            "kb_create" => {
                let name = arguments
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing text (knowledge base name)")?;

                let desc = arguments
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                let payload = json!({
                    "knowledgebase_name": name,
                    "description": desc
                });

                let resp = self.memos_post("/create/knowledgebase", api_key, &payload)?;

                if matches!(
                    resp.get("code").and_then(|v| v.as_i64()),
                    Some(0) | Some(200)
                ) {
                    let kb_id = resp
                        .pointer("/data/id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string();

                    // Cache as project KB if none set yet
                    {
                        let mut cached = self.project_kb_id.lock().unwrap();
                        if cached.is_none() {
                            *cached = Some(kb_id.clone());
                            let cg_dir = self.project_root.join(".gng");
                            let _ = std::fs::create_dir_all(&cg_dir);
                            let _ = std::fs::write(cg_dir.join("kb_id"), &kb_id);
                        }
                    }

                    Ok(format!(
                        "Knowledge base created: \"{}\" (id: {})\nSet as project KB — all save/recall/chat now auto-scoped to this KB.",
                        name, kb_id
                    ))
                } else {
                    let msg = resp
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown error");
                    Err(format!("KB create failed: {}", msg))
                }
            }

            // ===== KB_UPLOAD: Upload file to knowledge base =====
            "kb_upload" => {
                let file_path = arguments
                    .get("file_path")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing file_path (local path to PDF/DOCX/TXT/MD/JSON)")?;

                let mut kb_ids: Vec<String> = arguments
                    .get("knowledgebase_ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                // Fallback to project KB
                if kb_ids.is_empty() {
                    if let Some(ref kb_id) = self.get_project_kb_id() {
                        kb_ids.push(kb_id.clone());
                    } else {
                        return Err(
                            "No KB specified and no project KB exists. Run kb_create first."
                                .to_string(),
                        );
                    }
                }

                // Upload via curl multipart
                let url = format!("{}/add/knowledgebase-file", self.memos_base_url);
                let cmd_args = vec![
                    "-s".to_string(),
                    "-X".to_string(),
                    "POST".to_string(),
                    url.to_string(),
                    "-H".to_string(),
                    format!("Authorization: Token {}", api_key),
                    "-F".to_string(),
                    format!("file=@{}", file_path),
                    "-F".to_string(),
                    format!("knowledgebase_id={}", kb_ids[0]),
                ];

                let output = std::process::Command::new("curl")
                    .args(&cmd_args)
                    .output()
                    .map_err(|e| format!("curl failed: {}", e))?;

                let resp: Value = serde_json::from_slice(&output.stdout).map_err(|e| {
                    format!(
                        "Invalid response: {} — raw: {}",
                        e,
                        String::from_utf8_lossy(&output.stdout)
                    )
                })?;

                if matches!(
                    resp.get("code").and_then(|v| v.as_i64()),
                    Some(0) | Some(200)
                ) {
                    let files_info = resp
                        .get("data")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .map(|f| {
                                    let name =
                                        f.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                                    let id = f.get("id").and_then(|v| v.as_str()).unwrap_or("?");
                                    let status =
                                        f.get("status").and_then(|v| v.as_str()).unwrap_or("?");
                                    let size =
                                        f.get("sizeMB").and_then(|v| v.as_f64()).unwrap_or(0.0);
                                    format!("{} (id:{}, {:.2}MB, {})", name, id, size, status)
                                })
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_else(|| "unknown".to_string());
                    Ok(format!("Uploaded to KB '{}': {}", kb_ids[0], files_info))
                } else {
                    let msg = resp
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown error");
                    Err(format!("KB upload failed: {}", msg))
                }
            }

            // ===== KB_FILES: Get files in knowledge base =====
            "kb_files" => {
                let kb_ids: Vec<String> = arguments
                    .get("knowledgebase_ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                let file_ids: Vec<String> = arguments
                    .get("file_ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                if kb_ids.is_empty() {
                    return Err("Missing knowledgebase_ids.".to_string());
                }
                if file_ids.is_empty() {
                    return Err("Missing file_ids. File IDs are returned by kb_upload. Save them for later use.".to_string());
                }

                let payload = json!({
                    "knowledgebase_id": kb_ids[0],
                    "file_ids": file_ids
                });
                let resp = self.memos_post("/get/knowledgebase-file", api_key, &payload)?;

                if matches!(
                    resp.get("code").and_then(|v| v.as_i64()),
                    Some(0) | Some(200)
                ) {
                    let files = resp
                        .pointer("/data/file_detail_list")
                        .and_then(|v| v.as_array());

                    match files {
                        Some(arr) if !arr.is_empty() => {
                            let mut out = format!("Knowledge base files ({}):\n\n", arr.len());
                            for f in arr {
                                let id = f.get("id").and_then(|v| v.as_str()).unwrap_or("");
                                let name =
                                    f.get("name").and_then(|v| v.as_str()).unwrap_or("unnamed");
                                let status = f.get("status").and_then(|v| v.as_str()).unwrap_or("");
                                let size = f.get("size").and_then(|v| v.as_str()).unwrap_or("?");
                                out.push_str(&format!(
                                    "- {} [id:{} size:{}MB status:{}]\n",
                                    name, id, size, status
                                ));
                            }
                            Ok(out)
                        }
                        _ => Ok("No files found.\n".to_string()),
                    }
                } else {
                    let msg = resp
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    Err(format!("KB files failed: {}", msg))
                }
            }

            // ===== KB_DELETE: Delete knowledge base =====
            "kb_delete" => {
                let kb_id = arguments
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing text (knowledge base ID to delete)")?;

                let payload = json!({ "knowledgebase_id": kb_id });
                let resp = self.memos_post("/delete/knowledgebase", api_key, &payload)?;

                if matches!(
                    resp.get("code").and_then(|v| v.as_i64()),
                    Some(0) | Some(200)
                ) {
                    Ok(format!("Knowledge base '{}' deleted.", kb_id))
                } else {
                    let msg = resp
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    Err(format!("KB delete failed: {}", msg))
                }
            }

            // ===== KB_DELETE_FILE: Delete file from knowledge base =====
            "kb_delete_file" => {
                let file_ids: Vec<String> = arguments
                    .get("file_ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                if file_ids.is_empty() {
                    return Err("Missing file_ids. Use kb_files to find IDs first.".to_string());
                }

                let kb_ids: Vec<String> = arguments
                    .get("knowledgebase_ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                if kb_ids.is_empty() {
                    return Err("Missing knowledgebase_ids.".to_string());
                }

                let payload = json!({
                    "knowledgebase_id": kb_ids[0],
                    "file_ids": file_ids
                });
                let resp = self.memos_post("/delete/knowledgebase-file", api_key, &payload)?;

                if matches!(
                    resp.get("code").and_then(|v| v.as_i64()),
                    Some(0) | Some(200)
                ) {
                    Ok(format!(
                        "Deleted {} file(s) from KB '{}'.",
                        file_ids.len(),
                        kb_ids[0]
                    ))
                } else {
                    let msg = resp
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    Err(format!("KB file delete failed: {}", msg))
                }
            }

            // ===== CHAT: Conversational AI with auto-memory (uses /chat endpoint) =====
            "chat" => {
                let query = arguments
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing text (your question/message)")?;

                let mut payload = json!({
                    "user_id": "claude-code",
                    "conversation_id": conv_id,
                    "query": query,
                    "include_preference": true,
                    "preference_limit_number": 25,
                    "add_message_on_answer": true,
                    "stream": false
                });

                let obj = payload.as_object_mut().unwrap();

                // Model selection
                if let Some(model) = arguments.get("model").and_then(|v| v.as_str()) {
                    obj.insert("model_name".to_string(), json!(model));
                }

                // System prompt override
                if let Some(prompt) = arguments.get("system_prompt").and_then(|v| v.as_str()) {
                    obj.insert("system_prompt".to_string(), json!(prompt));
                }

                // KB scope: explicit > auto-project KB
                if let Some(kb_ids) = arguments
                    .get("knowledgebase_ids")
                    .and_then(|v| v.as_array())
                {
                    obj.insert("knowledgebase_ids".to_string(), json!(kb_ids));
                } else if let Some(ref kb_id) = self.get_project_kb_id() {
                    obj.insert("knowledgebase_ids".to_string(), json!([kb_id]));
                }

                // Tool memory
                if arguments
                    .get("include_tools")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    obj.insert("include_tool_memory".to_string(), json!(true));
                    obj.insert("tool_memory_limit_number".to_string(), json!(10));
                }

                // Tags
                if let Some(tags) = arguments.get("tags").and_then(|v| v.as_array()) {
                    obj.insert("tags".to_string(), json!(tags));
                }

                // Write to KB from conversation: explicit > auto-project KB
                if let Some(kb_ids) = arguments
                    .get("allow_knowledgebase_ids")
                    .and_then(|v| v.as_array())
                {
                    obj.insert("allow_knowledgebase_ids".to_string(), json!(kb_ids));
                } else if let Some(ref kb_id) = self.get_project_kb_id() {
                    obj.insert("allow_knowledgebase_ids".to_string(), json!([kb_id]));
                }

                let resp = self.memos_post("/chat", api_key, &payload)?;

                if matches!(
                    resp.get("code").and_then(|v| v.as_i64()),
                    Some(0) | Some(200)
                ) {
                    let answer = resp
                        .pointer("/data/answer")
                        .or_else(|| resp.pointer("/data/content"))
                        .or_else(|| resp.pointer("/data/response"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");

                    let mut out = format!("Ganglia Cloud chat [{}]\n", conv_id);
                    out.push_str("─".repeat(50).as_str());
                    out.push_str("\n\n");

                    if answer.is_empty() {
                        let empty = json!({});
                        let data = resp.get("data").unwrap_or(&empty);
                        out.push_str(&format!(
                            "Raw response: {}\n",
                            serde_json::to_string_pretty(data).unwrap_or_default()
                        ));
                    } else {
                        out.push_str(answer);
                        out.push('\n');
                    }

                    Ok(out)
                } else {
                    let msg = resp
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown error");
                    Err(format!("Cloud chat failed: {}", msg))
                }
            }

            _ => Err(format!(
                "Unknown action: '{}'. Actions: save|recall|chat|browse|delete|update|history|task_status|status | KB: kb_create|kb_upload|kb_files|kb_delete|kb_delete_file",
                action
            )),
        }
    }

    /// Read/write CLAUDE.md instructions (global or local)

    pub(super) async fn tool_config(&self, arguments: &Value) -> Result<String, String> {
        let action = arguments
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or("Missing action (read|write|append|sections)")?;

        let scope = arguments
            .get("scope")
            .and_then(|v| v.as_str())
            .unwrap_or("local");

        let file_path = match scope {
            "global" => {
                let home = std::env::var("HOME").unwrap_or_else(|_| "/home/user".to_string());
                std::path::PathBuf::from(home)
                    .join(".claude")
                    .join("CLAUDE.md")
            }
            _ => self.project_root.join("CLAUDE.md"),
        };

        match action {
            // ===== READ: Get CLAUDE.md content (full or section-filtered) =====
            "read" => {
                let content = match std::fs::read_to_string(&file_path) {
                    Ok(c) => c,
                    Err(_) => {
                        return Ok(format!(
                            "No CLAUDE.md found at {} scope ({}).",
                            scope,
                            file_path.display()
                        ));
                    }
                };

                let section = arguments.get("section").and_then(|v| v.as_str());

                if let Some(header) = section {
                    // Section-filtered read — return only the requested section
                    if let Some(start) = content.find(header) {
                        let section_content = &content[start..];
                        // Find next section of same or higher level
                        let header_level = header.chars().take_while(|c| *c == '#').count();
                        let end = section_content[header.len()..]
                            .find(&format!(
                                "\n{} ",
                                "#".repeat(header_level.min(header_level))
                            ))
                            .or_else(|| {
                                // Also match headers with fewer #'s (higher level)
                                (1..header_level).rev().find_map(|level| {
                                    section_content[header.len()..]
                                        .find(&format!("\n{} ", "#".repeat(level)))
                                })
                            })
                            .map(|p| p + header.len())
                            .unwrap_or(section_content.len());

                        let extracted = &section_content[..end];
                        let lines = extracted.lines().count();
                        Ok(format!(
                            "CLAUDE.md ({}, section '{}', {} lines, {} bytes):\n\n{}",
                            scope,
                            header,
                            lines,
                            extracted.len(),
                            extracted
                        ))
                    } else {
                        Ok(format!(
                            "Section '{}' not found in {} CLAUDE.md.\nUse action='sections' to list available sections.",
                            header, scope
                        ))
                    }
                } else {
                    // Full file read
                    let lines = content.lines().count();
                    Ok(format!(
                        "CLAUDE.md ({}, {} lines, {} bytes):\n\n{}",
                        scope,
                        lines,
                        content.len(),
                        content
                    ))
                }
            }

            // ===== SECTIONS: List all section headers (cheap overview) =====
            "sections" => {
                let content = match std::fs::read_to_string(&file_path) {
                    Ok(c) => c,
                    Err(_) => return Ok(format!("No CLAUDE.md found at {} scope.", scope)),
                };

                let mut sections = Vec::new();
                for line in content.lines() {
                    let trimmed = line.trim();
                    if trimmed.starts_with('#') {
                        let level = trimmed.chars().take_while(|c| *c == '#').count();
                        let title = trimmed[level..].trim();
                        sections.push(format!("{}{}", "  ".repeat(level.saturating_sub(1)), title));
                    }
                }

                let lines = content.lines().count();
                let mut out = format!(
                    "CLAUDE.md ({}, {} lines, {} bytes, {} sections):\n\n",
                    scope,
                    lines,
                    content.len(),
                    sections.len()
                );
                for s in &sections {
                    out.push_str(s);
                    out.push('\n');
                }
                out.push_str(
                    "\nUse action='read', section='## Section Name' to read a specific section.",
                );
                Ok(out)
            }

            // ===== WRITE: Overwrite CLAUDE.md (with backup) =====
            "write" => {
                let content = arguments
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing content for write")?;

                // Ensure parent dir exists
                if let Some(parent) = file_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }

                // Backup existing file before overwrite
                let mut backup_note = String::new();
                if file_path.exists() {
                    let backup_path = file_path.with_extension("md.bak");
                    match std::fs::copy(&file_path, &backup_path) {
                        Ok(_) => {
                            backup_note = format!("\nBackup saved to {}", backup_path.display());
                        }
                        Err(e) => {
                            eprintln!("Warning: failed to backup CLAUDE.md: {}", e);
                        }
                    }
                }

                std::fs::write(&file_path, content)
                    .map_err(|e| format!("Failed to write {}: {}", file_path.display(), e))?;

                // Auto-save to memory
                let summary = if content.len() > 200 {
                    crate::mcp::safe_prefix(content, 200)
                } else {
                    content
                };
                let mem_note = format!("Overwrote {} CLAUDE.md: {}", scope, summary);
                self.auto_save_to_memory(&mem_note).await;

                Ok(format!(
                    "Written {} CLAUDE.md ({} bytes).{}\nAuto-saved change note to memory.",
                    scope,
                    content.len(),
                    backup_note
                ))
            }

            // ===== APPEND: Add content to CLAUDE.md =====
            "append" => {
                let content = arguments
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing content for append")?;

                let section = arguments.get("section").and_then(|v| v.as_str());

                let existing = std::fs::read_to_string(&file_path).unwrap_or_default();

                let new_content = if let Some(header) = section {
                    if let Some(pos) = existing.find(header) {
                        let after_header = pos + header.len();
                        let line_end = existing[after_header..]
                            .find('\n')
                            .map(|p| after_header + p + 1)
                            .unwrap_or(existing.len());

                        let mut result = existing[..line_end].to_string();
                        result.push_str(content);
                        if !content.ends_with('\n') {
                            result.push('\n');
                        }
                        result.push_str(&existing[line_end..]);
                        result
                    } else {
                        let mut result = existing;
                        if !result.ends_with('\n') {
                            result.push('\n');
                        }
                        result.push_str(&format!("\n{}\n", header));
                        result.push_str(content);
                        if !content.ends_with('\n') {
                            result.push('\n');
                        }
                        result
                    }
                } else {
                    let mut result = existing;
                    if !result.ends_with('\n') {
                        result.push('\n');
                    }
                    result.push_str(content);
                    if !content.ends_with('\n') {
                        result.push('\n');
                    }
                    result
                };

                if let Some(parent) = file_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }

                std::fs::write(&file_path, &new_content)
                    .map_err(|e| format!("Failed to write {}: {}", file_path.display(), e))?;

                let mem_note = format!(
                    "Appended to {} CLAUDE.md{}: {}",
                    scope,
                    section
                        .map(|s| format!(" under '{}'", s))
                        .unwrap_or_default(),
                    if content.len() > 150 {
                        crate::mcp::safe_prefix(content, 150)
                    } else {
                        content
                    }
                );
                self.auto_save_to_memory(&mem_note).await;

                Ok(format!(
                    "Appended to {} CLAUDE.md{}.\nAuto-saved change note to memory.",
                    scope,
                    section
                        .map(|s| format!(" under '{}'", s))
                        .unwrap_or_default()
                ))
            }
            _ => Err(format!(
                "Unknown action: {}. Use: read|write|append|sections",
                action
            )),
        }
    }

    /// Auto-save a note to MemOS memory (fire-and-forget)

    pub(super) async fn auto_save_to_memory(&self, note: &str) {
        if let Some(ref api_key) = self.memos_api_key {
            let project_name = self
                .project_root
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "default".to_string());

            let mut payload = json!({
                "user_id": "claude-code",
                "conversation_id": project_name,
                "messages": [{"role": "user", "content": note}],
                "tags": ["config-change"]
            });

            // Auto-inject project KB
            if let Some(ref kb_id) = self.get_project_kb_id() {
                payload
                    .as_object_mut()
                    .unwrap()
                    .insert("allow_knowledgebase_ids".to_string(), json!([kb_id]));
            }

            let _ = self.memos_post("/add/message", api_key, &payload);
        }
    }

    /// Format memory search response

    pub(super) fn format_memory_response(
        &self,
        data: &Value,
        conv_id: &str,
        query: &str,
    ) -> Result<String, String> {
        let mut out = String::new();

        if self.memos_local {
            // Self-hosted format: text_mem[].memories[], pref_mem[], tool_mem[], skill_mem[]
            if let Some(text_mems) = data.get("text_mem").and_then(|v| v.as_array()) {
                let mut has_any = false;
                for cube in text_mems {
                    if let Some(memories) = cube.get("memories").and_then(|v| v.as_array()) {
                        if !memories.is_empty() && !has_any {
                            out.push_str("## Memories\n");
                            has_any = true;
                        }
                        for mem in memories {
                            let id = mem.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            let content = mem.get("memory").and_then(|v| v.as_str()).unwrap_or("");
                            let rel = mem
                                .pointer("/metadata/relativity")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0);
                            let conf = mem
                                .pointer("/metadata/confidence")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0);
                            let mtype = mem
                                .pointer("/metadata/memory_type")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let tags: Vec<&str> = mem
                                .pointer("/metadata/tags")
                                .and_then(|v| v.as_array())
                                .map(|arr| arr.iter().filter_map(|t| t.as_str()).collect())
                                .unwrap_or_default();
                            let ref_id = mem.get("ref_id").and_then(|v| v.as_str()).unwrap_or("");

                            if !content.is_empty() {
                                out.push_str(&format!(
                                    "- [id:{} rel:{:.2} conf:{:.2} type:{} ref:{}]\n",
                                    id, rel, conf, mtype, ref_id
                                ));
                                out.push_str(&format!("  {}\n", content));
                                if !tags.is_empty() {
                                    out.push_str(&format!("  tags: {}\n", tags.join(", ")));
                                }
                            }
                        }
                    }
                }
                if has_any {
                    out.push('\n');
                }
            }

            // Preferences
            if let Some(pref_mems) = data.get("pref_mem").and_then(|v| v.as_array()) {
                let mut has_any = false;
                for cube in pref_mems {
                    if let Some(memories) = cube.get("memories").and_then(|v| v.as_array()) {
                        if !memories.is_empty() && !has_any {
                            out.push_str("## Preferences\n");
                            has_any = true;
                        }
                        for mem in memories {
                            let content = mem.get("memory").and_then(|v| v.as_str()).unwrap_or("");
                            let id = mem.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            if !content.is_empty() {
                                out.push_str(&format!("- [id:{}] {}\n", id, content));
                            }
                        }
                    }
                }
                if has_any {
                    out.push('\n');
                }
            }

            // Tool memories
            if let Some(tool_mems) = data.get("tool_mem").and_then(|v| v.as_array()) {
                let mut has_any = false;
                for cube in tool_mems {
                    if let Some(memories) = cube.get("memories").and_then(|v| v.as_array()) {
                        if !memories.is_empty() && !has_any {
                            out.push_str("## Tool Memories\n");
                            has_any = true;
                        }
                        for mem in memories {
                            let content = mem.get("memory").and_then(|v| v.as_str()).unwrap_or("");
                            let id = mem.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            if !content.is_empty() {
                                out.push_str(&format!("- [id:{}] {}\n", id, content));
                            }
                        }
                    }
                }
                if has_any {
                    out.push('\n');
                }
            }

            // Skills
            if let Some(skill_mems) = data.get("skill_mem").and_then(|v| v.as_array()) {
                let mut has_any = false;
                for cube in skill_mems {
                    if let Some(memories) = cube.get("memories").and_then(|v| v.as_array()) {
                        if !memories.is_empty() && !has_any {
                            out.push_str("## Skills\n");
                            has_any = true;
                        }
                        for mem in memories {
                            let content = mem.get("memory").and_then(|v| v.as_str()).unwrap_or("");
                            if !content.is_empty() {
                                out.push_str(&format!("- {}\n", content));
                            }
                        }
                    }
                }
                if has_any {
                    out.push('\n');
                }
            }
        } else {
            // Cloud format: memory_detail_list, preference_detail_list, etc.
            if let Some(prefs) = data
                .get("preference_detail_list")
                .and_then(|v| v.as_array())
                && !prefs.is_empty()
            {
                out.push_str("## Preferences\n");
                for pref in prefs {
                    let content = pref
                        .get("preference")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let ptype = pref
                        .get("preference_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let rel = pref
                        .get("relativity")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let id = pref.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if !content.is_empty() {
                        out.push_str(&format!(
                            "- [{}|rel:{:.2}|id:{}] {}\n",
                            ptype, rel, id, content
                        ));
                    }
                }
                out.push('\n');
            }

            if let Some(mems) = data.get("memory_detail_list").and_then(|v| v.as_array())
                && !mems.is_empty()
            {
                out.push_str("## Memories\n");
                for mem in mems {
                    let id = mem.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let key = mem.get("memory_key").and_then(|v| v.as_str()).unwrap_or("");
                    let val = mem
                        .get("memory_value")
                        .and_then(|v| v.as_str())
                        .or_else(|| mem.get("memory").and_then(|v| v.as_str()))
                        .unwrap_or("");
                    let rel = mem
                        .get("relativity")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let conf = mem
                        .get("confidence")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let mtype = mem
                        .get("memory_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let tags: Vec<&str> = mem
                        .get("tags")
                        .and_then(|v| v.as_array())
                        .map(|arr| arr.iter().filter_map(|t| t.as_str()).collect())
                        .unwrap_or_default();

                    if !val.is_empty() {
                        out.push_str(&format!(
                            "- **{}** [id:{} rel:{:.2} conf:{:.2} type:{}]\n",
                            key, id, rel, conf, mtype
                        ));
                        out.push_str(&format!("  {}\n", val));
                        if !tags.is_empty() {
                            out.push_str(&format!("  tags: {}\n", tags.join(", ")));
                        }
                    }
                }
                out.push('\n');
            }

            if let Some(tools) = data
                .get("tool_memory_detail_list")
                .and_then(|v| v.as_array())
                && !tools.is_empty()
            {
                out.push_str("## Tool Memories\n");
                for tool in tools {
                    let val = tool
                        .get("memory_value")
                        .and_then(|v| v.as_str())
                        .or_else(|| tool.get("memory").and_then(|v| v.as_str()))
                        .unwrap_or("");
                    let id = tool.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if !val.is_empty() {
                        out.push_str(&format!("- [id:{}] {}\n", id, val));
                    }
                }
                out.push('\n');
            }

            if let Some(skills) = data.get("skill_detail_list").and_then(|v| v.as_array())
                && !skills.is_empty()
            {
                out.push_str("## Skills\n");
                for skill in skills {
                    if let Some(content) = skill.get("skill").and_then(|v| v.as_str()) {
                        out.push_str(&format!("- {}\n", content));
                    }
                }
                out.push('\n');
            }
        }

        if out.is_empty() {
            Ok(format!(
                "No memories found for '{}' in project '{}'.\n",
                query, conv_id
            ))
        } else {
            Ok(format!(
                "Recalled memories (project: {}, query: \"{}\"):\n\n{}",
                conv_id, query, out
            ))
        }
    }

    /// Local fallback for code_memory when no MemOS is configured.
    /// Stores entries as JSONL under ~/.gng/memory/<project>.jsonl with
    /// Ollama-backed embeddings for semantic recall.

    /// Run the local-memory dispatch on the blocking pool.
    ///
    /// `tool_memory_local` is synchronous: it takes a global mutex and then makes
    /// blocking `ureq` calls to Ollama while holding it — `ollama_classify` with a
    /// 300s timeout, `local_memory_embed` with 60s. The serve runtime has four
    /// workers by default, so four concurrent saves against a slow or hung Ollama
    /// pin every one of them. The accept loop lives on the `block_on` thread and
    /// keeps accepting throughout, which is why the daemon then passes every
    /// liveness check while answering nothing at all. The blocking pool exists
    /// for precisely this kind of work.
    pub(super) async fn tool_memory_local_off_runtime(
        &self,
        arguments: &Value,
        action: &str,
        project_name: &str,
        graph: Option<&crate::cozo_store::CozoStore>,
    ) -> Result<String, String> {
        // Without an Arc to hand the pool (direct construction in tests) run
        // inline rather than refuse the call.
        let Some(me) = self.arc_self() else {
            return self.tool_memory_local(arguments, action, project_name, graph);
        };
        let args = arguments.clone();
        let action = action.to_string();
        let project = project_name.to_string();
        let graph = graph.cloned();
        tokio::task::spawn_blocking(move || {
            me.tool_memory_local(&args, &action, &project, graph.as_ref())
        })
        .await
        .map_err(|e| format!("memory task panicked: {e}"))?
    }

    pub(super) fn tool_memory_local(
        &self,
        arguments: &Value,
        action: &str,
        project_name: &str,
        graph: Option<&crate::cozo_store::CozoStore>,
    ) -> Result<String, String> {
        use crate::local_memory as lm;

        // Serialize all file ops on the JSONL — parallel JSON-RPC handlers
        // would otherwise race on read-modify-write (delete vs status, save
        // vs save, etc.).
        // Ollama round-trips are network calls. Doing them under the global memory
        // lock serialises every other memory operation behind a remote service, so
        // they happen out here, before the lock is taken. Both degrade to a local
        // fallback when Ollama is unavailable, so neither can fail the save.
        let (precomputed_category, precomputed_embedding): (
            Option<String>,
            Option<(Vec<f32>, String)>,
        ) = if action == "save" {
            let text = arguments.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let explicit = arguments.get("category").and_then(|v| v.as_str());
            let needs_classify =
                !matches!(explicit, Some(raw) if !raw.trim().is_empty()) && explicit != Some("");
            (
                if needs_classify {
                    lm::ollama_classify(text)
                } else {
                    None
                },
                Self::local_memory_embed(text).ok(),
            )
        } else {
            (None, None)
        };
        let _guard = self.local_memory_lock.lock().map_err(|e| e.to_string())?;

        let conv = arguments
            .get("conversation_id")
            .and_then(|v| v.as_str())
            .unwrap_or(project_name)
            .to_string();

        match action {
            "status" => {
                let path = lm::display_path(&conv);
                let count = lm::load_all(&conv).map(|e| e.len()).unwrap_or(0);
                Ok(format!(
                    "Memory: local store\n\
                     Project:  {}\n\
                     Storage:  {}\n\
                     Entries:  {}\n\
                     Embedder: Ollama ({})\n\
                     \n\
                     Tip: pass cloud=true on save/recall to use the built-in cloud memory \
                     for cross-machine sync.",
                    conv,
                    path,
                    count,
                    std::env::var("GL_OLLAMA_EMBED_MODEL")
                        .unwrap_or_else(|_| "nomic-embed-text".to_string()),
                ))
            }
            "save" => {
                let text = arguments
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing text to save")?;
                let tags: Vec<String> = arguments
                    .get("tags")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                // Category resolution order:
                //   1. Explicit `category` arg (validated against the bucket list)
                //   2. Ollama LLM classifier (`/api/generate` with a tight prompt)
                //   3. Heuristic classify_text() fallback
                //   4. Empty (only if the caller passes category="" explicitly to opt out)
                let explicit_category = arguments.get("category").and_then(|v| v.as_str());
                let (category, classified_via): (String, &str) = match explicit_category {
                    Some(raw) if !raw.trim().is_empty() => (
                        lm::normalize_category(raw).map_err(|e| e.to_string())?,
                        "explicit",
                    ),
                    Some("") => (String::new(), "opted-out"),
                    _ => match precomputed_category.clone() {
                        Some(c) => (c, "llm"),
                        None => (lm::classify_text(text).to_string(), "auto"),
                    },
                };

                // Best-effort embedding — entry still saves with empty
                // vector if Ollama is offline.
                let (embedding, embedding_model) =
                    precomputed_embedding.clone().unwrap_or_default();

                // Todos are born "open" so the `todos` action can list them;
                // all other entries get an empty status (only meaningful for todos).
                let status = if category == "todo" {
                    "open".to_string()
                } else {
                    String::new()
                };

                let entry = lm::LocalMemoryEntry {
                    id: lm::new_id(),
                    text: text.to_string(),
                    tags,
                    created_at: chrono::Utc::now().to_rfc3339(),
                    project: conv.clone(),
                    embedding,
                    embedding_model,
                    category,
                    status,
                };
                lm::append(&conv, &entry).map_err(|e| e.to_string())?;

                // Graph dual-write — best-effort, never fails the save. If
                // the marker is missing, lazily promote the entire JSONL
                // first so the new node lands in a fully-populated graph.
                let mut graph_summary = String::new();
                if let Some(cozo) = graph {
                    if !lm::is_graph_imported(&conv)
                        && let Ok(n) = promote_jsonl_to_graph(cozo, &conv)
                    {
                        let _ = lm::mark_graph_imported(&conv);
                        if n > 0 {
                            graph_summary
                                .push_str(&format!(" [graph: imported {} prior entries]", n));
                        }
                    }
                    let edges = upsert_memory_with_links(cozo, &entry);
                    if edges > 0 {
                        graph_summary.push_str(&format!(" [+{} graph links]", edges));
                    }
                }

                let total = lm::load_all(&conv).map(|e| e.len()).unwrap_or(0);
                let category_note = match (classified_via, entry.category.as_str()) {
                    ("explicit", c) if !c.is_empty() => format!(" [category: {}]", c),
                    ("llm", c) if !c.is_empty() => format!(" [llm-category: {}]", c),
                    ("auto", c) if !c.is_empty() => format!(" [auto-category: {}]", c),
                    _ => String::new(),
                };
                Ok(format!(
                    "Memorized [{}]: \"{}\" (project: {}, total: {}){}{}",
                    entry.id,
                    if text.len() > 100 {
                        crate::mcp::safe_prefix(text, 100)
                    } else {
                        text
                    },
                    conv,
                    total,
                    category_note,
                    graph_summary,
                ))
            }
            "related" => {
                let text = arguments
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing text — pass a symbol name or file path")?;
                let cozo = graph.ok_or(
                    "code_memory(action=\"related\") requires the local Cozo backend. \
                     Run `gng watch` once to initialize, or this project is on the shared backend.",
                )?;
                // Heuristic: if text contains `/` or a source-file extension,
                // treat it as a file lookup; otherwise as a symbol name.
                let looks_like_file = text.contains('/')
                    || [
                        ".rs", ".ts", ".tsx", ".js", ".py", ".go", ".java", ".cs", ".md", ".astro",
                        ".vue", ".toml", ".yml", ".yaml", ".json",
                    ]
                    .iter()
                    .any(|e| text.ends_with(e));
                let hits = if looks_like_file {
                    cozo.query_memories_mentioning_file(text)
                        .map_err(|e| e.to_string())?
                } else {
                    cozo.query_memories_about(text).map_err(|e| e.to_string())?
                };
                if hits.is_empty() {
                    return Ok(format!(
                        "No memories linked to {} `{}`.\n\
                         Try `code_memory(action=\"recall\", text=\"…\")` for semantic search.",
                        if looks_like_file { "file" } else { "symbol" },
                        text,
                    ));
                }
                let mut out = format!(
                    "{} {} for {} `{}`:\n",
                    hits.len(),
                    if hits.len() == 1 {
                        "memory"
                    } else {
                        "memories"
                    },
                    if looks_like_file { "file" } else { "symbol" },
                    text,
                );
                for (id, body) in &hits {
                    let preview = if body.len() > 120 {
                        crate::mcp::safe_prefix(body, 120)
                    } else {
                        body
                    };
                    out.push_str(&format!("  [{}] {}\n", id, preview));
                }
                Ok(out)
            }
            "recall" => {
                let query = arguments.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let limit = arguments
                    .get("limit")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(9)
                    .clamp(1, 50) as usize;
                // Progressive-disclosure layer: "index" (~60 ch preview, default —
                // token-frugal browse), "summary" (~200 ch + tags), "full" (entire
                // body + tags + created_at). Lets agents browse cheaply and only
                // pull full bodies when they need the detail.
                let layer = arguments
                    .get("layer")
                    .and_then(|v| v.as_str())
                    .unwrap_or("index");
                // Optional category filter — narrows to one bucket before scoring.
                let category_filter = match arguments.get("category").and_then(|v| v.as_str()) {
                    Some(raw) if !raw.trim().is_empty() => {
                        Some(lm::normalize_category(raw).map_err(|e| e.to_string())?)
                    }
                    _ => None,
                };
                let mut entries = lm::load_all(&conv).map_err(|e| e.to_string())?;
                if let Some(ref cat) = category_filter {
                    entries.retain(|e| &e.category == cat);
                }
                if entries.is_empty() {
                    return Ok(format!(
                        "No memories yet for project '{}'.\nUse code_memory(action=\"save\", text=\"…\") first.",
                        conv
                    ));
                }

                // If Ollama can embed the query, rank by cosine. Otherwise
                // fall back to BM25 lexical scoring — proper IDF + tf
                // saturation, much better than substring matching.
                let mut scored: Vec<(f32, &lm::LocalMemoryEntry)> = if !query.is_empty() {
                    if let Ok((q_vec, _)) = Self::local_memory_embed(query) {
                        entries
                            .iter()
                            .map(|e| (lm::cosine(&q_vec, &e.embedding), e))
                            .collect()
                    } else {
                        bm25_score(query, &entries)
                    }
                } else {
                    // No query → return most-recent
                    entries
                        .iter()
                        .enumerate()
                        .map(|(i, e)| (i as f32, e))
                        .collect()
                };

                scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

                let top = scored
                    .into_iter()
                    .take(limit)
                    .filter(|(s, _)| query.is_empty() || *s > 0.0)
                    .collect::<Vec<_>>();

                if top.is_empty() {
                    return Ok(format!(
                        "No memories matched '{}' in project '{}'.",
                        query, conv
                    ));
                }

                let mut out = String::new();
                out.push_str(&format!(
                    "Recalled memories (project: {}, query: \"{}\", layer: {}):\n\n",
                    conv, query, layer
                ));
                let preview_len = match layer {
                    "summary" => 200,
                    "full" => usize::MAX,
                    _ => 60, // "index" + any unknown value
                };
                // Populate numeric aliases: #1, #2, … → real IDs
                let mut aliases: HashMap<usize, String> = HashMap::new();
                for (idx, (_, e)) in top.iter().enumerate() {
                    aliases.insert(idx + 1, e.id.clone());
                }
                // "last" stored at index 0
                if let Some((_, e)) = top.last() {
                    aliases.insert(0, e.id.clone());
                }
                if let Ok(mut guard) = self.memory_aliases.lock() {
                    *guard = aliases;
                }
                for (idx, (score, e)) in top.iter().enumerate() {
                    let body = if e.text.len() > preview_len && preview_len != usize::MAX {
                        // floor to char boundary — text may contain em dashes,
                        // ellipses, or emoji that land mid-codepoint at the
                        // raw preview_len. Fixes prod panic seen on Alembic
                        // docstring with `—` at bytes 37..40.
                        format!("{}…", crate::mcp::safe_prefix(&e.text, preview_len))
                    } else {
                        e.text.clone()
                    };
                    out.push_str(&format!(
                        "#{} [{:.3}] {} — {}\n",
                        idx + 1,
                        score,
                        &e.id,
                        body
                    ));
                    if layer != "index" && !e.tags.is_empty() {
                        out.push_str(&format!("        tags: {}\n", e.tags.join(", ")));
                    }
                    if layer == "full" {
                        out.push_str(&format!("        created_at: {}\n", e.created_at));
                    }
                }
                if layer == "index" {
                    out.push_str(
                        "\n(Layer: index — pass layer=\"summary\" or \"full\" for more detail per entry.)\n",
                    );
                    out.push_str(
                        "(Aliases: pass \"#1\", \"#2\", … or \"last\" as memory_ids to delete without copying IDs.)\n",
                    );
                }
                Ok(out)
            }
            "browse" | "list" => {
                let page = arguments
                    .get("page")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(1)
                    .max(1) as usize;
                let limit = arguments
                    .get("limit")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(20)
                    .clamp(1, 200) as usize;
                let category_filter = match arguments.get("category").and_then(|v| v.as_str()) {
                    Some(raw) if !raw.trim().is_empty() => {
                        Some(lm::normalize_category(raw).map_err(|e| e.to_string())?)
                    }
                    _ => None,
                };
                let mut entries = lm::load_all(&conv).map_err(|e| e.to_string())?;
                if let Some(ref cat) = category_filter {
                    entries.retain(|e| &e.category == cat);
                }
                entries.sort_by(|a, b| b.created_at.cmp(&a.created_at));
                let total = entries.len();
                let start = (page - 1) * limit;
                let end = (start + limit).min(total);
                if start >= total {
                    return Ok(format!(
                        "Memory page {} is empty (total {} entries).",
                        page, total
                    ));
                }
                let mut out = format!(
                    "Memory entries {}–{} of {} (project: {}):\n\n",
                    start + 1,
                    end,
                    total,
                    conv
                );
                // Populate numeric aliases for this page
                let mut aliases: HashMap<usize, String> = HashMap::new();
                for (page_idx, e) in entries[start..end].iter().enumerate() {
                    aliases.insert(page_idx + 1, e.id.clone());
                }
                if let Some(e) = entries[start..end].last() {
                    aliases.insert(0, e.id.clone()); // "last"
                }
                if let Ok(mut guard) = self.memory_aliases.lock() {
                    *guard = aliases;
                }
                for (page_idx, e) in entries[start..end].iter().enumerate() {
                    out.push_str(&format!(
                        "#{} {}  {}\n  {}\n",
                        page_idx + 1,
                        e.id,
                        e.created_at,
                        if e.text.len() > 200 {
                            crate::mcp::safe_prefix(&e.text, 200)
                        } else {
                            &e.text
                        }
                    ));
                    if !e.category.is_empty() {
                        out.push_str(&format!("  category: {}\n", e.category));
                    }
                    if !e.tags.is_empty() {
                        out.push_str(&format!("  tags: {}\n", e.tags.join(", ")));
                    }
                    out.push('\n');
                }
                out.push_str(
                    "(Aliases: pass \"#1\", \"#2\", … or \"last\" as memory_ids to delete.\n)",
                );
                Ok(out)
            }
            "todos" => {
                // Lists todo-category entries. By default only open ones; pass
                // include_done=true to see completed history too.
                let include_done = arguments
                    .get("include_done")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let mut entries = lm::load_all(&conv).map_err(|e| e.to_string())?;
                entries.retain(|e| e.category == "todo");
                if !include_done {
                    entries.retain(|e| e.status != "done");
                }
                entries.sort_by(|a, b| a.created_at.cmp(&b.created_at));

                if entries.is_empty() {
                    let scope = if include_done { "any" } else { "open" };
                    return Ok(format!(
                        "No {} todos for project '{}'.\n\
                         Capture one with code_memory(action=\"save\", text=\"…\", category=\"todo\").",
                        scope, conv
                    ));
                }

                let mut out = format!("{} todo(s) for project {}:\n\n", entries.len(), conv);
                let mut aliases: HashMap<usize, String> = HashMap::new();
                for (idx, e) in entries.iter().enumerate() {
                    aliases.insert(idx + 1, e.id.clone());
                    let marker = if e.status == "done" { "[x]" } else { "[ ]" };
                    let body = if e.text.len() > 160 {
                        crate::mcp::safe_prefix(&e.text, 160).to_string()
                    } else {
                        e.text.clone()
                    };
                    out.push_str(&format!(
                        "#{} {} {}  {}\n  {}\n\n",
                        idx + 1,
                        marker,
                        e.id,
                        e.created_at,
                        body
                    ));
                }
                if let Some(e) = entries.last() {
                    aliases.insert(0, e.id.clone());
                }
                if let Ok(mut guard) = self.memory_aliases.lock() {
                    *guard = aliases;
                }
                out.push_str(
                    "(Complete: code_memory(action=\"complete\", memory_ids=[\"#1\", …]).)\n",
                );
                Ok(out)
            }
            "complete" => {
                let raw_ids: Vec<String> = arguments
                    .get("memory_ids")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                if raw_ids.is_empty() {
                    return Err("complete requires memory_ids: [\"mem_…\", \"#1\", …]".to_string());
                }
                // Resolve numeric aliases against the most recent recall/browse/todos call.
                let aliases_snap: HashMap<usize, String> = self
                    .memory_aliases
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                let ids: Vec<String> = raw_ids
                    .into_iter()
                    .map(|s| {
                        let trimmed = s.trim_start_matches('#');
                        if s == "last" {
                            aliases_snap.get(&0).cloned().unwrap_or(s)
                        } else if let Ok(n) = trimmed.parse::<usize>() {
                            aliases_snap.get(&n).cloned().unwrap_or_else(|| s.clone())
                        } else {
                            s
                        }
                    })
                    .collect();

                let entries = lm::load_all(&conv).map_err(|e| e.to_string())?;
                let mut flipped: Vec<String> = Vec::new();
                let mut skipped_not_todo: Vec<String> = Vec::new();
                let mut not_found: Vec<String> = Vec::new();
                let updated: Vec<lm::LocalMemoryEntry> = entries
                    .into_iter()
                    .map(|mut e| {
                        if ids.contains(&e.id) {
                            if e.category == "todo" {
                                if e.status != "done" {
                                    e.status = "done".to_string();
                                    flipped.push(e.id.clone());
                                }
                            } else {
                                skipped_not_todo.push(e.id.clone());
                            }
                        }
                        e
                    })
                    .collect();

                for wanted in &ids {
                    if !updated.iter().any(|e| &e.id == wanted) {
                        not_found.push(wanted.clone());
                    }
                }

                if !flipped.is_empty() {
                    lm::rewrite(&conv, &updated).map_err(|e| e.to_string())?;
                }

                let mut out = format!("Completed {} todo(s).", flipped.len());
                if !skipped_not_todo.is_empty() {
                    out.push_str(&format!(
                        "\nSkipped {} non-todo entrie(s): {}",
                        skipped_not_todo.len(),
                        skipped_not_todo.join(", ")
                    ));
                }
                if !not_found.is_empty() {
                    out.push_str(&format!("\nUnknown id(s): {}", not_found.join(", ")));
                }
                Ok(out)
            }
            "delete" => {
                let raw_ids: Vec<String> = arguments
                    .get("memory_ids")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                if raw_ids.is_empty() {
                    return Err("delete requires memory_ids: [\"mem_…\", …]".to_string());
                }
                // Resolve numeric aliases (#1, 1, "last") to real IDs using
                // the map populated by the most recent recall/browse call.
                let aliases_snap: HashMap<usize, String> = self
                    .memory_aliases
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                let ids: Vec<String> = raw_ids
                    .into_iter()
                    .map(|s| {
                        let trimmed = s.trim_start_matches('#');
                        if s == "last" {
                            aliases_snap.get(&0).cloned().unwrap_or(s)
                        } else if let Ok(n) = trimmed.parse::<usize>() {
                            aliases_snap.get(&n).cloned().unwrap_or_else(|| s.clone())
                        } else {
                            s
                        }
                    })
                    .collect();
                let entries = lm::load_all(&conv).map_err(|e| e.to_string())?;
                let before = entries.len();
                let kept: Vec<_> = entries
                    .into_iter()
                    .filter(|e| !ids.contains(&e.id))
                    .collect();
                let removed = before - kept.len();
                lm::rewrite(&conv, &kept).map_err(|e| e.to_string())?;
                Ok(format!(
                    "Removed {} entrie(s) (was {}, now {})",
                    removed,
                    before,
                    kept.len()
                ))
            }
            "gc" => {
                // Garbage-collect by per-tag TTL. Different memory types decay
                // at different rates; entries past their TTL are removed.
                // Tag → days. "permanent" never expires. Defaults to 90d.
                let dry_run = arguments
                    .get("dry_run")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let entries = lm::load_all(&conv).map_err(|e| e.to_string())?;
                let now = chrono::Utc::now();
                let mut kept: Vec<lm::LocalMemoryEntry> = Vec::new();
                let mut expired: Vec<(String, i64, &'static str)> = Vec::new(); // (id, age_days, reason)
                for e in entries.into_iter() {
                    let created = chrono::DateTime::parse_from_rfc3339(&e.created_at)
                        .map(|dt| dt.with_timezone(&chrono::Utc));
                    let age_days = match &created {
                        Ok(c) => (now - *c).num_days(),
                        Err(_) => 0,
                    };
                    let (ttl_days, reason) = ttl_for_tags(&e.tags);
                    if ttl_days > 0 && age_days > ttl_days {
                        expired.push((e.id.clone(), age_days, reason));
                    } else {
                        kept.push(e);
                    }
                }
                if !dry_run {
                    lm::rewrite(&conv, &kept).map_err(|e| e.to_string())?;
                }
                let mut out = format!(
                    "🗑️ MEMORY GC — {}{}: {} expired, {} retained\n",
                    if dry_run { "DRY RUN " } else { "" },
                    conv,
                    expired.len(),
                    kept.len()
                );
                if !expired.is_empty() {
                    out.push_str("\nExpired entries:\n");
                    for (id, age, reason) in expired.iter().take(50) {
                        out.push_str(&format!("  - {} ({} days old, {})\n", id, age, reason));
                    }
                    if expired.len() > 50 {
                        out.push_str(&format!("  …and {} more\n", expired.len() - 50));
                    }
                }
                if dry_run {
                    out.push_str("\nDry run — no entries removed. Pass dry_run=false to apply.\n");
                }
                Ok(out)
            }
            other => Err(format!("Local memory does not support action '{}'", other)),
        }
    }

    /// One-shot Ollama embed for the local memory fallback. Returns the
    /// vector + model id, or an error if Ollama isn't reachable.

    pub(super) fn local_memory_embed(text: &str) -> Result<(Vec<f32>, String), String> {
        use crate::embeddings::EmbeddingProvider;
        let model = std::env::var("GL_OLLAMA_EMBED_MODEL")
            .unwrap_or_else(|_| "nomic-embed-text".to_string());
        let base =
            std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://localhost:11434".to_string());
        let provider = crate::embeddings::ollama::OllamaProvider::new(base, model.clone());
        let vecs = provider
            .embed(&[text])
            .map_err(|e| format!("Ollama embed failed: {}", e))?;
        let v = vecs.into_iter().next().unwrap_or_default();
        Ok((v, model))
    }

    /// Map cloud endpoint to self-hosted endpoint

    pub(super) fn memos_endpoint(&self, cloud_endpoint: &str) -> String {
        if self.memos_local {
            // Cloud → Self-hosted mapping
            match cloud_endpoint {
                "/add/message" => "/add".to_string(),
                "/search/memory" => "/search".to_string(),
                "/get/memory" => "/get_memory".to_string(),
                "/delete/memory" => "/delete_memory".to_string(),
                "/add/feedback" => "/feedback".to_string(),
                "/get/message" => "/get_all".to_string(),
                "/get/status" => "/scheduler/status".to_string(),
                "/create/knowledgebase" => "/create_knowledgebase".to_string(),
                "/delete/knowledgebase" => "/delete_knowledgebase".to_string(),
                "/add/knowledgebase-file" => "/add_knowledgebase_file".to_string(),
                "/get/knowledgebase-file" => "/get_knowledgebase_file".to_string(),
                "/delete/knowledgebase-file" => "/delete_knowledgebase_file".to_string(),
                other => other.to_string(),
            }
        } else {
            cloud_endpoint.to_string()
        }
    }

    /// Remap payload fields for self-hosted (conversation_id → mem_cube_id, etc.)

    pub(super) fn memos_adapt_payload(&self, endpoint: &str, payload: &Value) -> Value {
        if !self.memos_local {
            return payload.clone();
        }

        let mut adapted = payload.clone();
        let obj = adapted.as_object_mut().unwrap();

        // Self-hosted uses mem_cube_id instead of conversation_id
        if let Some(conv) = obj.remove("conversation_id") {
            obj.insert("mem_cube_id".to_string(), conv);
        }

        // Self-hosted add requires session_id and sync mode
        if endpoint == "/add/message" {
            obj.entry("async_mode".to_string()).or_insert(json!("sync"));
            obj.entry("session_id".to_string())
                .or_insert(json!("gng-session"));
        }

        adapted
    }

    /// Helper: POST JSON to MemOS (Cloud or Self-Hosted) via in-process ureq.
    /// 30s timeout — never hangs the MCP server.

    pub(super) fn memos_post(
        &self,
        endpoint: &str,
        api_key: &str,
        payload: &Value,
    ) -> Result<Value, String> {
        let mapped_endpoint = self.memos_endpoint(endpoint);
        let adapted_payload = self.memos_adapt_payload(endpoint, payload);

        let url = format!("{}{}", self.memos_base_url, mapped_endpoint);

        let agent = ureq::AgentBuilder::new()
            .timeout(std::time::Duration::from_secs(30))
            .build();

        let mut req = agent.post(&url).set("Content-Type", "application/json");
        // Send the key on every request, self-hosted included. The self-hosted
        // server uses it as the per-user scoping prefix so each license/account
        // gets its own bucket without any admin-side config.
        if !api_key.is_empty() {
            req = req.set("Authorization", &format!("Token {}", api_key));
        }

        match req.send_json(adapted_payload) {
            Ok(resp) => {
                // Read the body as a string first so we can both attribute its
                // size to per-user cloud-memory usage AND parse it as JSON.
                let body = resp
                    .into_string()
                    .map_err(|e| format!("Failed to read MemOS body: {}", e))?;
                if let Some(reporter) = &self.usage_reporter {
                    reporter.bump_cloud(body.len());
                }
                serde_json::from_str::<Value>(&body)
                    .map_err(|e| format!("Invalid JSON from MemOS: {}", e))
            }
            Err(ureq::Error::Status(code, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                Err(format!("MemOS HTTP {}: {}", code, body))
            }
            Err(e) => Err(format!("MemOS request failed: {}", e)),
        }
    }

    // === SMART TOOLS: MemOS comprehension layer ===

    /// Send content to MemOS for comprehension and return the digest

    pub(super) fn memos_digest(&self, content: &str, question: &str) -> Result<String, String> {
        self.memos_digest_with_source(content, question, None)
    }

    pub(super) fn memos_digest_with_source(
        &self,
        content: &str,
        question: &str,
        source_path: Option<&str>,
    ) -> Result<String, String> {
        let api_key = self.memos_api_key.as_deref().unwrap_or("");
        if api_key.is_empty() && !self.memos_local {
            return Err(
                "Cloud memory unavailable. Set GL_MEMOS_KEY or GL_MEMOS_SELF_HOSTED to enable it.".to_string(),
            );
        }

        // Block sensitive source files from being sent to MemOS.
        // Match on path components / extensions, not raw substring, so
        // `auth_token.ts` or `credentials_helper.go` aren't false positives.
        if let Some(path) = source_path {
            let p = std::path::Path::new(path);
            let basename = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
            let blocked = matches!(ext, "key" | "pem" | "p12" | "pfx" | "crt" | "asc" | "gpg")
                || basename == ".env"
                || basename.starts_with(".env.")
                || basename == "credentials"
                || basename == "credentials.json"
                || basename == "id_rsa"
                || basename == "id_ed25519"
                || basename == "id_ecdsa";
            if blocked {
                return Err(format!(
                    "Content blocked by security policy: '{}' looks like a secrets file",
                    path
                ));
            }
        }

        // Redact sensitive lines before sending to MemOS
        let redacted = redact_sensitive(content);

        let project_name = self
            .project_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project");
        let conv_id = format!("gng-{}", project_name);

        let system_prompt = "You are a code comprehension assistant. Read the provided code/data and answer the question concisely. \
            Keep function names, parameter names, and key logic. Be precise and brief — your answer replaces reading raw code. \
            Maximum 200 words.";

        let query = format!("Question: {}\n\nCode/Data:\n{}", question, redacted);

        let mut payload = json!({
            "user_id": "claude-code",
            "conversation_id": conv_id,
            "query": query,
            "system_prompt": system_prompt,
            "include_preference": false,
            "add_message_on_answer": false,
            "stream": false
        });

        // Auto-scope to project KB
        if let Some(ref kb_id) = self.get_project_kb_id() {
            payload
                .as_object_mut()
                .unwrap()
                .insert("knowledgebase_ids".to_string(), json!([kb_id]));
        }

        let resp = self.memos_post("/chat", api_key, &payload)?;

        if matches!(
            resp.get("code").and_then(|v| v.as_i64()),
            Some(0) | Some(200)
        ) {
            let answer = resp
                .pointer("/data/answer")
                .or_else(|| resp.pointer("/data/content"))
                .or_else(|| resp.pointer("/data/response"))
                .and_then(|v| v.as_str())
                .unwrap_or("");

            if answer.is_empty() {
                Err("Cloud returned empty digest".to_string())
            } else {
                Ok(answer.to_string())
            }
        } else {
            let msg = resp
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown error");
            Err(format!("Cloud digest failed: {}", msg))
        }
    }

    /// Get git short hash for a file (for cache invalidation)

    pub(super) fn file_git_hash(&self, _subject: &str) -> Option<String> {
        // Find file path for this symbol from the graph
        // Fallback: use HEAD short hash as a session marker
        let output = std::process::Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .current_dir(&self.project_root)
            .output()
            .ok()?;
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Save digest to local cache (.gng/digests.json) with git hash for invalidation

    pub(super) fn save_digest_local(&self, subject: &str, digest: &str) {
        let cache_path = self.project_root.join(".gng").join("digests.json");
        let _ = std::fs::create_dir_all(self.project_root.join(".gng"));

        // Load existing cache
        let mut cache: serde_json::Map<String, Value> = std::fs::read_to_string(&cache_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let git_hash = self.file_git_hash(subject).unwrap_or_default();

        cache.insert(
            subject.to_string(),
            json!({
                "digest": digest,
                "git_hash": git_hash,
                "timestamp": chrono::Utc::now().to_rfc3339(),
            }),
        );

        let _ = std::fs::write(
            &cache_path,
            serde_json::to_string_pretty(&Value::Object(cache)).unwrap_or_default(),
        );
    }

    /// Load digest from local cache, returns None if stale (git hash changed)

    pub(super) fn load_digest_local(&self, subject: &str) -> Option<String> {
        let cache_path = self.project_root.join(".gng").join("digests.json");
        let cache: serde_json::Map<String, Value> = std::fs::read_to_string(&cache_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())?;

        let entry = cache.get(subject)?;
        let cached_hash = entry.get("git_hash").and_then(|v| v.as_str()).unwrap_or("");
        let current_hash = self.file_git_hash(subject).unwrap_or_default();

        // Invalidate if git hash changed
        if !cached_hash.is_empty() && cached_hash != current_hash {
            return None; // Stale
        }

        entry
            .get("digest")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }

    /// Save a digest to MemOS memory + local cache for future recall

    pub(super) fn memos_save_digest(&self, subject: &str, digest: &str) {
        // Always save to local cache with git hash
        self.save_digest_local(subject, digest);
        let api_key = match self.memos_api_key.as_deref() {
            Some(k) if !k.is_empty() => k,
            _ if self.memos_local => "",
            _ => return,
        };

        let project_name = self
            .project_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project");
        let conv_id = format!("gng-{}", project_name);

        let text = format!("[code-digest] {}: {}", subject, digest);

        let mut payload = json!({
            "user_id": "claude-code",
            "conversation_id": conv_id,
            "text": text,
            "async_mode": "sync"
        });

        if let Some(ref kb_id) = self.get_project_kb_id() {
            payload
                .as_object_mut()
                .unwrap()
                .insert("allow_knowledgebase_ids".to_string(), json!([kb_id]));
        }

        // Fire and forget — don't block on save
        let _ = self.memos_post("/add/message", api_key, &payload);
    }

    /// code_checkpoint: Session state management
    /// Works with MemOS (preferred) or local file fallback (.gng/checkpoint.json)

    pub(super) async fn tool_checkpoint(&self, args: &Value) -> Result<String, String> {
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'action' (save/restore/status)")?;

        let total_tokens = self.session_tokens.load(Ordering::Relaxed);
        let call_count = self.session_call_count.load(Ordering::Relaxed);

        match action {
            "status" => {
                let warn_threshold = self.token_warn_threshold;
                let block_threshold = self.token_block_threshold;
                let status = if total_tokens > block_threshold {
                    "CRITICAL — auto-save triggered"
                } else if total_tokens > warn_threshold {
                    "HIGH — consider checkpoint + /clear"
                } else if total_tokens > warn_threshold / 2 {
                    "moderate"
                } else {
                    "low"
                };

                // List recent checkpoint git tags
                let tags = std::process::Command::new("git")
                    .args(["tag", "--list", "checkpoint/*", "--sort=-version:refname"])
                    .current_dir(&self.project_root)
                    .output()
                    .ok()
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .unwrap_or_default();
                let tag_section = if tags.trim().is_empty() {
                    String::new()
                } else {
                    let list: Vec<_> = tags.lines().take(5).collect();
                    format!(
                        "\nCheckpoint history:\n{}",
                        list.iter()
                            .map(|t| format!("  {}", t))
                            .collect::<Vec<_>>()
                            .join("\n")
                    )
                };

                Ok(format!(
                    "Session: {} tokens / {} warn / {} block, {} calls ({}){}\n\
                     Tip: code_checkpoint(action=\"save\") → /clear → code_checkpoint(action=\"restore\")",
                    total_tokens, warn_threshold, block_threshold, call_count, status, tag_section
                ))
            }
            "save" => {
                let log_entries = {
                    self.session_log
                        .lock()
                        .map(|log| log.clone())
                        .unwrap_or_default()
                };

                if log_entries.is_empty() {
                    return Ok("Checkpoint skipped — this session hasn't made any tool \
                         calls yet, so there's nothing to summarize. Make a few \
                         tool calls first, then run code_checkpoint(action=\"save\") \
                         again before /clear."
                        .to_string());
                }

                // Build compact summary
                let mut tool_counts: std::collections::HashMap<String, (usize, usize)> =
                    std::collections::HashMap::new();
                for entry in &log_entries {
                    let counter = tool_counts.entry(entry.tool.clone()).or_insert((0, 0));
                    counter.0 += 1;
                    counter.1 += entry.result_len;
                }

                let mut summary = format!(
                    "[Session Checkpoint] {} calls, {} tokens\n",
                    call_count, total_tokens
                );

                summary.push_str("Tools: ");
                let mut tools: Vec<_> = tool_counts.iter().collect();
                tools.sort_by(|a, b| b.1.0.cmp(&a.1.0));
                for (tool, (count, tokens)) in &tools {
                    summary.push_str(&format!("{}({}x,{}t) ", tool, count, tokens));
                }
                summary.push('\n');

                // Last 10 calls
                summary.push_str("Recent:\n");
                let recent = if log_entries.len() > 10 {
                    &log_entries[log_entries.len() - 10..]
                } else {
                    &log_entries
                };
                for entry in recent {
                    summary.push_str(&format!(
                        "  {} [{}] {}t\n",
                        entry.tool, entry.args_summary, entry.result_len
                    ));
                }

                // Try MemOS first, fall back to local file
                let api_key = self.memos_api_key.as_deref().unwrap_or("");
                let saved_to_memos = if !api_key.is_empty() || self.memos_local {
                    let project_name = self
                        .project_root
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("project");
                    let conv_id = format!("gng-{}", project_name);

                    let mut payload = json!({
                        "user_id": "claude-code",
                        "conversation_id": conv_id,
                        "text": summary,
                        "async_mode": "sync"
                    });
                    if let Some(ref kb_id) = self.get_project_kb_id() {
                        payload
                            .as_object_mut()
                            .unwrap()
                            .insert("allow_knowledgebase_ids".to_string(), json!([kb_id]));
                    }
                    self.memos_post("/add/message", api_key, &payload).is_ok()
                } else {
                    false
                };

                // Always save to local file as backup
                let checkpoint_path = self.project_root.join(".gng").join("checkpoint.json");
                if let Some(parent) = checkpoint_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let checkpoint_data = json!({
                    "summary": summary,
                    "tokens": total_tokens,
                    "calls": call_count,
                    "timestamp": chrono::Utc::now().to_rfc3339(),
                });
                let _ = std::fs::write(
                    &checkpoint_path,
                    serde_json::to_string_pretty(&checkpoint_data).unwrap_or_default(),
                );

                let storage = if saved_to_memos {
                    "memory + local file"
                } else {
                    "local file (.gng/checkpoint.json)"
                };
                Ok(format!(
                    "Checkpoint saved ({}).\n{} calls, {} tokens.\nNow /clear then code_checkpoint(action=\"restore\")",
                    storage, call_count, total_tokens
                ))
            }
            "restore" => {
                // Try MemOS first
                let api_key = self.memos_api_key.as_deref().unwrap_or("");
                if !api_key.is_empty() || self.memos_local {
                    let project_name = self
                        .project_root
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("project");
                    let conv_id = format!("gng-{}", project_name);

                    let payload = json!({
                        "user_id": "claude-code",
                        "conversation_id": conv_id,
                        "text": "Session Checkpoint",
                        "limit": 1,
                        "relativity": 0.5
                    });

                    if let Ok(resp) = self.memos_post("/search/memory", api_key, &payload)
                        && let Some(memories) =
                            resp.pointer("/data/memories").and_then(|v| v.as_array())
                        && let Some(first) = memories.first()
                        && let Some(content) = first.get("content").and_then(|v| v.as_str())
                        && content.contains("Session Checkpoint")
                    {
                        return Ok(format!("Restored (memory):\n\n{}", content));
                    }
                }

                // Fall back to local file
                let checkpoint_path = self.project_root.join(".gng").join("checkpoint.json");
                match std::fs::read_to_string(&checkpoint_path) {
                    Ok(data) => {
                        if let Ok(checkpoint) = serde_json::from_str::<Value>(&data) {
                            let summary = checkpoint
                                .get("summary")
                                .and_then(|v| v.as_str())
                                .unwrap_or("empty");
                            let ts = checkpoint
                                .get("timestamp")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown");
                            Ok(format!("Restored (local, saved {}):\n\n{}", ts, summary))
                        } else {
                            Ok(format!("Restored (raw):\n\n{}", data))
                        }
                    }
                    Err(_) => Ok(
                        "No checkpoint found. Run code_checkpoint(action=\"save\") first."
                            .to_string(),
                    ),
                }
            }
            _ => Err(format!(
                "Unknown action '{}'. Use: save, restore, status",
                action
            )),
        }
    }
}

// =========================================================================
// Graph Memory v0.1 — module-level helpers
// =========================================================================

/// Upsert a memory entry as a graph node and attach ABOUT / MENTIONS_FILE
/// edges for every resolvable mention in its text. Returns the number of
/// edges that were successfully written. All errors are swallowed (graph
/// is an index, not the source of truth — JSONL has the canonical entry).
fn upsert_memory_with_links(
    cozo: &crate::cozo_store::CozoStore,
    entry: &crate::local_memory::LocalMemoryEntry,
) -> usize {
    use crate::local_memory as lm;
    if cozo
        .upsert_memory_node(&entry.id, &entry.text, &entry.project, &entry.created_at)
        .is_err()
    {
        return 0;
    }
    let mut written = 0usize;
    let (symbols, files) = lm::extract_mentions(&entry.text);
    for sym in &symbols {
        if let Ok(Some(target_id)) = cozo.resolve_symbol_to_id(sym)
            && cozo
                .add_memory_edge(&entry.id, &target_id, "ABOUT", sym)
                .is_ok()
        {
            written += 1;
        }
    }
    for file in &files {
        let target = format!("file:{}", file);
        if cozo
            .add_memory_edge(&entry.id, &target, "MENTIONS_FILE", file)
            .is_ok()
        {
            written += 1;
        }
    }
    written
}

/// Walk the JSONL for a project and upsert every entry into the graph. Used
/// once on the first save after the schema lands; subsequent saves bypass
/// this via the .graph_imported marker. Returns the count of entries that
/// were upserted (errors per-entry are swallowed — partial success is fine).
fn promote_jsonl_to_graph(
    cozo: &crate::cozo_store::CozoStore,
    project: &str,
) -> std::result::Result<usize, anyhow::Error> {
    use crate::local_memory as lm;
    let entries = lm::load_all(project)?;
    let mut n = 0usize;
    for entry in &entries {
        upsert_memory_with_links(cozo, entry);
        n += 1;
    }
    Ok(n)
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

    // ── tool_knowledge ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_knowledge_missing_action_errors() {
        let s = make_server();
        let err = s.tool_knowledge(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing action");
    }

    #[tokio::test]
    async fn tool_knowledge_list_returns_ok() {
        let s = make_server();
        let out = s.tool_knowledge(&json!({"action": "list"})).await.unwrap();
        assert!(!out.is_empty());
    }

    // ── tool_memory ───────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_memory_missing_action_errors() {
        let s = make_server();
        let err = s.tool_memory(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing action");
    }

    #[tokio::test]
    async fn tool_memory_status_returns_ok() {
        let s = make_server();
        let out = s.tool_memory(&json!({"action": "status"})).await.unwrap();
        assert!(!out.is_empty());
    }

    // ── tool_config ───────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_config_missing_action_errors() {
        let s = make_server();
        let err = s.tool_config(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing action (read|write|append|sections)");
    }

    #[tokio::test]
    async fn tool_config_read_returns_ok() {
        let s = make_server();
        // No CLAUDE.md in temp dir → returns a friendly "not found" message
        let out = s.tool_config(&json!({"action": "read"})).await.unwrap();
        assert!(!out.is_empty());
    }

    // ── tool_checkpoint ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_checkpoint_missing_action_errors() {
        let s = make_server();
        let err = s.tool_checkpoint(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'action' (save/restore/status)");
    }

    #[tokio::test]
    async fn tool_checkpoint_status_returns_ok() {
        let s = make_server();
        let out = s
            .tool_checkpoint(&json!({"action": "status"}))
            .await
            .unwrap();
        assert!(!out.is_empty());
    }

    // ── smelt_parse_triples ───────────────────────────────────────────────────

    #[tokio::test]
    async fn smelt_parse_triples_valid_json_array() {
        let s = make_server();
        let json = r#"[{"subject":"A","predicate":"calls","object":"B","confidence":0.9}]"#;
        let triples = s.smelt_parse_triples(json).unwrap();
        assert_eq!(triples.len(), 1);
        assert_eq!(triples[0].subject, "A");
        assert_eq!(triples[0].predicate, "calls");
    }

    #[tokio::test]
    async fn smelt_parse_triples_strips_markdown_fences() {
        let s = make_server();
        let json = "```json\n[{\"subject\":\"X\",\"predicate\":\"uses\",\"object\":\"Y\"}]\n```";
        let triples = s.smelt_parse_triples(json).unwrap();
        assert_eq!(triples.len(), 1);
    }

    #[tokio::test]
    async fn smelt_parse_triples_empty_array_returns_none() {
        let s = make_server();
        assert!(s.smelt_parse_triples("[]").is_none());
    }

    #[tokio::test]
    async fn smelt_parse_triples_invalid_json_returns_none() {
        let s = make_server();
        assert!(s.smelt_parse_triples("not json at all").is_none());
    }

    #[tokio::test]
    async fn smelt_parse_triples_no_array_returns_none() {
        let s = make_server();
        assert!(s.smelt_parse_triples(r#"{"key":"value"}"#).is_none());
    }

    #[tokio::test]
    async fn smelt_parse_triples_default_confidence() {
        let s = make_server();
        let json = r#"[{"subject":"A","predicate":"calls","object":"B"}]"#;
        let triples = s.smelt_parse_triples(json).unwrap();
        assert_eq!(triples[0].confidence, 0.7);
    }

    // ── memos_endpoint (cloud mode — default, stable) ─────────────────────────

    #[tokio::test]
    async fn memos_endpoint_cloud_unknown_passthrough() {
        let s = make_server();
        // In cloud mode the endpoint is returned unchanged
        assert_eq!(s.memos_endpoint("/custom/path"), "/custom/path");
    }

    // ── memos_adapt_payload (cloud mode — default, stable) ────────────────────

    #[tokio::test]
    async fn memos_adapt_payload_cloud_preserves_conversation_id() {
        let s = make_server();
        let payload = json!({"conversation_id": "abc", "data": 1});
        let adapted = s.memos_adapt_payload("/add/message", &payload);
        assert_eq!(adapted["conversation_id"], "abc");
    }

    #[tokio::test]
    async fn memos_adapt_payload_cloud_preserves_all_fields() {
        let s = make_server();
        let payload = json!({"x": 1, "y": "hello"});
        let adapted = s.memos_adapt_payload("/search/memory", &payload);
        assert_eq!(adapted["x"], 1);
        assert_eq!(adapted["y"], "hello");
    }

    // ── Graph Memory v0.1 — integration tests for module helpers ──────────────

    use crate::graph::GraphNode;
    use crate::local_memory::LocalMemoryEntry;

    fn fresh_cozo_with_symbol(name: &str, file: &str) -> crate::cozo_store::CozoStore {
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        cozo.bulk_insert_nodes(&[GraphNode {
            id: format!("sym-{}", name),
            name: name.to_string(),
            kind: "STRUCT".into(),
            file_path: file.into(),
            start_line: 1,
            end_line: 10,
            start_col: 0,
            end_col: 0,
            signature: None,
            return_type: None,
            decorators: vec![],
            framework_role: None,
        }])
        .unwrap();
        cozo
    }

    fn make_entry(id: &str, text: &str) -> LocalMemoryEntry {
        LocalMemoryEntry {
            id: id.into(),
            text: text.into(),
            tags: vec![],
            created_at: "2026-05-19T00:00:00Z".into(),
            project: "test-proj".into(),
            embedding: vec![],
            embedding_model: String::new(),
            category: String::new(),
            status: String::new(),
        }
    }

    #[test]
    fn upsert_memory_with_links_creates_about_edge_for_resolved_symbol() {
        let cozo = fresh_cozo_with_symbol("LocalMemoryEntry", "src/local_memory.rs");
        let entry = make_entry(
            "mem-A",
            "notes about `LocalMemoryEntry` and its embedding field",
        );
        let written = super::upsert_memory_with_links(&cozo, &entry);
        assert!(
            written >= 1,
            "expected at least one ABOUT edge, got {}",
            written
        );
        let hits = cozo.query_memories_about("LocalMemoryEntry").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "mem-A");
    }

    #[test]
    fn upsert_memory_with_links_creates_mentions_file_edge() {
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let entry = make_entry(
            "mem-B",
            "see [[src/local_memory.rs]] for the JSONL layout details",
        );
        let written = super::upsert_memory_with_links(&cozo, &entry);
        assert_eq!(written, 1, "expected exactly one MENTIONS_FILE edge");
        let hits = cozo
            .query_memories_mentioning_file("src/local_memory.rs")
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "mem-B");
    }

    #[test]
    fn upsert_memory_with_links_skips_unresolved_symbols() {
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let entry = make_entry("mem-C", "talks about `NoSuchSymbol` only");
        let written = super::upsert_memory_with_links(&cozo, &entry);
        assert_eq!(written, 0, "no symbol exists, expected zero edges");
        // Memory node itself should still be upserted so the graph isn't lossy.
        assert_eq!(cozo.count_memory_nodes().unwrap(), 1);
    }

    #[test]
    fn upsert_memory_with_links_idempotent_across_calls() {
        let cozo = fresh_cozo_with_symbol("Foo", "src/x.rs");
        let entry = make_entry("mem-D", "about `Foo`");
        for _ in 0..3 {
            super::upsert_memory_with_links(&cozo, &entry);
        }
        let hits = cozo.query_memories_about("Foo").unwrap();
        assert_eq!(hits.len(), 1, "three calls must collapse to a single edge");
    }

    /// One-shot probe against the live ~/.gng/memory/_cg-source.jsonl. Gated
    /// on `GNG_E2E_MEMORY=1` so CI / dev-machine runs that don't have the
    /// real store stay green. Prints counts + a sample file-mention query
    /// so a human can eyeball the numbers.
    #[test]
    fn e2e_promote_real_cg_source_jsonl() {
        if std::env::var("GNG_E2E_MEMORY").as_deref() != Ok("1") {
            return;
        }
        let project = "_cg-source";
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let entries =
            crate::local_memory::load_all(project).expect("load_all(_cg-source) must succeed");
        eprintln!(
            "[e2e] loaded {} entries from {}",
            entries.len(),
            crate::local_memory::display_path(project)
        );
        assert!(
            !entries.is_empty(),
            "live JSONL should have at least one entry"
        );

        let mut total_edges = 0usize;
        for entry in &entries {
            total_edges += super::upsert_memory_with_links(&cozo, entry);
        }
        let nodes = cozo.count_memory_nodes().unwrap();
        eprintln!("[e2e] memory nodes upserted: {}", nodes);
        eprintln!("[e2e] total graph edges written: {}", total_edges);
        assert_eq!(
            nodes,
            entries.len(),
            "every JSONL entry must produce a node"
        );

        // The live JSONL references real source files heavily; at least one
        // MENTIONS_FILE edge should land for src/local_memory.rs.
        let hits = cozo
            .query_memories_mentioning_file("src/local_memory.rs")
            .unwrap();
        eprintln!(
            "[e2e] memories mentioning src/local_memory.rs: {}",
            hits.len()
        );
        for (id, txt) in hits.iter().take(3) {
            let prev = if txt.len() > 100 {
                crate::mcp::safe_prefix(txt, 100)
            } else {
                txt.as_str()
            };
            eprintln!("[e2e]   [{}] {}", id, prev);
        }
    }
}
