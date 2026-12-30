//! Ollama embedding provider — batch `/api/embed` with per-prompt
//! `/api/embeddings` fallback for servers older than 0.3.
//!
//! Default model: `nomic-embed-text` (768-dim). Users can override with
//! `GL_OLLAMA_EMBED_MODEL`. Base URL via `OLLAMA_URL`.
//!
//! Uses `ureq` for truly synchronous HTTP — `reqwest::blocking` owns its own
//! tokio runtime and panics when dropped inside an async context.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use super::EmbeddingProvider;

pub struct OllamaProvider {
    base_url: String,
    model: String,
    dim_cache: std::sync::OnceLock<usize>,
}

/// Timeout for a single interactive embed.
///
/// This sits on the path a `code_memory` save takes, so it is a user waiting on
/// a tool call, not a batch job. Sixty seconds meant a slow or model-loading
/// Ollama stalled the call for a minute; the caller degrades to keyword scoring
/// on failure, so failing fast costs a little ranking quality and nothing else.
/// `embed_batch` keeps its long timeout — bulk indexing genuinely takes a while.
/// Note the provider retries four times, so the worst case is roughly 4x this
/// plus backoff: measured 10s/attempt = 42s total, 2s = 10s, so 3s = ~13s.
fn embed_one_timeout() -> std::time::Duration {
    std::time::Duration::from_secs(
        std::env::var("GL_OLLAMA_EMBED_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3),
    )
}

impl OllamaProvider {
    pub fn new(base_url: String, model: String) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            model,
            dim_cache: std::sync::OnceLock::new(),
        }
    }

    fn embed_one(&self, text: &str) -> Result<Vec<f32>> {
        #[derive(Serialize)]
        struct Req<'a> {
            model: &'a str,
            prompt: &'a str,
        }
        #[derive(Deserialize)]
        struct Resp {
            embedding: Vec<f32>,
        }

        let url = format!("{}/api/embeddings", self.base_url);
        let body = ureq::serde_json::to_value(&Req {
            model: &self.model,
            prompt: text,
        })?;

        // Ollama drops idle keep-alive connections, so ureq's pooled socket can
        // come back "connection reset". Retry a few times with small backoff —
        // also smooths over the model's cold-load on the first request.
        let mut last_err = None;
        for attempt in 0u64..4 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(300 * attempt));
            }
            // Fresh, non-pooling agent each attempt: Ollama drops idle keep-alive
            // sockets, and reusing a pooled-but-dead one yields "connection reset"
            // on every retry. A new connection per attempt avoids that.
            let agent = ureq::AgentBuilder::new()
                .max_idle_connections(0)
                .max_idle_connections_per_host(0)
                .timeout(embed_one_timeout())
                // A peer that accepts and never answers is not bounded by
                // `timeout` alone — measured: it hung until the peer died. The
                // socket-level read/write deadlines are what actually cut it off.
                .timeout_connect(embed_one_timeout())
                .timeout_read(embed_one_timeout())
                .timeout_write(embed_one_timeout())
                .build();
            match agent.post(&url).send_json(body.clone()) {
                Ok(resp) => {
                    let parsed: Resp = resp
                        .into_json()
                        .map_err(|e| anyhow!("ollama json: {}", e))?;
                    if parsed.embedding.is_empty() {
                        return Err(anyhow!("ollama returned empty embedding"));
                    }
                    let _ = self.dim_cache.set(parsed.embedding.len());
                    return Ok(parsed.embedding);
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(anyhow!(
            "ollama request failed after retries ({}): {}",
            url,
            last_err.unwrap()
        ))
    }
}

impl OllamaProvider {
    /// Batch endpoint (`/api/embed`, Ollama >= 0.3): one HTTP round-trip for
    /// the whole chunk instead of one per symbol — on a loaded box this is
    /// the difference between hours and minutes for a full index pass.
    /// Returns None when the server predates the endpoint (404) so embed()
    /// can fall back to per-prompt calls.
    fn embed_batch(&self, texts: &[&str]) -> Option<Result<Vec<Vec<f32>>>> {
        #[derive(Serialize)]
        struct Req<'a> {
            model: &'a str,
            input: &'a [&'a str],
            keep_alive: &'a str,
        }
        #[derive(Deserialize)]
        struct Resp {
            embeddings: Vec<Vec<f32>>,
        }
        let url = format!("{}/api/embed", self.base_url);
        let body = match ureq::serde_json::to_value(&Req {
            model: &self.model,
            input: texts,
            // Keep the model resident across the pass — default 5m unloads
            // mid-index and every later batch pays the cold-load again.
            keep_alive: "30m",
        }) {
            Ok(b) => b,
            Err(e) => return Some(Err(anyhow!("ollama serialize: {e}"))),
        };
        let mut last_err = None;
        for attempt in 0u64..4 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(300 * attempt));
            }
            let agent = ureq::AgentBuilder::new()
                .max_idle_connections(0)
                .max_idle_connections_per_host(0)
                .timeout(std::time::Duration::from_secs(300))
                // Bulk work may legitimately take minutes, but a peer that accepts
                // and never answers must still be cut off rather than held forever.
                .timeout_connect(std::time::Duration::from_secs(10))
                .timeout_read(std::time::Duration::from_secs(300))
                .timeout_write(std::time::Duration::from_secs(30))
                .build();
            match agent.post(&url).send_json(body.clone()) {
                Ok(resp) => {
                    let parsed: Resp = match resp.into_json() {
                        Ok(p) => p,
                        Err(e) => return Some(Err(anyhow!("ollama json: {e}"))),
                    };
                    if parsed.embeddings.len() != texts.len() {
                        return Some(Err(anyhow!(
                            "ollama returned {} embeddings for {} inputs",
                            parsed.embeddings.len(),
                            texts.len()
                        )));
                    }
                    if let Some(first) = parsed.embeddings.first() {
                        let _ = self.dim_cache.set(first.len());
                    }
                    return Some(Ok(parsed.embeddings));
                }
                Err(ureq::Error::Status(404, _)) => return None, // old server — fall back
                Err(e) => last_err = Some(e),
            }
        }
        Some(Err(anyhow!(
            "ollama batch request failed after retries ({}): {}",
            url,
            last_err.unwrap()
        )))
    }
}

impl EmbeddingProvider for OllamaProvider {
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        // A single text is the interactive path — someone waiting on a tool
        // call. Send it to the single endpoint, whose deadline is sized for
        // that, rather than the batch endpoint, whose deadline is sized for
        // bulk indexing and previously made one save hang for minutes.
        if texts.len() == 1 {
            return Ok(vec![self.embed_one(texts[0])?]);
        }
        if let Some(batch) = self.embed_batch(texts) {
            return batch;
        }
        // Server predates /api/embed — one call per prompt.
        let mut out = Vec::with_capacity(texts.len());
        for t in texts {
            out.push(self.embed_one(t)?);
        }
        Ok(out)
    }

    fn dim(&self) -> usize {
        if let Some(&d) = self.dim_cache.get() {
            return d;
        }
        match self.model.as_str() {
            "nomic-embed-text" => 768,
            "mxbai-embed-large" => 1024,
            "all-minilm" => 384,
            _ => 768,
        }
    }

    fn model_id(&self) -> &str {
        &self.model
    }
}
