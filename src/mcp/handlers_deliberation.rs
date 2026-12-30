use super::*;
use serde_json::Value;

impl McpServer {
    pub(super) fn deliberation_session_path(&self, sid: &str) -> PathBuf {
        self.project_root
            .join(".gng")
            .join("deliberation")
            .join(format!("{}.json", sid))
    }

    /// Best-effort cleanup: remove deliberation snapshot files older than 7 days.
    /// These are unbounded otherwise — projects accumulate hundreds over time.
    pub(super) fn prune_stale_deliberation_files(&self) {
        let dir = self.project_root.join(".gng").join("deliberation");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        let cutoff = std::time::SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(7 * 24 * 60 * 60));
        let Some(cutoff) = cutoff else { return };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if modified < cutoff {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    pub(super) fn persist_deliberation_session(&self, sid: &str) {
        let snapshot = match self.deliberation.lock() {
            Ok(r) => r.snapshot_session(sid),
            Err(_) => return,
        };
        let Some(session) = snapshot else { return };
        let path = self.deliberation_session_path(sid);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(body) = serde_json::to_vec_pretty(&session) {
            let _ = std::fs::write(&path, body);
        }
    }

    /// Load a session from disk if not already in memory. Returns true if
    /// it was loaded (or already present). Used as a "lazy resume" before
    /// any deliberation_status / opinion / result lookup.

    pub(super) fn ensure_deliberation_loaded(&self, sid: &str) -> bool {
        if let Ok(router) = self.deliberation.lock()
            && router.get_session(sid).is_some()
        {
            return true;
        }
        let path = self.deliberation_session_path(sid);
        let Ok(bytes) = std::fs::read(&path) else {
            return false;
        };
        let Ok(session) =
            serde_json::from_slice::<crate::agent::deliberation::DeliberationSession>(&bytes)
        else {
            return false;
        };
        if let Ok(mut router) = self.deliberation.lock() {
            router.restore_session(session);
            return true;
        }
        false
    }

    pub(super) async fn tool_deliberation_start(&self, args: &Value) -> Result<String, String> {
        let task_name = args
            .get("task")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'task' parameter")?;

        let description = args
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or(task_name);

        // Create a deliberation task
        let task = Task::new(task_name, description).with_type(TaskType::Deliberation);

        // Start the session
        let mut router = self.deliberation.lock().map_err(|e| e.to_string())?;
        let session_id = router
            .start_session(&task)
            .map_err(|e| format!("Failed to start deliberation: {}", e))?;
        drop(router);
        self.persist_deliberation_session(&session_id);
        let router = self.deliberation.lock().map_err(|e| e.to_string())?;

        // Get session details
        let session = router
            .get_session(&session_id)
            .ok_or("Session not found after creation")?;

        // Format expert list
        let experts: Vec<String> = session
            .experts
            .iter()
            .map(|(e, score)| format!("{} ({:.0}%)", expert_to_string(*e), score * 100.0))
            .collect();

        let expert_names: Vec<String> = session
            .experts
            .iter()
            .map(|(e, _)| expert_to_string(*e).to_string())
            .collect();
        crate::notifications::info(format!(
            "▶ Deliberation started — {} experts to consult: {}",
            expert_names.len(),
            expert_names.join(", ")
        ));

        // Format domains detected
        let domains: Vec<String> = session
            .domains
            .iter()
            .map(|d| format!("{} ({:.0}%)", d.name, d.confidence * 100.0))
            .collect();

        Ok(format!(
            "Deliberation session started.\n\n\
            Session ID: {}\n\n\
            Detected domains:\n  {}\n\n\
            Required experts (submit opinions in this order):\n  {}\n\n\
            Next step: Call deliberation_opinion for each expert listed above.\n\
            You should role-play as each expert, considering the task from their perspective.",
            session_id,
            domains.join("\n  "),
            experts.join("\n  ")
        ))
    }

    pub(super) async fn tool_deliberation_opinion(&self, args: &Value) -> Result<String, String> {
        let session_id = args
            .get("session_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'session_id' parameter")?;

        let expert_str = args
            .get("expert")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'expert' parameter")?;

        let understanding = args
            .get("understanding")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'understanding' parameter")?;

        let approach = args
            .get("approach")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'approach' parameter")?;

        let confidence = args
            .get("confidence")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.8) as f32;

        let concerns: Vec<String> = args
            .get("concerns")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        // Parse expert type
        let expert = string_to_expert(expert_str)
            .ok_or_else(|| format!("Unknown expert type: {}. Valid types: architect, security, database, api, performance, testing, devops, uiux, code_review, documentation, critic, synthesizer", expert_str))?;

        // Build opinion
        let mut opinion = ExpertOpinion::new(expert)
            .with_understanding(understanding)
            .with_approach(approach)
            .with_confidence(confidence);

        for concern in concerns {
            opinion = opinion.with_concern(concern);
        }

        // Lazy-load from .gng/deliberation if a previous server process
        // started this session and we (a fresh process) haven't seen it yet.
        self.ensure_deliberation_loaded(session_id);

        // Submit opinion
        let mut router = self.deliberation.lock().map_err(|e| e.to_string())?;
        let status = router
            .submit_opinion(session_id, opinion)
            .map_err(|e| format!("Failed to submit opinion: {}", e))?;

        // Get pending experts and total count for progress notification
        let pending = router.get_pending_experts(session_id);
        let total_experts = router
            .get_session(session_id)
            .map(|s| s.experts.len())
            .unwrap_or(0);
        let submitted = total_experts.saturating_sub(pending.len());
        drop(router);

        crate::notifications::progress(
            &format!("Deliberation [{}]", expert_str),
            submitted,
            total_experts,
            &format!("confidence {:.0}%", confidence * 100.0),
        );
        if pending.is_empty() {
            crate::notifications::info(
                "▶ All experts submitted — call deliberation_result to synthesize",
            );
        }

        self.persist_deliberation_session(session_id);
        let router = self.deliberation.lock().map_err(|e| e.to_string())?;
        let _ = &router; // keep var alive for lints; subsequent code doesn't read it

        let status_str = match status {
            ConsensusStatus::InProgress => "in_progress",
            ConsensusStatus::Reached => "consensus_reached",
            ConsensusStatus::Disagreement => "disagreement",
            ConsensusStatus::Deadlock => "deadlock",
            ConsensusStatus::Timeout => "timeout",
        };

        if status == ConsensusStatus::Reached {
            Ok("Opinion submitted.\n\n\
                Status: ✓ CONSENSUS REACHED\n\n\
                All experts have agreed. Call deliberation_result to get the synthesized output."
                .to_string())
        } else if pending.is_empty() {
            Ok(format!(
                "Opinion submitted.\n\n\
                Status: {}\n\n\
                All experts have submitted. Check deliberation_status or deliberation_result.",
                status_str
            ))
        } else {
            let pending_str: Vec<String> = pending
                .iter()
                .map(|e| expert_to_string(*e).to_string())
                .collect();

            Ok(format!(
                "Opinion submitted.\n\n\
                Status: {}\n\
                Pending experts: {}\n\n\
                Next: Submit opinion for '{}'",
                status_str,
                pending_str.join(", "),
                pending_str.first().unwrap_or(&"none".to_string())
            ))
        }
    }

