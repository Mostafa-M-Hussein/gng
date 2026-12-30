//! Mock `TextProvider` for unit tests.
//!
//! Returns a canned string on success, or a configured error message on failure.
//! No network calls, no env-var dependencies.

use anyhow::{Result, anyhow};

use super::TextProvider;

/// A `TextProvider` that returns a pre-set string (or error) without any I/O.
pub struct MockTextProvider {
    response: Result<String, String>,
}

impl MockTextProvider {
    /// Always returns `text` from `generate`.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            response: Ok(text.into()),
        }
    }

    /// Always returns `Err(msg)` from `generate`.
    pub fn failing(msg: impl Into<String>) -> Self {
        Self {
            response: Err(msg.into()),
        }
    }
}

impl TextProvider for MockTextProvider {
    fn generate(&self, _system: &str, _user: &str, _max_tokens: usize) -> Result<String> {
        match &self.response {
            Ok(s) => Ok(s.clone()),
            Err(msg) => Err(anyhow!("{}", msg)),
        }
    }

    fn model_id(&self) -> &str {
        "mock-text-provider-v0"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_returns_canned_response() {
        let p = MockTextProvider::new("biography text");
        assert_eq!(p.generate("s", "u", 512).unwrap(), "biography text");
    }

    #[test]
    fn failing_returns_err_with_message() {
        let p = MockTextProvider::failing("network timeout");
        let err = p.generate("s", "u", 512).unwrap_err();
        assert!(err.to_string().contains("network timeout"));
    }

    #[test]
    fn model_id_is_stable_string() {
        let p = MockTextProvider::new("x");
        assert_eq!(p.model_id(), "mock-text-provider-v0");
    }

    #[test]
    fn implements_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<MockTextProvider>();
    }
}
