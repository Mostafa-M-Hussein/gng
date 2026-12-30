//! OpenAI embedding provider — calls `/v1/embeddings`.
//!
//! Default model: `text-embedding-3-small` (1536-dim).

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use super::EmbeddingProvider;

pub struct OpenAiProvider {
    api_key: String,
    model: String,
}

impl OpenAiProvider {
    pub fn new(api_key: String, model: String) -> Self {
        Self { api_key, model }
    }
}

impl EmbeddingProvider for OpenAiProvider {
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        #[derive(Serialize)]
        struct Req<'a> {
            model: &'a str,
            input: &'a [&'a str],
        }
        #[derive(Deserialize)]
        struct EmbData {
            embedding: Vec<f32>,
            index: usize,
        }
        #[derive(Deserialize)]
        struct Resp {
            data: Vec<EmbData>,
        }

        let body = Req {
            model: &self.model,
            input: texts,
        };
        let resp = ureq::post("https://api.openai.com/v1/embeddings")
            .timeout(std::time::Duration::from_secs(60))
            .set("Authorization", &format!("Bearer {}", self.api_key))
            .send_json(ureq::serde_json::to_value(&body)?)
            .map_err(|e| anyhow!("openai request failed: {}", e))?;

        let mut parsed: Resp = resp
            .into_json()
            .map_err(|e| anyhow!("openai json: {}", e))?;
        parsed.data.sort_by_key(|d| d.index);
        Ok(parsed.data.into_iter().map(|d| d.embedding).collect())
    }

    fn dim(&self) -> usize {
        match self.model.as_str() {
            "text-embedding-3-small" => 1536,
            "text-embedding-3-large" => 3072,
            "text-embedding-ada-002" => 1536,
            _ => 1536,
        }
    }

    fn model_id(&self) -> &str {
        &self.model
    }
}
