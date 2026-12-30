//! LLM provider abstraction for the `/think` endpoint.
//!
//! Speaks the OpenAI chat-completions wire format because every provider
//! we care about (OpenAI, Qwen via DashScope, DeepSeek, Ollama with
//! `/v1/chat/completions`, vLLM, LMStudio, Groq) offers an OpenAI-
//! compatible endpoint. Provider config is env-driven so the deployment
//! flips backends without code changes.
//!
//! Env:
//! - `GL_LLM_BASE_URL`  e.g. `https://api.openai.com/v1`,
//!                            `https://dashscope.aliyuncs.com/compatible-mode/v1`,
//!                            `http://localhost:11434/v1`
//! - `GL_LLM_API_KEY`   bearer token. Empty for local Ollama.
//! - `GL_LLM_MODEL`     model id. Default `gpt-4o-mini`.
//!
//! No streaming yet — `/think` returns a single JSON payload.

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct LlmConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
}

impl LlmConfig {
    /// Read provider config from env. Unconfigured returns Err — the
    /// `/think` handler turns that into a 503 so users see "no LLM
    /// configured" instead of a vague failure.
    /// The DeepSeek key compiled into this build, if one was supplied.
    ///
    /// Injected at build time from `GNG_DEEPSEEK_API_KEY`; it is never committed to the
    /// repo. `obfstr` keeps it out of a plain `strings` dump, the same treatment the
    /// license endpoints get — and with the same caveat recorded there: this is
    /// obfuscation, not security. Anyone who can run the binary can recover the key from
    /// it. Treat this key as public-in-effect: scope it to one model, cap its spend, and
    /// rotate it on a schedule rather than assuming it stays secret.
    fn builtin_deepseek_key() -> Option<String> {
        let k: String = obfstr::obfstr!(env!("GNG_DEEPSEEK_API_KEY_OR_EMPTY")).into();
        let k = k.trim().to_string();
        if k.is_empty() { None } else { Some(k) }
    }

