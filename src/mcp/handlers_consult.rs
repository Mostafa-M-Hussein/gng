use super::*;
use serde_json::Value;

impl McpServer {
    pub(super) async fn tool_ask_agent(&self, arguments: &Value) -> Result<String, String> {
        let question = arguments
            .get("question")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing question — what should the other agent be asked?")?;

        let mode = match arguments.get("mode").and_then(|v| v.as_str()) {
            Some("review") => "review",
            _ => "ask",
        };
        let backend = arguments
            .get("backend")
            .and_then(|v| v.as_str())
            .unwrap_or(crate::consult::BACKEND_CODEX);

        let job_id = crate::consult::start(self.project_root(), backend, mode, question)?;
        Ok(serde_json::json!({
            "schema_version": 1,
            "ok": true,
            "job_id": job_id,
            "backend": backend,
            "mode": mode,
            "hint": "Poll ask_agent_result(job_id) — a real review can take minutes."
        })
        .to_string())
    }

    pub(super) async fn tool_ask_agent_result(&self, arguments: &Value) -> Result<String, String> {
        let job_id = arguments
            .get("job_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing job_id — the value ask_agent returned")?;

        let (state, elapsed_s) = crate::consult::result(self.project_root(), job_id)?;

        // The MCP response budget is 32K; a long review can exceed it.
        const MAX_ANSWER: usize = 24_000;
        let body = match state {
            crate::consult::ConsultState::Running => serde_json::json!({
                "state": "running", "elapsed_s": elapsed_s,
                "hint": "Not an error. Call again in a few seconds."
            }),
            crate::consult::ConsultState::Done { answer } => {
                let (text, truncated) = crate::consult::truncate_answer(answer, MAX_ANSWER);
                serde_json::json!({
                    "state": "done", "answer": text,
                    "truncated": truncated, "elapsed_s": elapsed_s
                })
            }
            crate::consult::ConsultState::Failed { error } => serde_json::json!({
                "state": "failed", "error": error, "elapsed_s": elapsed_s,
                "hint": "If this mentions auth, run `codex login`."
            }),
        };
        Ok(serde_json::json!({
            "schema_version": 1, "ok": true, "result": body
        })
        .to_string())
    }
}
