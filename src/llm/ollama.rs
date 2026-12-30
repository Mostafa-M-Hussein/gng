//! Ollama text-generation provider — calls `/api/chat`.
//!
//! Default model: `qwen2.5:7b`. Override with `GL_OLLAMA_TEXT_MODEL`.
//! Base URL via `OLLAMA_URL` (default `http://localhost:11434`).
//!
//! Uses `ureq` for synchronous HTTP — same reason as the embedding provider:
//! `reqwest::blocking` panics when dropped inside an async context.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use super::TextProvider;

pub struct OllamaTextProvider {
    base_url: String,
    model: String,
}

impl OllamaTextProvider {
    pub fn new(base_url: String, model: String) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            model,
        }
    }
}

impl TextProvider for OllamaTextProvider {
    fn generate(&self, system: &str, user: &str, _max_tokens: usize) -> Result<String> {
        // Ollama `/api/chat` with `stream: false` returns the full message at once.
        #[derive(Serialize)]
        struct OllamaMessage<'a> {
            role: &'a str,
            content: &'a str,
        }

        #[derive(Serialize)]
        struct Req<'a> {
            model: &'a str,
            messages: Vec<OllamaMessage<'a>>,
            stream: bool,
        }

        #[derive(Deserialize)]
        struct RespMessage {
            content: String,
        }

        #[derive(Deserialize)]
        struct Resp {
            message: RespMessage,
        }

        let url = format!("{}/api/chat", self.base_url);
        let body = Req {
            model: &self.model,
            messages: vec![
                OllamaMessage {
                    role: "system",
                    content: system,
                },
                OllamaMessage {
                    role: "user",
                    content: user,
                },
            ],
            stream: false,
        };

        let resp = ureq::post(&url)
            .timeout(std::time::Duration::from_secs(120))
            .send_json(ureq::serde_json::to_value(&body)?)
            .map_err(|e| anyhow!("ollama text request failed ({}): {}", url, e))?;

        let parsed: Resp = resp
            .into_json()
            .map_err(|e| anyhow!("ollama text json parse: {}", e))?;

        if parsed.message.content.is_empty() {
            return Err(anyhow!("ollama returned empty text response"));
        }

        Ok(parsed.message.content)
    }

    fn model_id(&self) -> &str {
        &self.model
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_trims_trailing_slash() {
        let p = OllamaTextProvider::new(
            "http://localhost:11434/".to_string(),
            "qwen2.5:7b".to_string(),
        );
        assert_eq!(p.base_url, "http://localhost:11434");
    }

    #[test]
    fn model_id_matches_constructor() {
        let p =
            OllamaTextProvider::new("http://localhost:11434".to_string(), "llama3.2".to_string());
        assert_eq!(p.model_id(), "llama3.2");
    }

    #[test]
    fn generate_fails_gracefully_when_server_unreachable() {
        // Provider is constructed; network call fails on unreachable host.
        let p = OllamaTextProvider::new(
            "http://127.0.0.1:19999".to_string(), // nothing listening here
            "qwen2.5:7b".to_string(),
        );
        let result = p.generate("sys", "user", 128);
        assert!(result.is_err(), "expected Err when server is unreachable");
    }
}