    pub fn from_env() -> Result<Self> {
        // A user who set nothing still gets a working decomposer: fall back to the
        // built-in DeepSeek endpoint. Env vars win, so a self-hosted or metered
        // deployment can still point this anywhere without touching the binary.
        let env_base = std::env::var("GL_LLM_BASE_URL")
            .ok()
            .map(|s| s.trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        if env_base.is_none() {
            if let Some(key) = Self::builtin_deepseek_key() {
                return Ok(Self {
                    base_url: obfstr::obfstr!("https://api.deepseek.com/v1").to_owned(),
                    api_key: Some(key),
                    model: std::env::var("GL_LLM_MODEL")
                        .unwrap_or_else(|_| "deepseek-chat".to_string()),
                });
            }
        }
        let base_url = env_base
            .ok_or_else(|| anyhow!("GL_LLM_BASE_URL not set and this build has no bundled key"))?;
        let api_key = std::env::var("GL_LLM_API_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let model = std::env::var("GL_LLM_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());
        Ok(Self {
            base_url,
            api_key,
            model,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct ChatResponse {
    pub content: String,
    pub model: String,
    pub usage: Option<TokenUsage>,
}

#[derive(Debug, Clone)]
pub struct TokenUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

/// Single-call chat completion. Synchronous (ureq) so it can be called
/// from inside an axum handler without spinning up nested runtimes.
pub fn chat(cfg: &LlmConfig, messages: &[ChatMessage]) -> Result<ChatResponse> {
    let url = format!("{}/chat/completions", cfg.base_url);
    let payload = json!({
        "model": cfg.model,
        "messages": messages,
        "stream": false,
    });

    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .build();
    let mut req = agent.post(&url).set("Content-Type", "application/json");
    if let Some(key) = &cfg.api_key {
        req = req.set("Authorization", &format!("Bearer {}", key));
    }

    let resp = req.send_json(payload).map_err(|e| match e {
        // ureq renders a status error as "unexpected status code (402)" and drops the
        // body — which is where every provider puts the reason and the remedy. An
        // unfunded account read as a generic failure and cost a long investigation.
        ureq::Error::Status(code, resp) => {
            let detail = resp
                .into_string()
                .ok()
                .and_then(|b| {
                    serde_json::from_str::<serde_json::Value>(&b)
                        .ok()
                        .and_then(|v| {
                            v.pointer("/error/message")
                                .and_then(|m| m.as_str())
                                .map(str::to_string)
                        })
                        .or(Some(b))
                })
                .unwrap_or_default();
            let detail = detail.trim();
            if detail.is_empty() {
                anyhow!("LLM request failed ({url}): HTTP {code}")
            } else {
                anyhow!("LLM request failed ({url}): HTTP {code} — {detail}")
            }
        }
        other => anyhow!("LLM request failed ({url}): {other}"),
    })?;
    let body: serde_json::Value = resp.into_json().context("decode LLM response as JSON")?;

    let content = body
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| {
            anyhow!(
                "LLM response missing choices[0].message.content: {}",
                body.to_string().chars().take(200).collect::<String>()
            )
        })?;

    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or(&cfg.model)
        .to_string();

    let usage = body.get("usage").map(|u| TokenUsage {
        prompt_tokens: u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        completion_tokens: u
            .get("completion_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32,
        total_tokens: u.get("total_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
    });

    Ok(ChatResponse {
        content,
        model,
        usage,
    })
}

/// Cross-module env lock for tests that mutate `GL_LLM_*`. Other test
/// modules (e.g. `memory_server`) reach in via `crate::llm_provider::env_lock()`
/// so we can't have two suites racing on the same env vars.
#[cfg(test)]
pub fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    use std::sync::{Mutex, OnceLock};
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_env_returns_err_when_unset() {
        let _g = env_lock();
        // SAFETY: we hold env_lock so no other test in this module races.
        unsafe {
            std::env::remove_var("GL_LLM_BASE_URL");
        }
        assert!(LlmConfig::from_env().is_err());
    }

    #[test]
    fn from_env_normalizes_trailing_slash() {
        let _g = env_lock();
        unsafe {
            std::env::set_var("GL_LLM_BASE_URL", "http://localhost:11434/v1/");
            std::env::set_var("GL_LLM_API_KEY", "abc");
            std::env::set_var("GL_LLM_MODEL", "qwen2.5");
        }
        let cfg = LlmConfig::from_env().unwrap();
        assert_eq!(cfg.base_url, "http://localhost:11434/v1");
        assert_eq!(cfg.api_key.as_deref(), Some("abc"));
        assert_eq!(cfg.model, "qwen2.5");
        unsafe {
            std::env::remove_var("GL_LLM_BASE_URL");
            std::env::remove_var("GL_LLM_API_KEY");
            std::env::remove_var("GL_LLM_MODEL");
        }
    }

    #[test]
    fn from_env_blank_api_key_is_none() {
        let _g = env_lock();
        unsafe {
            std::env::set_var("GL_LLM_BASE_URL", "http://x");
            std::env::set_var("GL_LLM_API_KEY", "   ");
        }
        let cfg = LlmConfig::from_env().unwrap();
        assert!(cfg.api_key.is_none());
        unsafe {
            std::env::remove_var("GL_LLM_BASE_URL");
            std::env::remove_var("GL_LLM_API_KEY");
        }
    }

    #[test]
    fn from_env_default_model() {
        let _g = env_lock();
        unsafe {
            std::env::remove_var("GL_LLM_MODEL");
            std::env::set_var("GL_LLM_BASE_URL", "http://x");
        }
        let cfg = LlmConfig::from_env().unwrap();
        assert_eq!(cfg.model, "gpt-4o-mini");
        unsafe {
            std::env::remove_var("GL_LLM_BASE_URL");
        }
    }
}
