//! Embedding providers + fingerprinting for semantic code search.
//!
//! A provider takes batches of text and returns fixed-dim float vectors.
//! Three providers are available:
//! - `ollama`  — HTTP to local Ollama (default when `GL_EMBED_PROVIDER=ollama`)
//! - `openai`  — cloud API (`GL_EMBED_PROVIDER=openai`, requires `OPENAI_API_KEY`)
//!
//! The factory picks a provider from env vars and returns an `Arc<dyn EmbeddingProvider>`.

pub mod fingerprint;
pub mod local;
pub mod ollama;
pub mod openai;

use anyhow::{Result, anyhow};
use std::sync::Arc;

/// A thing that can turn text into vectors. Must be Send+Sync so it can sit
/// in an Arc and be shared across the graph builder + MCP handlers.
pub trait EmbeddingProvider: Send + Sync {
    /// Embed a batch of texts. Returns one vector per input, all of dimension `self.dim()`.
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>>;

    /// Dimensionality of the output vectors.
    #[allow(dead_code)] // Trait contract; used by test mock in synthesize.rs.
    fn dim(&self) -> usize;

    /// Stable identifier for this model (used to tag stored vectors so we can
    /// detect model changes and re-embed).
    fn model_id(&self) -> &str;
}

/// Factory — picks a provider.
///
/// - `GL_EMBED_PROVIDER=ollama`  → Ollama
/// - `GL_EMBED_PROVIDER=openai`  → OpenAI (requires OPENAI_API_KEY)
/// - `GL_EMBED_PROVIDER=local`   → in-process Model2Vec (no server needed)
/// - unset → auto: Ollama when reachable, else local — and the auto choice is
///   STICKY (persisted to ~/.gng/embed_provider) so the embed-time and
///   query-time providers can never diverge. Search filters stored vectors by
///   model, so a provider flap between index and query would silently return
///   zero results; stickiness makes the resolution deterministic.
pub fn create_provider() -> Result<Arc<dyn EmbeddingProvider>> {
    let env_choice = std::env::var("GL_EMBED_PROVIDER")
        .ok()
        .map(|v| v.to_lowercase());
    let choice = match env_choice {
        Some(c) => c,
        None => sticky_choice().unwrap_or_else(|| "auto".to_string()),
    };

    match choice.as_str() {
        "ollama" => Ok(ollama_provider()),
        "openai" => {
            let key = std::env::var("OPENAI_API_KEY")
                .map_err(|_| anyhow!("GL_EMBED_PROVIDER=openai but OPENAI_API_KEY not set"))?;
            let model = std::env::var("GL_OPENAI_EMBED_MODEL")
                .unwrap_or_else(|_| "text-embedding-3-small".to_string());
            Ok(Arc::new(openai::OpenAiProvider::new(key, model)))
        }
        "local" => Ok(Arc::new(local::LocalProvider::new()?)),
        "auto" => {
            if ollama_reachable() {
                set_sticky_choice("ollama");
                return Ok(ollama_provider());
            }
            match local::LocalProvider::new() {
                Ok(p) => {
                    eprintln!(
                        "Ollama unreachable — using in-process embeddings ({}). \
                         Set GL_EMBED_PROVIDER=ollama to insist on Ollama.",
                        p.model_id()
                    );
                    set_sticky_choice("local");
                    Ok(Arc::new(p))
                }
                // Local unavailable too (first download needs network):
                // return the ollama provider so the caller surfaces the
                // existing actionable connection error.
                Err(_) => Ok(ollama_provider()),
            }
        }
        "none" | "disabled" | "off" => Err(anyhow!(
            "embeddings disabled (GL_EMBED_PROVIDER=none) — semantic search and memory recall unavailable"
        )),
        other => Err(anyhow!(
            "unknown GL_EMBED_PROVIDER: {} (expected ollama|openai|local|none)",
            other
        )),
    }
}

