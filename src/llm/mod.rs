//! Text-generation providers for entity biography synthesis.
//!
//! A provider accepts a system prompt and a user prompt and returns a text
//! completion. Mirrors the structure of `crate::embeddings` so selection and
//! error-handling patterns are identical.
//!
//! Two production implementations:
//! - `OllamaTextProvider` — local, POSTs to Ollama `/api/chat`
//! - `LlmTextProvider`   — cloud/OpenAI-compatible, reuses `llm_provider::chat` (default)
//!
//! Provider selection env vars:
//! - `GL_TEXT_PROVIDER`        — `cloud` (default), `ollama`, or `none`
//! - `GL_OLLAMA_TEXT_MODEL`    — Ollama model, default `qwen2.5:7b`
//! - `OLLAMA_URL`              — Ollama base URL, default `http://localhost:11434`
//! - For `cloud`: same `GL_LLM_BASE_URL` / `GL_LLM_API_KEY` / `GL_LLM_MODEL`
//!   vars that the `/think` endpoint already uses.
//!
//! Graceful-skip: `create_provider()` returns `Ok(None)` when no reachable
//! provider is available. Callers MUST handle `None` by skipping biography
//! synthesis — never panicking or blocking.

pub mod cloud;
pub mod ollama;

#[cfg(test)]
pub mod mock;

use anyhow::Result;
use std::sync::Arc;

/// A thing that can generate text given a system and user prompt.
///
/// Must be `Send + Sync` so it can be shared via `Arc` across threads and
/// async tasks (same constraint as `EmbeddingProvider`).
pub trait TextProvider: Send + Sync {
    /// Generate a text completion.
    ///
    /// - `system`     — system / instruction prompt
    /// - `user`       — user / content prompt
    /// - `max_tokens` — hint for the provider; may be ignored by backends that
    ///                  don't support it (e.g. Ollama default generation length)
    ///
    /// Returns `Err` on hard failures (network error, auth error). Callers
    /// should treat any `Err` as "skip synthesis" rather than propagating it.
    fn generate(&self, system: &str, user: &str, max_tokens: usize) -> Result<String>;

    /// Stable identifier for the underlying model.
    ///
    /// Used for audit logging / change detection (same role as
    /// `EmbeddingProvider::model_id`).
    fn model_id(&self) -> &str;
}

/// Factory — picks a provider from env vars.
///
/// Returns `Ok(None)` (graceful-skip) when:
/// - `GL_TEXT_PROVIDER=none` is set explicitly, or
/// - the chosen provider cannot be constructed (missing API key, etc.)
///
/// Never panics.
pub fn create_provider() -> Result<Option<Arc<dyn TextProvider>>> {
    let choice = std::env::var("GL_TEXT_PROVIDER")
        .unwrap_or_else(|_| "cloud".to_string())
        .to_lowercase();

    match choice.as_str() {
        "none" | "disabled" | "off" => Ok(None),

        "ollama" => {
            // Honor OLLAMA_URL, then the standard OLLAMA_HOST, then the default.
            let base = std::env::var("OLLAMA_URL")
                .or_else(|_| std::env::var("OLLAMA_HOST"))
                .unwrap_or_else(|_| "http://127.0.0.1:11434".to_string());
            let model =
                std::env::var("GL_OLLAMA_TEXT_MODEL").unwrap_or_else(|_| "qwen2.5:7b".to_string());
            Ok(Some(Arc::new(ollama::OllamaTextProvider::new(base, model))))
        }

        "cloud" => {
            match cloud::LlmTextProvider::from_env() {
                Ok(p) => Ok(Some(Arc::new(p))),
                Err(e) => {
                    // Missing config — degrade gracefully rather than hard-fail.
                    eprintln!("biography: cloud text provider not available: {e}");
                    Ok(None)
                }
            }
        }

        other => {
            eprintln!(
                "biography: unknown GL_TEXT_PROVIDER '{other}' (expected ollama|cloud|none) — skipping"
            );
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mock::MockTextProvider;

    // ── Trait surface ──────────────────────────────────────────────────────

    #[test]
    fn mock_generate_returns_canned_string() {
        let p = MockTextProvider::new("hello world");
        let out = p.generate("sys", "user", 256).unwrap();
        assert_eq!(out, "hello world");
    }

    #[test]
    fn mock_model_id_is_stable() {
        let p = MockTextProvider::new("x");
        assert!(!p.model_id().is_empty());
    }

    #[test]
    fn mock_satisfies_text_provider_trait_object() {
        // Verify Arc<dyn TextProvider> compiles and dispatches correctly.
        let p: Arc<dyn TextProvider> = Arc::new(MockTextProvider::new("trait object ok"));
        assert_eq!(p.generate("s", "u", 64).unwrap(), "trait object ok");
    }

    // ── Graceful-skip path ─────────────────────────────────────────────────

    #[test]
    fn mock_error_provider_returns_err() {
        let p = MockTextProvider::failing("boom");
        let result = p.generate("s", "u", 64);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("boom"),
            "error message should contain 'boom', got: {msg}"
        );
    }

    #[test]
    fn graceful_skip_on_err_is_idiomatic() {
        // Demonstrates the intended caller pattern: Err → skip, never panic.
        let p: Arc<dyn TextProvider> = Arc::new(MockTextProvider::failing("provider down"));
        let biography = p.generate("sys", "user", 256).ok(); // .ok() converts Err → None
        assert!(
            biography.is_none(),
            "callers should get None on failure and skip"
        );
    }

    // ── Factory ────────────────────────────────────────────────────────────

    #[test]
    fn factory_returns_none_for_disabled() {
        let _g = crate::llm_provider::env_lock();
        // SAFETY: single-threaded test; we restore the var afterwards.
        unsafe { std::env::set_var("GL_TEXT_PROVIDER", "none") };
        let result = create_provider().unwrap();
        assert!(result.is_none());
        unsafe { std::env::remove_var("GL_TEXT_PROVIDER") };
    }

    #[test]
    fn factory_returns_none_for_unknown_provider() {
        let _g = crate::llm_provider::env_lock();
        unsafe { std::env::set_var("GL_TEXT_PROVIDER", "nonexistent_backend_xyz") };
        let result = create_provider().unwrap();
        assert!(result.is_none());
        unsafe { std::env::remove_var("GL_TEXT_PROVIDER") };
    }

    #[test]
    fn factory_cloud_missing_config_returns_none() {
        let _g = crate::llm_provider::env_lock();
        // Cloud provider needs GL_LLM_BASE_URL — if absent it should degrade
        // gracefully to None rather than returning Err.
        unsafe {
            std::env::set_var("GL_TEXT_PROVIDER", "cloud");
            std::env::remove_var("GL_LLM_BASE_URL");
        }
        let result = create_provider().unwrap();
        assert!(result.is_none());
        unsafe { std::env::remove_var("GL_TEXT_PROVIDER") };
    }

    #[test]
    fn factory_ollama_returns_some_provider() {
        let _g = crate::llm_provider::env_lock();
        // Ollama provider is always constructible (connection happens on first call).
        unsafe { std::env::set_var("GL_TEXT_PROVIDER", "ollama") };
        let result = create_provider().unwrap();
        assert!(result.is_some());
        unsafe { std::env::remove_var("GL_TEXT_PROVIDER") };
    }
}
