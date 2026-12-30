//! Smart compression for LLM context.
//!
//! Automatically picks the best compression strategy:
//! - TOON for structured JSON data (35% savings)
//! - Gemini API summarization for large text, Ollama fallback (80-90% savings)
//! - Whitespace/comment removal for code (20-30% savings)

use crate::tokens;
use serde_json::Value;
use std::io::Write;
use std::process::{Command, Stdio};

/// Compression mode
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum CompressMode {
    /// No compression
    #[default]
    None,
    /// TOON format for JSON (fast, 35% savings)
    Toon,
    /// LLM summarization: Gemini free tier → Ollama fallback (slow, 80%+ savings)
    Summarize,
    /// Auto-pick best strategy
    Smart,
    /// Strip whitespace and comments
    Minify,
}

impl CompressMode {
    pub fn from_str_or_default(s: &str) -> Self {
        match s {
            "toon" => Self::Toon,
            "summarize" | "gemini" | "ollama" => Self::Summarize,
            "smart" | "auto" => Self::Smart,
            "minify" | "strip" => Self::Minify,
            "none" | "off" => Self::None,
            _ => Self::Smart,
        }
    }

    pub fn from_env() -> Self {
        Self::from_str_or_default(std::env::var("GL_COMPRESS").as_deref().unwrap_or(""))
    }
}

/// Compression result with stats
#[derive(Debug)]
pub struct CompressResult {
    pub output: String,
    pub original_tokens: usize,
    pub compressed_tokens: usize,
    pub method: &'static str,
}

impl CompressResult {
    pub fn savings_percent(&self) -> f64 {
        if self.original_tokens == 0 {
            return 0.0;
        }
        let saved = self.original_tokens.saturating_sub(self.compressed_tokens);
        (saved as f64 / self.original_tokens as f64) * 100.0
    }
}

/// Smart compressor
pub struct Compressor {
    mode: CompressMode,
    ollama_model: String,
    /// Minimum tokens to trigger compression
    min_tokens: usize,
}

impl Default for Compressor {
    fn default() -> Self {
        Self {
            mode: CompressMode::from_env(),
            ollama_model: std::env::var("GL_OLLAMA_MODEL")
                .unwrap_or_else(|_| "llama3.2".to_string()),
            min_tokens: 50,
        }
    }
}

impl Compressor {
    pub fn new(mode: CompressMode) -> Self {
        Self {
            mode,
            ..Default::default()
        }
    }

    /// Compress text using the configured strategy
    pub fn compress(&self, text: &str) -> CompressResult {
        let original_tokens = tokens::count_tokens(text);

        // Skip compression for small inputs
        if original_tokens < self.min_tokens {
            return CompressResult {
                output: text.to_string(),
                original_tokens,
                compressed_tokens: original_tokens,
                method: "none (too small)",
            };
        }

        match self.mode {
            CompressMode::None => CompressResult {
                output: text.to_string(),
                original_tokens,
                compressed_tokens: original_tokens,
                method: "none",
            },
            CompressMode::Toon => self.compress_toon(text, original_tokens),
            CompressMode::Summarize => self.compress_summarize(text, original_tokens),
            CompressMode::Minify => self.compress_minify(text, original_tokens),
            CompressMode::Smart => self.compress_smart(text, original_tokens),
        }
    }

    /// Auto-pick best compression strategy
    fn compress_smart(&self, text: &str, original_tokens: usize) -> CompressResult {
        // Try TOON if it looks like JSON
        if text.trim().starts_with('{') || text.trim().starts_with('[') {
            let toon_result = self.compress_toon(text, original_tokens);
            if toon_result.savings_percent() > 20.0 {
                return toon_result;
            }
        }

        // Check if this looks like code
        let looks_like_code = text.contains("fn ")
            || text.contains("function ")
            || text.contains("def ")
            || text.contains("class ")
            || text.contains("impl ")
            || text.contains("pub ")
            || text.contains("async ")
            || text.contains("const ")
            || text.contains("let ")
            || text.contains("var ")
            || text.contains("import ")
            || text.contains("export ");

        // NEVER summarize code — only minify
        if looks_like_code {
            if original_tokens > self.min_tokens {
                return self.compress_minify(text, original_tokens);
            }
            return CompressResult {
                output: text.to_string(),
                original_tokens,
                compressed_tokens: original_tokens,
                method: "none (code)",
            };
        }

        // NEVER summarize structured tool reports — they look like prose
        // to the keyword check above, but LLM summary destroys the
        // file:line / | table / list structure agents need to navigate.
        // Detection: markdown tables, headers, indented bullets, or lots
        // of `:` (key:value) lines relative to total line count.
        if looks_like_structured_report(text) {
            if original_tokens > self.min_tokens {
                return self.compress_minify(text, original_tokens);
            }
            return CompressResult {
                output: text.to_string(),
                original_tokens,
                compressed_tokens: original_tokens,
                method: "none (structured)",
            };
        }

        // For large NON-code text, use LLM summarization
        // Smart mode used to hand anything over 500 tokens to `gemini -p`.
        // That blocked a runtime worker for the whole LLM round-trip, and
        // whatever the CLI printed (including provider errors on exit 0)
        // replaced the real tool output. LLM summaries are opt-in only, via
        // GL_COMPRESS=summarize.
        if original_tokens > self.min_tokens {
            return self.compress_minify(text, original_tokens);
        }

        // For medium text, just minify

        CompressResult {
            output: text.to_string(),
            original_tokens,
            compressed_tokens: original_tokens,
            method: "none",
        }
    }

