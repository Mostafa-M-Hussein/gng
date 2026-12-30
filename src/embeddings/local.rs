//! In-process embedding provider — Model2Vec static embeddings, pure Rust.
//!
//! No external server, no ONNX runtime (the ort prebuilt needs glibc 2.38+,
//! which Debian 12 boxes don't have — the same constraint that gated the
//! Phase-4 classifier). Model weights (~30MB) download from the HF hub on
//! first use and cache under the standard HF cache dir; afterwards it works
//! fully offline. Encoding is static-lookup + mean-pool: microseconds per
//! symbol on CPU, so a full graph embeds in seconds instead of hours.
//!
//! Default model: `minishlab/potion-base-8M` (256-dim). Override with
//! `GL_LOCAL_EMBED_MODEL` (any model2vec layout repo or local path).

use anyhow::{Context, Result};
use std::sync::{Arc, OnceLock};

use super::EmbeddingProvider;
use model2vec_rs::model::StaticModel;

pub struct LocalProvider {
    model: Arc<StaticModel>,
    model_id: String,
    // backs the EmbeddingProvider::dim trait method; no concrete-type caller outside tests
    #[allow(dead_code)]
    dim: usize,
}

/// One model load per process — `StaticModel` is immutable and shareable,
/// and reloading tokenizer + safetensors on every `create_provider()` call
/// (each tool invocation) would waste ~100ms a call in the daemon.
static MODEL_CACHE: OnceLock<(String, Arc<StaticModel>, usize)> = OnceLock::new();

impl LocalProvider {
    pub fn new() -> Result<Self> {
        let repo = std::env::var("GL_LOCAL_EMBED_MODEL")
            .unwrap_or_else(|_| "minishlab/potion-base-8M".to_string());

        if let Some((cached_id, model, dim)) = MODEL_CACHE.get()
            && *cached_id == repo
        {
            return Ok(Self {
                model: Arc::clone(model),
                model_id: repo,
                dim: *dim,
            });
        }

        let model =
            StaticModel::from_pretrained(&repo, None, Some(true), None).with_context(|| {
                format!(
                    "loading local embed model '{repo}' (first use downloads ~30MB from the HF hub)"
                )
            })?;
        let probe = model.encode_single("dimension probe");
        if probe.is_empty() {
            anyhow::bail!("local embed model '{repo}' returned an empty vector");
        }
        let dim = probe.len();
        let model = Arc::new(model);
        let _ = MODEL_CACHE.set((repo.clone(), Arc::clone(&model), dim));
        Ok(Self {
            model,
            model_id: repo,
            dim,
        })
    }
}

impl EmbeddingProvider for LocalProvider {
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let owned: Vec<String> = texts.iter().map(|t| t.to_string()).collect();
        let out = self.model.encode(&owned);
        if out.len() != texts.len() {
            anyhow::bail!(
                "local embed returned {} vectors for {} inputs",
                out.len(),
                texts.len()
            );
        }
        Ok(out)
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn model_id(&self) -> &str {
        &self.model_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Network-gated: first run downloads the model from the HF hub. Skips
    // cleanly when offline so CI without egress stays green.
    #[test]
    fn local_provider_embeds_and_is_deterministic() {
        let provider = match LocalProvider::new() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("skipping local-embed test (model unavailable: {e})");
                return;
            }
        };
        let a = provider
            .embed(&["fn parse_config(path: &Path) -> Config"])
            .unwrap();
        let b = provider
            .embed(&["fn parse_config(path: &Path) -> Config"])
            .unwrap();
        assert_eq!(a, b, "static embeddings must be deterministic");
        assert_eq!(a[0].len(), provider.dim());
        assert!(provider.dim() >= 64, "dim sanity: got {}", provider.dim());

        // Related text should be closer than unrelated text.
        let related = provider
            .embed(&["fn load_config(file: &str) -> Settings"])
            .unwrap();
        let unrelated = provider
            .embed(&["the quick brown fox jumps over a lazy dog"])
            .unwrap();
        let cos = |x: &[f32], y: &[f32]| -> f32 {
            let dot: f32 = x.iter().zip(y).map(|(a, b)| a * b).sum();
            let nx: f32 = x.iter().map(|v| v * v).sum::<f32>().sqrt();
            let ny: f32 = y.iter().map(|v| v * v).sum::<f32>().sqrt();
            dot / (nx * ny)
        };
        assert!(
            cos(&a[0], &related[0]) > cos(&a[0], &unrelated[0]),
            "semantic ordering broken"
        );
    }
}
