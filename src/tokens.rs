//! Token counting and usage tracking for Claude/LLM integration.
//!
//! Uses tiktoken (cl100k_base) as approximation for Claude's tokenizer.
//! Actual billing uses Anthropic's server-side tokenizer.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use tiktoken_rs::{CoreBPE, cl100k_base};

static TOKENIZER: OnceLock<CoreBPE> = OnceLock::new();

fn get_tokenizer() -> &'static CoreBPE {
    TOKENIZER.get_or_init(|| cl100k_base().expect("Failed to load tokenizer"))
}

/// Count tokens in a string using cl100k_base encoding.
/// This is an approximation - Claude's actual tokenizer may differ slightly.
pub fn count_tokens(text: &str) -> usize {
    get_tokenizer().encode_with_special_tokens(text).len()
}

/// Estimate tokens without loading full tokenizer (fast approximation).
/// Uses ~4 chars per token heuristic.
pub fn estimate_tokens_fast(text: &str) -> usize {
    // Rough approximation: ~4 chars per token for English text
    // Code tends to be ~3.5 chars per token
    text.len().div_ceil(4)
}

/// Token usage tracker for a session.
#[derive(Debug, Default)]
#[allow(dead_code)]
pub struct TokenTracker {
    input_tokens: AtomicUsize,
    output_tokens: AtomicUsize,
    tool_calls: AtomicUsize,
}

#[allow(dead_code)]
impl TokenTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record input tokens (user message, tool results, etc.)
    pub fn record_input(&self, tokens: usize) {
        self.input_tokens.fetch_add(tokens, Ordering::Relaxed);
    }

    /// Record output tokens (assistant response)
    pub fn record_output(&self, tokens: usize) {
        self.output_tokens.fetch_add(tokens, Ordering::Relaxed);
    }

    /// Record a tool call
    pub fn record_tool_call(&self) {
        self.tool_calls.fetch_add(1, Ordering::Relaxed);
    }

    /// Count and record input from text
    pub fn count_and_record_input(&self, text: &str) -> usize {
        let tokens = count_tokens(text);
        self.record_input(tokens);
        tokens
    }

    /// Count and record output from text
    pub fn count_and_record_output(&self, text: &str) -> usize {
        let tokens = count_tokens(text);
        self.record_output(tokens);
        tokens
    }

    /// Get total input tokens
    pub fn input_tokens(&self) -> usize {
        self.input_tokens.load(Ordering::Relaxed)
    }

    /// Get total output tokens
    pub fn output_tokens(&self) -> usize {
        self.output_tokens.load(Ordering::Relaxed)
    }

    /// Get total tool calls
    pub fn tool_calls(&self) -> usize {
        self.tool_calls.load(Ordering::Relaxed)
    }

    /// Get total tokens (input + output)
    pub fn total_tokens(&self) -> usize {
        self.input_tokens() + self.output_tokens()
    }

    /// Estimate cost in USD for a given model
    pub fn estimate_cost(&self, model: &str) -> f64 {
        let (input_rate, output_rate) = match model {
            "claude-opus-4-20250514" | "claude-opus-4-5-20251101" => (15.0, 75.0),
            "claude-sonnet-4-20250514" => (3.0, 15.0),
            "claude-haiku-3-5-20241022" => (0.25, 1.25),
            _ => (3.0, 15.0), // Default to Sonnet pricing
        };

        let input_cost = (self.input_tokens() as f64) * input_rate / 1_000_000.0;
        let output_cost = (self.output_tokens() as f64) * output_rate / 1_000_000.0;

        input_cost + output_cost
    }

    /// Get usage summary as formatted string
    pub fn summary(&self, model: &str) -> String {
        format!(
            "Tokens: {} in / {} out | Tools: {} | Est. cost: ${:.4}",
            self.input_tokens(),
            self.output_tokens(),
            self.tool_calls(),
            self.estimate_cost(model)
        )
    }

    /// Reset all counters
    pub fn reset(&self) {
        self.input_tokens.store(0, Ordering::Relaxed);
        self.output_tokens.store(0, Ordering::Relaxed);
        self.tool_calls.store(0, Ordering::Relaxed);
    }
}

/// Model pricing rates (per 1M tokens)
#[derive(Debug, Clone, Copy)]
pub struct ModelPricing {
    pub input_per_million: f64,
    pub output_per_million: f64,
}

impl ModelPricing {
    pub const OPUS: Self = Self {
        input_per_million: 15.0,
        output_per_million: 75.0,
    };
    pub const SONNET: Self = Self {
        input_per_million: 3.0,
        output_per_million: 15.0,
    };
    pub const HAIKU: Self = Self {
        input_per_million: 0.25,
        output_per_million: 1.25,
    };

    pub fn from_model(model: &str) -> Self {
        if model.contains("opus") {
            Self::OPUS
        } else if model.contains("haiku") {
            Self::HAIKU
        } else {
            Self::SONNET
        }
    }

    pub fn calculate_cost(&self, input_tokens: usize, output_tokens: usize) -> f64 {
        let input_cost = (input_tokens as f64) * self.input_per_million / 1_000_000.0;
        let output_cost = (output_tokens as f64) * self.output_per_million / 1_000_000.0;
        input_cost + output_cost
    }
}

/// Compare token savings between two approaches
pub fn compare_savings(original: &str, optimized: &str) -> TokenSavings {
    let original_tokens = count_tokens(original);
    let optimized_tokens = count_tokens(optimized);
    let saved = original_tokens.saturating_sub(optimized_tokens);
    let percentage = if original_tokens > 0 {
        (saved as f64 / original_tokens as f64) * 100.0
    } else {
        0.0
    };

    TokenSavings {
        original_tokens,
        optimized_tokens,
        saved_tokens: saved,
        savings_percent: percentage,
    }
}

#[derive(Debug, Clone)]
pub struct TokenSavings {
    pub original_tokens: usize,
    pub optimized_tokens: usize,
    pub saved_tokens: usize,
    pub savings_percent: f64,
}

impl std::fmt::Display for TokenSavings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} → {} tokens ({:.1}% saved, {} tokens)",
            self.original_tokens, self.optimized_tokens, self.savings_percent, self.saved_tokens
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_count_tokens() {
        let text = "Hello, world!";
        let tokens = count_tokens(text);
        assert!(tokens > 0 && tokens < 10);
    }

    #[test]
    fn test_tracker() {
        let tracker = TokenTracker::new();
        tracker.record_input(100);
        tracker.record_output(50);
        tracker.record_tool_call();

        assert_eq!(tracker.input_tokens(), 100);
        assert_eq!(tracker.output_tokens(), 50);
        assert_eq!(tracker.tool_calls(), 1);
        assert_eq!(tracker.total_tokens(), 150);
    }

    #[test]
    fn test_pricing() {
        let pricing = ModelPricing::SONNET;
        let cost = pricing.calculate_cost(1_000_000, 100_000);
        assert!((cost - 4.5).abs() < 0.01); // $3 input + $1.5 output
    }
}