    /// Convert JSON to TOON format
    fn compress_toon(&self, text: &str, original_tokens: usize) -> CompressResult {
        match serde_json::from_str::<Value>(text) {
            Ok(json_value) => {
                let toon_text = toon::encode(&json_value, None);
                let compressed_tokens = tokens::count_tokens(&toon_text);
                CompressResult {
                    output: toon_text,
                    original_tokens,
                    compressed_tokens,
                    method: "toon",
                }
            }
            Err(_) => CompressResult {
                output: text.to_string(),
                original_tokens,
                compressed_tokens: original_tokens,
                method: "none (not JSON)",
            },
        }
    }

    /// Summarize with LLM: Gemini CLI (free tier) → Ollama fallback
    fn compress_summarize(&self, text: &str, original_tokens: usize) -> CompressResult {
        let prompt = format!(
            "Summarize this code/data concisely. Keep all function names, parameters, and key logic. Output ONLY the summary, no explanations:\n\n{}",
            text
        );

        // Try Gemini CLI first (free tier, no API key needed)
        if let Ok(summary) = self.call_gemini(&prompt)
            && !summary.is_empty()
        {
            let compressed_tokens = tokens::count_tokens(&summary);
            return CompressResult {
                output: summary,
                original_tokens,
                compressed_tokens,
                method: "gemini",
            };
        }

        // Fall back to Ollama
        match self.call_ollama(&prompt) {
            Ok(summary) if !summary.is_empty() => {
                let compressed_tokens = tokens::count_tokens(&summary);
                CompressResult {
                    output: summary,
                    original_tokens,
                    compressed_tokens,
                    method: "ollama",
                }
            }
            _ => {
                // Both failed, fall back to minify
                self.compress_minify(text, original_tokens)
            }
        }
    }

    /// Call Gemini CLI for summarization (uses Google OAuth, free tier)
    fn call_gemini(&self, prompt: &str) -> Result<String, std::io::Error> {
        run_llm_cli(Command::new("gemini").args(["-p", prompt]), None)
    }

    /// Strip whitespace, comments, and redundant content
    fn compress_minify(&self, text: &str, original_tokens: usize) -> CompressResult {
        let minified = minify_text(text);
        let compressed_tokens = tokens::count_tokens(&minified);
        CompressResult {
            output: minified,
            original_tokens,
            compressed_tokens,
            method: "minify",
        }
    }

    /// Call Ollama for summarization
    fn call_ollama(&self, prompt: &str) -> Result<String, std::io::Error> {
        run_llm_cli(
            Command::new("ollama").args(["run", &self.ollama_model]),
            Some(prompt),
        )
    }
}

/// Minify text by removing redundant whitespace and comments
/// Runs an LLM CLI for GL_COMPRESS=summarize. A remote backend that hangs
/// or rejects the model must cost at most the deadline, and its error text
/// must never come back as the "summary" in place of the real tool output:
/// a misconfigured `ollama` printed `{"code":40078,..."model_name=... 不支持"}`
/// and that replaced every large result.
fn run_llm_cli(cmd: &mut Command, stdin: Option<&str>) -> Result<String, std::io::Error> {
    const DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
    let mut child = cmd
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(text.as_bytes())?;
    }
    let started = std::time::Instant::now();
    while child.try_wait()?.is_none() {
        if started.elapsed() > DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "LLM CLI timed out",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let output = child.wait_with_output()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || text.starts_with("Error:") || text.starts_with("{\"code\"") {
        return Err(std::io::Error::other("LLM CLI failed"));
    }
    Ok(text)
}

pub fn minify_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut in_string = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut last_char = '\0';
    let mut last_was_space = false;

    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        let c = chars[i];
        let next = if i + 1 < len { chars[i + 1] } else { '\0' };

        if !in_line_comment && !in_block_comment && c == '"' && last_char != '\\' {
            in_string = !in_string;
        }

        if in_string {
            result.push(c);
            last_char = c;
            last_was_space = false;
            i += 1;
            continue;
        }

        if !in_block_comment && c == '/' && next == '/' {
            in_line_comment = true;
            i += 2;
            continue;
        }

        if !in_line_comment && c == '/' && next == '*' {
            in_block_comment = true;
            i += 2;
            continue;
        }

        if in_line_comment && c == '\n' {
            in_line_comment = false;
            if !last_was_space {
                result.push(' ');
                last_was_space = true;
            }
            i += 1;
            continue;
        }

        if in_block_comment && c == '*' && next == '/' {
            in_block_comment = false;
            i += 2;
            continue;
        }

        if in_line_comment || in_block_comment {
            i += 1;
            continue;
        }

        if c.is_whitespace() {
            if !last_was_space && !result.is_empty() {
                result.push(' ');
                last_was_space = true;
            }
            i += 1;
            continue;
        }

        result.push(c);
        last_char = c;
        last_was_space = false;
        i += 1;
    }

    result.trim().to_string()
}