fn ollama_provider() -> Arc<dyn EmbeddingProvider> {
    let base = std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://127.0.0.1:11434".to_string());
    let model =
        std::env::var("GL_OLLAMA_EMBED_MODEL").unwrap_or_else(|_| "nomic-embed-text".to_string());
    Arc::new(ollama::OllamaProvider::new(base, model))
}

/// Quick reachability probe — 2s budget so auto-resolution never hangs.
fn ollama_reachable() -> bool {
    let base = std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://127.0.0.1:11434".to_string());
    ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .get(&format!("{}/api/tags", base.trim_end_matches('/')))
        .call()
        .is_ok()
}

fn sticky_path() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|h| h.join(".gng").join("embed_provider"))
}

fn sticky_choice() -> Option<String> {
    let p = sticky_path()?;
    let v = std::fs::read_to_string(p).ok()?;
    let v = v.trim().to_lowercase();
    matches!(v.as_str(), "ollama" | "local" | "openai").then_some(v)
}

fn set_sticky_choice(choice: &str) {
    if let Some(p) = sticky_path() {
        if std::fs::read_to_string(&p).is_ok_and(|v| v.trim() == choice) {
            return;
        }
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(p, choice);
    }
}

/// Build or refresh embeddings for every symbol in a store.
///
/// Pure function — no MCP, no CLI. Shared by `code_embed_index` (manual trigger)
/// and the `gng watch` auto-indexer. Returns a short summary string.
///
/// - `force`: re-embed every symbol even if its blake3 hash is unchanged
/// - `batch_size`: symbols per provider call (default 32 recommended)
pub async fn index_all_symbols(
    store: &crate::backend::Store,
    provider: Arc<dyn EmbeddingProvider>,
    force: bool,
    batch_size: usize,
) -> anyhow::Result<IndexReport> {
    index_symbols_budgeted(store, provider, force, batch_size, None).await
}

/// Budgeted variant: embed at most `budget` symbols this pass and report how
/// many are still pending. The watcher's background queue calls this in small
/// ticks so a cold start converges quietly instead of demanding one monolithic
/// hours-long pass up front.
/// Emit one progress tick to both channels.
///
/// stderr is for the CLI. The protocol notification is what an MCP caller needs:
/// only that resets the client's idle watchdog, and when it fires the client
/// aborts the call — which tears down the whole stdio server, taking every other
/// tool with it.
fn report_progress(
    done: usize,
    total: usize,
    embedded: usize,
    skipped: usize,
    failed: usize,
    started: &std::time::Instant,
) {
    let line = format!(
        "Embedding {done}/{total} symbols — {embedded} embedded, {skipped} skipped, \
         {failed} failed, {}s elapsed",
        started.elapsed().as_secs(),
    );
    eprintln!("{line}");
    crate::progress::report(done as u64, Some(total as u64), line);
}