    pub(super) async fn tool_deliberation_status(&self, args: &Value) -> Result<String, String> {
        let session_id = args
            .get("session_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'session_id' parameter")?;

        self.ensure_deliberation_loaded(session_id);
        let router = self.deliberation.lock().map_err(|e| e.to_string())?;

        let session = router.get_session(session_id).ok_or("Session not found")?;

        let pending = router.get_pending_experts(session_id);

        let state_str = format!("{:?}", session.state);
        let expert_count = session.experts.len();
        let submitted = expert_count - pending.len();

        let pending_str: Vec<String> = pending
            .iter()
            .map(|e| expert_to_string(*e).to_string())
            .collect();

        let mut output = format!(
            "Session: {}\n\
            State: {}\n\
            Round: {}/{}\n\
            Experts: {}/{} submitted\n\
            Confidence: {:.0}%\n",
            session_id,
            state_str,
            session.consensus.current_round,
            session.consensus.max_rounds,
            submitted,
            expert_count,
            session.consensus.overall_confidence * 100.0
        );

        if !pending.is_empty() {
            output.push_str(&format!(
                "\nPending experts:\n  {}",
                pending_str.join("\n  ")
            ));
        }

        if let Some(result) = &session.result {
            output.push_str(&format!(
                "\n\nSynthesis available:\n  {} approaches, {} concerns",
                result.approaches.len(),
                result.concerns.len()
            ));
        }

        Ok(output)
    }

