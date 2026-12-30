//! Cloud / OpenAI-compatible text-generation provider.
//!
//! Wraps `crate::llm_provider::chat` — the same function used by the
//! `/think` endpoint and `code_memory(action="chat")`. This means
//! biography generation and conversational memory share one config path:
//!
//! - `GL_LLM_BASE_URL`  e.g. `https://api.openai.com/v1`
//! - `GL_LLM_API_KEY`   bearer token (empty for local Ollama on `/v1`)
//! - `GL_LLM_MODEL`     model id (default `gpt-4o-mini`)
//!
//! Any OpenAI-compatible backend (OpenAI, DashScope, DeepSeek, Groq,
//! Ollama `/v1`, vLLM, LMStudio) works without code changes.

use anyhow::Result;

use super::TextProvider;
use crate::llm_provider::{self, ChatMessage, LlmConfig};

pub struct LlmTextProvider {
    cfg: LlmConfig,
}

impl LlmTextProvider {
    /// Construct from env vars. Returns `Err` when `GL_LLM_BASE_URL` is
    /// absent — the factory converts that to a graceful-skip `None`.
    pub fn from_env() -> Result<Self> {
        let cfg = LlmConfig::from_env()?;
        Ok(Self { cfg })
    }

    /// Construct from an explicit config (useful for tests).
    #[cfg(test)]
    pub fn with_config(cfg: LlmConfig) -> Self {
        Self { cfg }
    }
}

impl TextProvider for LlmTextProvider {
    fn generate(&self, system: &str, user: &str, _max_tokens: usize) -> Result<String> {
        // Build messages in the OpenAI chat format.
        let messages = vec![
            ChatMessage {
                role: "system".into(),
                content: system.to_string(),
            },
            ChatMessage {
                role: "user".into(),
                content: user.to_string(),
            },
        ];

        // `llm_provider::chat` is synchronous (ureq) — safe to call from a
        // blocking context or `spawn_blocking`. Does NOT require a Tokio runtime.
        let resp = llm_provider::chat(&self.cfg, &messages)?;
        Ok(resp.content)
    }

    fn model_id(&self) -> &str {
        &self.cfg.model
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm_provider::LlmConfig;

    #[test]
    fn model_id_comes_from_config() {
        let cfg = LlmConfig {
            base_url: "http://localhost:11434/v1".to_string(),
            api_key: None,
            model: "qwen2.5:7b".to_string(),
        };
        let p = LlmTextProvider::with_config(cfg);
        assert_eq!(p.model_id(), "qwen2.5:7b");
    }

    #[test]
    fn from_env_fails_without_base_url() {
        // Guard: remove the var so we don't inherit a stale value from CI.
        unsafe { std::env::remove_var("GL_LLM_BASE_URL") };
        let result = LlmTextProvider::from_env();
        assert!(result.is_err());
    }

    #[test]
    fn generate_fails_gracefully_when_server_unreachable() {
        let cfg = LlmConfig {
            base_url: "http://127.0.0.1:19999/v1".to_string(), // nothing here
            api_key: None,
            model: "test-model".to_string(),
        };
        let p = LlmTextProvider::with_config(cfg);
        let result = p.generate("sys", "user", 128);
        assert!(result.is_err(), "expected Err when server is unreachable");
    }
}