pub async fn index_symbols_budgeted(
    store: &crate::backend::Store,
    provider: Arc<dyn EmbeddingProvider>,
    force: bool,
    batch_size: usize,
    budget: Option<usize>,
) -> anyhow::Result<IndexReport> {
    use crate::embeddings::fingerprint::{self, SymbolInput};

    let model_id = provider.model_id().to_string();
    if force {
        store.wipe_embeddings().await?;
    }

    let symbols = store.query_symbols_for_embedding().await?;
    if symbols.is_empty() {
        return Ok(IndexReport {
            model: model_id,
            embedded: 0,
            skipped: 0,
            failed: 0,
            remaining: 0,
            provider_error: None,
        });
    }

    // One up-front count. On a cold index every symbol must be embedded anyway,
    // so the per-symbol hash lookup below is pure overhead — N queries that all
    // miss. Only pay for it once there is something to skip.
    let already = store.embedding_count(&model_id).await.unwrap_or(0);
    let check_hashes = !force && already > 0;

    let total = symbols.len();
    let mut embedded = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut remaining = 0usize;
    let mut provider_error: Option<String> = None;
    let mut budget_left = budget;

    let slow_batch_limit = std::env::var("GL_EMBED_SLOW_BATCH_S")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(15);

    // This pass runs for many minutes on a large graph. A silent run gets killed
    // by every watchdog in the stack (background-task caps, MCP idle abort) with
    // nothing left to diagnose, so report cadence on stderr — stdout is the
    // JSON-RPC channel when running under `gng mcp`.
    let started = std::time::Instant::now();
    let mut done = 0usize;

    // Streamed, not staged. Building every fingerprint first meant a killed run
    // lost *all* of its work and the next run redid the entire scan from zero —
    // so on a large graph it could never converge. Fingerprint a chunk, embed it,
    // persist it, move on: progress is durable across a kill.
    for chunk in symbols.chunks(batch_size) {
        if budget_left == Some(0) {
            remaining += total.saturating_sub(done);
            break;
        }

        let mut to_embed: Vec<(String, String, String)> = Vec::new();
        for (id, name, kind, file, sig) in chunk {
            let callers = store.get_callers(name).await.unwrap_or_default();
            let callees = store.get_callees(name).await.unwrap_or_default();
            let callers_ref: Vec<&str> = callers.iter().map(|s| s.as_str()).collect();
            let callees_ref: Vec<&str> = callees.iter().map(|s| s.as_str()).collect();

            let fp = fingerprint::compose(&SymbolInput {
                kind,
                name,
                signature: if sig.is_empty() { None } else { Some(sig) },
                docstring: None,
                calls: &callees_ref,
                callers: &callers_ref,
                file: Some(file),
            });
            let hash = fingerprint::hash(&fp);

            // Model-aware: a provider/model switch must re-embed — search filters
            // rows by model, so a stale skip leaves it permanently empty.
            if check_hashes
                && let Ok(Some(stored)) = store.get_embedding_hash(id, &model_id).await
                && stored == hash
            {
                skipped += 1;
                continue;
            }
            to_embed.push((id.clone(), fp, hash));
        }

        if let Some(b) = budget_left.as_mut() {
            if to_embed.len() > *b {
                remaining += to_embed.len() - *b;
                to_embed.truncate(*b);
            }
            *b -= to_embed.len();
        }

        if !to_embed.is_empty() {
            let owned_texts: Vec<String> = to_embed.iter().map(|(_, fp, _)| fp.clone()).collect();
            let prov = Arc::clone(&provider);
            let batch_started = std::time::Instant::now();
            let embed_result = tokio::task::spawn_blocking(move || {
                crate::watcher::lower_thread_priority();
                let refs: Vec<&str> = owned_texts.iter().map(|s| s.as_str()).collect();
                prov.embed(&refs)
            })
            .await
            .map_err(|e| anyhow::anyhow!("embed task panicked: {e}"))
            .and_then(|r| r);

            match embed_result {
                Ok(vectors) => {
                    for ((id, _, hash), vec) in to_embed.iter().zip(vectors.iter()) {
                        match store.upsert_embedding(id, &model_id, vec, hash).await {
                            Ok(()) => embedded += 1,
                            Err(_) => failed += 1,
                        }
                    }
                }
                Err(e) => {
                    // Distinguish "provider is down" from "a few symbols failed".
                    failed += to_embed.len();
                    if provider_error.is_none() {
                        provider_error = Some(e.to_string());
                    }
                }
            }

            if slow_batch_limit > 0 && batch_started.elapsed().as_secs() > slow_batch_limit {
                eprintln!(
                    "Embed batch took {}s (> {slow_batch_limit}s limit) — provider too slow, \
                     deferring the rest. {embedded} embedded so far (persisted); re-run \
                     code_embed_index when the provider is warm, or raise GL_EMBED_SLOW_BATCH_S.",
                    batch_started.elapsed().as_secs(),
                );
                done += chunk.len();
                remaining += total.saturating_sub(done);
                // Report before bailing. The chunk we just finished is real work
                // and the caller should see it — leaving on the deferral path
                // silently is how a run that did something looks like one that
                // did nothing.
                report_progress(done, total, embedded, skipped, failed, &started);
                break;
            }
        }

        done += chunk.len();
        report_progress(done, total, embedded, skipped, failed, &started);
    }

    Ok(IndexReport {
        model: model_id,
        embedded,
        skipped,
        failed,
        remaining,
        provider_error,
    })
}