    pub(super) async fn tool_deliberation_result(&self, args: &Value) -> Result<String, String> {
        let session_id = args
            .get("session_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'session_id' parameter")?;

        crate::notifications::info("▶ Synthesizing deliberation — computing consensus...");

        self.ensure_deliberation_loaded(session_id);
        let router = self.deliberation.lock().map_err(|e| e.to_string())?;

        let session = router.get_session(session_id).ok_or("Session not found")?;

        let result = session
            .result
            .as_ref()
            .ok_or("No result available yet. Ensure all experts have submitted opinions.")?;

        let status_label = if result.confidence >= 0.8 {
            "consensus"
        } else if result.confidence >= 0.6 {
            "partial agreement"
        } else {
            "low confidence"
        };
        crate::notifications::info(format!(
            "▶ Deliberation complete — consensus: {} ({:.0}%)",
            status_label,
            result.confidence * 100.0
        ));

        let mut output = format!(
            "=== DELIBERATION RESULT ===\n\n\
            Confidence: {:.0}%\n\
            Experts consulted: {}\n\
            Rounds: {}\n\n\
            --- Understanding ---\n{}\n\n\
            --- Approaches ---\n",
            result.confidence * 100.0,
            result.expert_count,
            result.rounds,
            result.understanding
        );

        for (i, approach) in result.approaches.iter().enumerate() {
            output.push_str(&format!("{}. {}\n", i + 1, approach));
        }

        if !result.concerns.is_empty() {
            output.push_str("\n--- Concerns ---\n");
            for concern in &result.concerns {
                output.push_str(&format!("• {}\n", concern));
            }
        }

        if !result.unresolved_questions.is_empty() {
            output.push_str("\n--- Unresolved Questions ---\n");
            for question in &result.unresolved_questions {
                output.push_str(&format!("? {}\n", question));
            }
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

    // ── ensure_deliberation_loaded ────────────────────────────────────────────

    #[tokio::test]
    async fn ensure_deliberation_loaded_returns_false_for_unknown_session() {
        let s = make_server();
        assert!(!s.ensure_deliberation_loaded("zzz_no_such_session"));
    }

    // ── tool_deliberation_start ───────────────────────────────────────────────

    #[tokio::test]
    async fn tool_deliberation_start_missing_task_errors() {
        let s = make_server();
        let err = s.tool_deliberation_start(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'task' parameter");
    }

    #[tokio::test]
    async fn tool_deliberation_start_valid_task_returns_session_id() {
        let s = make_server();
        let out = s
            .tool_deliberation_start(&json!({"task": "implement auth flow"}))
            .await
            .unwrap();
        assert!(out.contains("Session ID:"), "{}", out);
        assert!(out.contains("Deliberation session started"), "{}", out);
    }

    #[tokio::test]
    async fn tool_deliberation_start_description_optional() {
        let s = make_server();
        let out = s
            .tool_deliberation_start(&json!({
                "task": "add caching",
                "description": "add Redis caching to the API layer"
            }))
            .await
            .unwrap();
        assert!(out.contains("Session ID:"), "{}", out);
    }

    // ── tool_deliberation_opinion ─────────────────────────────────────────────

    #[tokio::test]
    async fn tool_deliberation_opinion_missing_session_id_errors() {
        let s = make_server();
        let err = s
            .tool_deliberation_opinion(&json!({
                "expert": "architect",
                "understanding": "x",
                "approach": "y"
            }))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'session_id' parameter");
    }

    #[tokio::test]
    async fn tool_deliberation_opinion_missing_expert_errors() {
        let s = make_server();
        let err = s
            .tool_deliberation_opinion(&json!({
                "session_id": "sid123",
                "understanding": "x",
                "approach": "y"
            }))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'expert' parameter");
    }

    #[tokio::test]
    async fn tool_deliberation_opinion_missing_understanding_errors() {
        let s = make_server();
        let err = s
            .tool_deliberation_opinion(&json!({
                "session_id": "sid123",
                "expert": "architect",
                "approach": "y"
            }))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'understanding' parameter");
    }

    #[tokio::test]
    async fn tool_deliberation_opinion_missing_approach_errors() {
        let s = make_server();
        let err = s
            .tool_deliberation_opinion(&json!({
                "session_id": "sid123",
                "expert": "architect",
                "understanding": "x"
            }))
            .await
            .unwrap_err();
        assert_eq!(err, "Missing 'approach' parameter");
    }

    #[tokio::test]
    async fn tool_deliberation_opinion_unknown_expert_errors() {
        let s = make_server();
        let err = s
            .tool_deliberation_opinion(&json!({
                "session_id": "sid123",
                "expert": "wizard",
                "understanding": "x",
                "approach": "y"
            }))
            .await
            .unwrap_err();
        assert!(err.contains("Unknown expert type"), "{}", err);
        assert!(err.contains("wizard"), "{}", err);
    }

    #[tokio::test]
    async fn tool_deliberation_opinion_unknown_session_errors() {
        let s = make_server();
        let err = s
            .tool_deliberation_opinion(&json!({
                "session_id": "zzz_no_such_session",
                "expert": "architect",
                "understanding": "needs auth",
                "approach": "use JWT"
            }))
            .await
            .unwrap_err();
        assert!(err.contains("Failed to submit opinion"), "{}", err);
    }

    #[tokio::test]
    async fn tool_deliberation_opinion_valid_session_returns_ok() {
        let s = make_server();
        // Start a session first, then submit an opinion for the first required expert.
        let start_out = s
            .tool_deliberation_start(&json!({"task": "add auth"}))
            .await
            .unwrap();
        // Extract session_id from "Session ID: <id>"
        let sid = start_out
            .lines()
            .find(|l| l.starts_with("Session ID:"))
            .and_then(|l| l.split(':').nth(1))
            .map(str::trim)
            .expect("session_id in output")
            .to_string();

        // Extract first required expert from "Required experts (submit opinions in this order):"
        // Lines look like "  architect (80%)"
        let first_expert = start_out
            .lines()
            .skip_while(|l| !l.contains("Required experts"))
            .nth(1)
            .and_then(|l| l.split_whitespace().next())
            .expect("at least one required expert");

        let out = s
            .tool_deliberation_opinion(&json!({
                "session_id": sid,
                "expert": first_expert,
                "understanding": "Need to add JWT authentication",
                "approach": "Use existing auth middleware",
                "confidence": 0.85
            }))
            .await
            .unwrap();
        assert!(out.contains("Opinion submitted"), "{}", out);
    }

    // ── tool_deliberation_status ──────────────────────────────────────────────

    #[tokio::test]
    async fn tool_deliberation_status_missing_session_id_errors() {
        let s = make_server();
        let err = s.tool_deliberation_status(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'session_id' parameter");
    }

    #[tokio::test]
    async fn tool_deliberation_status_unknown_session_errors() {
        let s = make_server();
        let err = s
            .tool_deliberation_status(&json!({"session_id": "zzz_no_such"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Session not found");
    }

    #[tokio::test]
    async fn tool_deliberation_status_active_session_returns_ok() {
        let s = make_server();
        let start_out = s
            .tool_deliberation_start(&json!({"task": "check status"}))
            .await
            .unwrap();
        let sid = start_out
            .lines()
            .find(|l| l.starts_with("Session ID:"))
            .and_then(|l| l.split(':').nth(1))
            .map(str::trim)
            .expect("session_id in output");

        let out = s
            .tool_deliberation_status(&json!({"session_id": sid}))
            .await
            .unwrap();
        assert!(out.contains("Session:"), "{}", out);
        assert!(out.contains("Experts:"), "{}", out);
    }

    // ── tool_deliberation_result ──────────────────────────────────────────────

    #[tokio::test]
    async fn tool_deliberation_result_missing_session_id_errors() {
        let s = make_server();
        let err = s.tool_deliberation_result(&json!({})).await.unwrap_err();
        assert_eq!(err, "Missing 'session_id' parameter");
    }

    #[tokio::test]
    async fn tool_deliberation_result_unknown_session_errors() {
        let s = make_server();
        let err = s
            .tool_deliberation_result(&json!({"session_id": "zzz_no_such"}))
            .await
            .unwrap_err();
        assert_eq!(err, "Session not found");
    }

    #[tokio::test]
    async fn tool_deliberation_result_no_opinions_yet_errors() {
        let s = make_server();
        let start_out = s
            .tool_deliberation_start(&json!({"task": "check result"}))
            .await
            .unwrap();
        let sid = start_out
            .lines()
            .find(|l| l.starts_with("Session ID:"))
            .and_then(|l| l.split(':').nth(1))
            .map(str::trim)
            .expect("session_id in output");

        let err = s
            .tool_deliberation_result(&json!({"session_id": sid}))
            .await
            .unwrap_err();
        assert!(err.contains("No result available yet"), "{}", err);
    }
}