/// True when the text is a structured tool report — markdown tables,
/// headers, bullets, or key:value lines — that an LLM summary would
/// destroy. Used by compress_smart to short-circuit Gemini/Ollama
/// round-trips that take 15-40s but produce text close enough to the
/// original to fail the >5%-savings guard.
fn looks_like_structured_report(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return false;
    }
    let total = lines.len();

    // Cheap signals — any one is enough.
    let mut table_rows = 0usize;
    let mut header_lines = 0usize;
    let mut bullet_lines = 0usize;
    let mut kv_lines = 0usize;
    let mut indented_lines = 0usize;

    for line in &lines {
        let trimmed = line.trim_start();
        if trimmed.starts_with('|') && trimmed.matches('|').count() >= 2 {
            table_rows += 1;
        }
        if trimmed.starts_with('#') {
            header_lines += 1;
        }
        if trimmed.starts_with("- ")
            || trimmed.starts_with("* ")
            || trimmed.starts_with("• ")
            || trimmed.starts_with("→ ")
        {
            bullet_lines += 1;
        }
        // key:value lines like "Backend: local" or "Files: 179"
        if let Some(colon) = trimmed.find(':')
            && colon > 0
            && colon < 40
            && !trimmed[..colon].contains(' ')
        {
            kv_lines += 1;
        }
        if line.starts_with("  ") || line.starts_with('\t') {
            indented_lines += 1;
        }
    }

    // Three or more table rows → tabular report.
    table_rows >= 3
        // Section-headed reports.
        || header_lines >= 2
        // Mostly bullets (>=30% of lines).
        || (bullet_lines * 100 / total.max(1)) >= 30
        // Mostly key:value (>=30%).
        || (kv_lines * 100 / total.max(1)) >= 30
        // Heavy indentation (>=40%) — typical of tree/diff output.
        || (indented_lines * 100 / total.max(1)) >= 40
}

/// Minify a user prompt (remove extra whitespace, normalize)
#[allow(dead_code)]
pub fn minify_prompt(prompt: &str) -> String {
    prompt
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llm_cli_errors_are_never_returned_as_a_summary() {
        let provider_error = r#"echo 'Error: {"code":40078,"message":"model_name=qwen3-32b 不支持"}'"#;
        assert!(run_llm_cli(Command::new("sh").args(["-c", provider_error]), None).is_err());
        assert!(run_llm_cli(&mut Command::new("false"), None).is_err());
        let ok = run_llm_cli(&mut Command::new("cat"), Some("a summary")).unwrap();
        assert_eq!(ok, "a summary");
    }

    #[test]
    fn test_minify_text() {
        let code = r#"
            // This is a comment
            function hello() {
                /* block comment */
                return "world";
            }
        "#;
        let minified = minify_text(code);
        assert!(!minified.contains("//"));
        assert!(!minified.contains("/*"));
        assert!(minified.contains("function hello()"));
        assert!(minified.contains("\"world\""));
    }

    #[test]
    fn test_default_compress_mode_is_smart() {
        // Test the from_env fallback branch directly by checking the _ arm
        // (env var manipulation is not thread-safe in parallel tests)
        assert_eq!(
            CompressMode::from_str_or_default("unknown"),
            CompressMode::Smart
        );
        assert_eq!(CompressMode::from_str_or_default(""), CompressMode::Smart);
    }

    #[test]
    fn test_compress_mode_none_explicit() {
        assert_eq!(
            CompressMode::from_str_or_default("none"),
            CompressMode::None
        );
        assert_eq!(CompressMode::from_str_or_default("off"), CompressMode::None);
    }

    #[test]
    fn test_smart_compress_skips_small_input() {
        let compressor = Compressor::new(CompressMode::Smart);
        let small = "hello";
        let result = compressor.compress(small);
        assert_eq!(result.output, small);
        assert!(result.method.contains("too small"));
    }

    #[test]
    fn test_smart_compress_never_calls_an_llm() {
        let compressor = Compressor::new(CompressMode::Smart);
        let big = "total 48 drwxr-xr-x root root run\n".repeat(400);
        let result = compressor.compress(&big);
        assert!(
            result.method != "gemini" && result.method != "ollama",
            "smart mode summarized via {}",
            result.method
        );
    }

    #[test]
    fn test_minify_prompt() {
        let prompt = "
            Can you please help me
            understand this code?

            I need help.
        ";
        let minified = minify_prompt(prompt);
        assert_eq!(
            minified,
            "Can you please help me understand this code? I need help."
        );
    }
}