/// Summary of an embedding run.
#[derive(Debug, Clone)]
pub struct IndexReport {
    pub model: String,
    pub embedded: usize,
    pub skipped: usize,
    pub failed: usize,
    /// Symbols still pending after a budgeted pass (0 when converged).
    pub remaining: usize,
    /// First error returned by the embedding provider itself (unreachable,
    /// model missing, auth). `None` when every provider call succeeded.
    pub provider_error: Option<String>,
}

impl IndexReport {
    /// The provider was wholly unreachable: nothing embedded, and at least one
    /// batch failed at the provider call. Distinguishes a setup problem from a
    /// genuine "everything already up to date" run.
    pub fn provider_unreachable(&self) -> bool {
        self.embedded == 0 && self.failed > 0 && self.provider_error.is_some()
    }
}

impl std::fmt::Display for IndexReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Embedded {} symbols with `{}`; {} unchanged, {} failed",
            self.embedded, self.model, self.skipped, self.failed
        )?;
        if self.provider_unreachable()
            && let Some(err) = &self.provider_error
        {
            write!(f, "\n⚠ embedding provider unreachable: {}", err)?;
        }
        Ok(())
    }
}

/// Cosine similarity between two equally-sized vectors.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len(), "cosine: dim mismatch");
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_identical_vectors_is_one() {
        let v = vec![1.0, 2.0, 3.0];
        assert!((cosine(&v, &v) - 1.0).abs() < 1e-6);
    }

    // GANGLIA_TEST_REPORT §5a: a provider-down run (embedded 0, every batch
    // errored) must be reported as unreachable, not a silent success.
    #[test]
    fn index_report_distinguishes_provider_down_from_up_to_date() {
        let rep = |embedded, skipped, failed, err: Option<&str>| IndexReport {
            model: "nomic-embed-text".into(),
            embedded,
            skipped,
            failed,
            remaining: 0,
            provider_error: err.map(|s| s.to_string()),
        };

        // Provider unreachable: 0 embedded, all failed, error captured.
        let down = rep(
            0,
            0,
            6929,
            Some("ollama request failed: connection refused"),
        );
        assert!(down.provider_unreachable());
        assert!(down.to_string().contains("provider unreachable"));

        // Everything already embedded (up to date): not unreachable.
        let cached = rep(0, 6929, 0, None);
        assert!(!cached.provider_unreachable());
        assert!(!cached.to_string().contains("unreachable"));

        // Healthy run: not unreachable.
        let ok = rep(6929, 0, 0, None);
        assert!(!ok.provider_unreachable());

        // A few symbols failed but most embedded + no provider error: not a
        // provider-down situation.
        let partial = rep(6900, 0, 29, None);
        assert!(!partial.provider_unreachable());
    }

    #[test]
    fn cosine_orthogonal_is_zero() {
        let a = vec![1.0, 0.0];
        let b = vec![0.0, 1.0];
        assert!(cosine(&a, &b).abs() < 1e-6);
    }

    #[test]
    fn cosine_opposite_is_minus_one() {
        let a = vec![1.0, 2.0];
        let b = vec![-1.0, -2.0];
        assert!((cosine(&a, &b) + 1.0).abs() < 1e-6);
    }

    #[test]
    fn cosine_handles_zero_vector() {
        let a = vec![0.0, 0.0];
        let b = vec![1.0, 0.0];
        assert_eq!(cosine(&a, &b), 0.0);
    }
}
