//! Phase 4 — embedding-based intent classifier.
//!
//! Uses fastembed-rs (ONNX BGE-small) to embed both the user prompt and a
//! curated set of natural-language intent descriptions, then picks the
//! template with highest cosine similarity. No regex is used to *classify*
//! the tool — only a tiny tokenizer for param extraction once the tool is
//! known.
//!
//! Opt-in: set `GL_INTENT_CLASSIFIER=embed` to switch from the pattern
//! matcher (default) to this one. First call downloads ~30 MB of weights
//! to `~/.cache/huggingface/` and takes a few seconds; subsequent calls
//! are 10–30 ms on CPU. If the model can't load (no network on first run,
//! disk full, sandboxed env), `classify()` returns `None` and the caller
//! falls back to the pattern matcher.

use anyhow::{Result, anyhow};
use fastembed::{EmbeddingModel, InitOptions, TextEmbedding};
use parking_lot::Mutex;
use serde_json::Value;
use std::sync::OnceLock;

use crate::intent::Intent;

/// Shape of the param the matched tool wants from the prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    /// Function / class / method / symbol identifier.
    Identifier,
    /// HTTP path — starts with `/`.
    Route,
    /// Environment variable — SCREAMING_SNAKE_CASE.
    EnvVar,
    /// DB table name — usually lowercase identifier followed by "table".
    TableName,
    /// No param expected for this tool.
    None,
}

struct IntentTemplate {
    /// Natural-language description used for embedding similarity. Pick
    /// phrasings the user is likely to write — these are NOT instructions
    /// to the model, they're the text we want the prompt to be near in
    /// embedding space.
    description: &'static str,
    tool: &'static str,
    param_key: Option<&'static str>,
    param_kind: ParamKind,
    reason: &'static str,
}

/// All templates. Multiple descriptions per tool let us cover phrasing
/// variation without regex. Order doesn't matter — we pick the single
/// highest cosine similarity across the whole set.
fn templates() -> &'static [IntentTemplate] {
    &[
        // ── code_callers (who calls X) ─────────────────────────────────
        IntentTemplate {
            description: "who calls this function or what code uses this method",
            tool: "code_callers",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked for callers",
        },
        IntentTemplate {
            description: "find every place that invokes this function",
            tool: "code_callers",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked for callers",
        },
        IntentTemplate {
            description: "list the callers of this method",
            tool: "code_callers",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked for callers",
        },
        // ── code_callees (what does X call) ────────────────────────────
        IntentTemplate {
            description: "what functions does this method call or invoke",
            tool: "code_callees",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked what a function calls",
        },
        IntentTemplate {
            description: "show me what this function depends on or uses internally",
            tool: "code_callees",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked what a function calls",
        },
        // ── code_impact (blast radius) ─────────────────────────────────
        IntentTemplate {
            description: "what breaks if I change or rename this function",
            tool: "code_impact",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked for blast radius",
        },
        IntentTemplate {
            description: "is it safe to delete or modify this function",
            tool: "code_impact",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked if a change is safe",
        },
        IntentTemplate {
            description: "what is the blast radius of changing this code",
            tool: "code_impact",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked for blast radius",
        },
        // ── code_route_trace ───────────────────────────────────────────
        IntentTemplate {
            description: "trace how this HTTP route works end to end from request to database",
            tool: "code_route_trace",
            param_key: Some("route"),
            param_kind: ParamKind::Route,
            reason: "you asked how a route works end-to-end",
        },
        IntentTemplate {
            description: "walk me through what happens when this endpoint is hit",
            tool: "code_route_trace",
            param_key: Some("route"),
            param_kind: ParamKind::Route,
            reason: "you asked how a route works end-to-end",
        },
        // ── code_route ─────────────────────────────────────────────────
        IntentTemplate {
            description: "which handler serves this HTTP endpoint",
            tool: "code_route",
            param_key: Some("route"),
            param_kind: ParamKind::Route,
            reason: "you asked which handler serves a route",
        },
        IntentTemplate {
            description: "find the controller or route handler for this path",
            tool: "code_route",
            param_key: Some("route"),
            param_kind: ParamKind::Route,
            reason: "you asked which handler serves a route",
        },
        // ── code_test_for ──────────────────────────────────────────────
        IntentTemplate {
            description: "find the tests that cover or exercise this function",
            tool: "code_test_for",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked for tests of a function",
        },
        IntentTemplate {
            description: "show me unit tests for this method",
            tool: "code_test_for",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked for tests of a function",
        },
        // ── code_get (show source) ─────────────────────────────────────
        IntentTemplate {
            description: "show me the source code of this function or class",
            tool: "code_get",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked to see a specific symbol",
        },
        IntentTemplate {
            description: "open the implementation of this symbol",
            tool: "code_get",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked to see a specific symbol",
        },
        // ── code_type_usages ───────────────────────────────────────────
        IntentTemplate {
            description: "where is this type or struct used in the codebase",
            tool: "code_type_usages",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked where a type is used",
        },
        IntentTemplate {
            description: "list places that reference this interface or type",
            tool: "code_type_usages",
            param_key: Some("name"),
            param_kind: ParamKind::Identifier,
            reason: "you asked where a type is used",
        },
        // ── code_schema (DB) ───────────────────────────────────────────
        IntentTemplate {
            description: "show the database schema or columns for this table",
            tool: "code_schema",
            param_key: Some("table"),
            param_kind: ParamKind::TableName,
            reason: "you asked about a DB table schema",
        },
        // ── code_env (env var) ─────────────────────────────────────────
        IntentTemplate {
            description: "where is this environment variable defined or read",
            tool: "code_env",
            param_key: Some("name"),
            param_kind: ParamKind::EnvVar,
            reason: "you asked about an env var",
        },
        // ── Whole-project queries (no symbol) ──────────────────────────
        IntentTemplate {
            description: "give me a summary or overview of this project or codebase",
            tool: "code_summary",
            param_key: None,
            param_kind: ParamKind::None,
            reason: "you asked for a project overview",
        },
        IntentTemplate {
            description: "what is this project about and what does it do",
            tool: "code_summary",
            param_key: None,
            param_kind: ParamKind::None,
            reason: "you asked for a project overview",
        },
        IntentTemplate {
            description: "what are the most important or most called functions",
            tool: "code_hotspots",
            param_key: None,
            param_kind: ParamKind::None,
            reason: "you asked for hotspots",
        },
        IntentTemplate {
            description: "find dead or unused code in this project",
            tool: "code_dead",
            param_key: None,
            param_kind: ParamKind::None,
            reason: "you asked for dead code",
        },
        IntentTemplate {
            description: "find circular dependencies or call graph cycles",
            tool: "code_cycles",
            param_key: None,
            param_kind: ParamKind::None,
            reason: "you asked for call-graph cycles",
        },
        IntentTemplate {
            description: "find duplicate or copy pasted functions",
            tool: "code_duplicates",
            param_key: None,
            param_kind: ParamKind::None,
            reason: "you asked for duplicate functions",
        },
        IntentTemplate {
            description: "review this diff or pull request changes",
            tool: "code_diff_context",
            param_key: None,
            param_kind: ParamKind::None,
            reason: "you asked to review a diff",
        },
        IntentTemplate {
            description: "explain what changed and what it affects",
            tool: "code_diff_context",
            param_key: None,
            param_kind: ParamKind::None,
            reason: "you asked to review a diff",
        },
    ]
}

pub struct EmbedClassifier {
    model: TextEmbedding,
    template_embeddings: Vec<Vec<f32>>,
}

impl EmbedClassifier {
    fn new() -> Result<Self> {
        // BGE-small-en is ~30 MB and outputs 384-d vectors — good enough
        // for short-prompt classification and an order of magnitude smaller
        // than BGE-base. The first call downloads to ~/.cache/huggingface/.
        let opts =
            InitOptions::new(EmbeddingModel::BGESmallENV15).with_show_download_progress(false);
        let mut model =
            TextEmbedding::try_new(opts).map_err(|e| anyhow!("fastembed init failed: {}", e))?;
        let docs: Vec<&str> = templates().iter().map(|t| t.description).collect();
        let template_embeddings = model
            .embed(docs, None)
            .map_err(|e| anyhow!("fastembed encode templates failed: {}", e))?;
        Ok(Self {
            model,
            template_embeddings,
        })
    }

    pub fn classify(&mut self, prompt: &str) -> Option<Intent> {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return None;
        }
        let prompt_vec = self
            .model
            .embed(vec![trimmed.to_string()], None)
            .ok()?
            .pop()?;
        let mut best: (usize, f32) = (0, f32::NEG_INFINITY);
        let mut second_best: f32 = f32::NEG_INFINITY;
        for (idx, doc) in self.template_embeddings.iter().enumerate() {
            let s = cosine(&prompt_vec, doc);
            if s > best.1 {
                second_best = best.1;
                best = (idx, s);
            } else if s > second_best {
                second_best = s;
            }
        }
        // Absolute floor — below this the prompt isn't really code-related.
        if best.1 < 0.45 {
            return None;
        }
        let template = &templates()[best.0];
        // Gap-based confidence: how clearly best beats second-best.
        let gap = (best.1 - second_best).clamp(0.0, 0.3);
        let mut confidence = (0.55 + gap * 1.5).min(1.0);
        let params = match template.param_kind {
            ParamKind::None => Value::Object(Default::default()),
            kind => match extract_param(trimmed, kind) {
                Some(sym) => {
                    let key = template.param_key.expect("param-bearing template has key");
                    let mut obj = serde_json::Map::new();
                    obj.insert(key.to_string(), Value::String(sym));
                    Value::Object(obj)
                }
                None => {
                    // Param-bearing template that failed extraction = lower
                    // confidence so enforce mode falls back to soft hint.
                    confidence *= 0.6;
                    Value::Object(Default::default())
                }
            },
        };
        Some(Intent {
            tool: template.tool.to_string(),
            params,
            confidence,
            reason: template.reason.to_string(),
        })
    }
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na * nb)
    }
}

/// Process-wide singleton. The model load is expensive (~2-5 s + ~80 MB
/// RAM with ONNX weights and runtime), so we only ever do it once per
/// process. Returns `None` permanently if init fails — the caller falls
/// back to the pattern matcher.
fn instance() -> Option<&'static Mutex<EmbedClassifier>> {
    static SLOT: OnceLock<Option<Mutex<EmbedClassifier>>> = OnceLock::new();
    SLOT.get_or_init(|| match EmbedClassifier::new() {
        Ok(c) => Some(Mutex::new(c)),
        Err(e) => {
            eprintln!(
                "gng: embed classifier unavailable, falling back to patterns ({})",
                e
            );
            None
        }
    })
    .as_ref()
}

/// Classify via embedding model. Returns `None` if the model can't load
/// or the prompt didn't clear the similarity floor — callers should fall
/// back to the pattern matcher.
pub fn classify(prompt: &str) -> Option<Intent> {
    let lock = instance()?;
    let mut guard = lock.lock();
    guard.classify(prompt)
}

// ─── Param extraction — tokenizer only, no regex ────────────────────────

const STOPWORDS: &[&str] = &[
    "the",
    "a",
    "an",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "being",
    "this",
    "that",
    "these",
    "those",
    "my",
    "our",
    "your",
    "their",
    "its",
    "what",
    "who",
    "where",
    "when",
    "why",
    "how",
    "which",
    "whose",
    "whom",
    "do",
    "does",
    "did",
    "done",
    "doing",
    "i",
    "we",
    "you",
    "they",
    "he",
    "she",
    "it",
    "find",
    "show",
    "list",
    "get",
    "tell",
    "give",
    "want",
    "need",
    "explain",
    "uses",
    "use",
    "used",
    "using",
    "calls",
    "call",
    "called",
    "calling",
    "in",
    "on",
    "at",
    "to",
    "of",
    "for",
    "by",
    "with",
    "from",
    "into",
    "over",
    "and",
    "or",
    "but",
    "not",
    "no",
    "if",
    "then",
    "so",
    "because",
    "since",
    "code",
    "codebase",
    "project",
    "repo",
    "function",
    "class",
    "method",
    "type",
    "struct",
    "interface",
    "module",
    "file",
    "files",
    "table",
    "tables",
    "all",
    "every",
    "any",
    "some",
    "most",
    "more",
    "less",
    "much",
    "can",
    "could",
    "would",
    "should",
    "may",
    "might",
    "must",
    "will",
    "shall",
    "me",
    "us",
    "him",
    "her",
    "them",
    "about",
    "between",
    "before",
    "after",
    "during",
    "as",
    "like",
    "than",
    "very",
    "just",
    "only",
    "also",
    "out",
    "up",
    "down",
    "off",
    "back",
    "dead",
    "duplicate",
    "duplicates",
    "hotspots",
    "summary",
    "overview",
    "diff",
    "cycle",
    "cycles",
    "circular",
];

fn is_stopword(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    STOPWORDS.iter().any(|w| *w == lower)
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == ':' || c == '.'
}

fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | ':' | '.')
}

pub fn extract_param(prompt: &str, kind: ParamKind) -> Option<String> {
    match kind {
        ParamKind::None => None,
        ParamKind::Route => extract_route(prompt),
        ParamKind::EnvVar => extract_env_var(prompt),
        ParamKind::Identifier => extract_identifier(prompt),
        ParamKind::TableName => extract_table_name(prompt),
    }
}

fn extract_route(prompt: &str) -> Option<String> {
    // First whitespace-delimited token that starts with `/`. Trim trailing
    // sentence punctuation (`?`, `!`, `.`, `,`) that isn't part of a path.
    for raw in prompt.split_whitespace() {
        if !raw.starts_with('/') {
            continue;
        }
        let trimmed: String = raw.chars().take_while(|&c| is_path_char(c)).collect();
        if trimmed.len() > 1 {
            return Some(trimmed);
        }
    }
    None
}

fn extract_env_var(prompt: &str) -> Option<String> {
    prompt
        .split(|c: char| !is_ident_char(c))
        .filter(|t| t.len() >= 3)
        .filter(|t| {
            t.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        })
        .filter(|t| t.chars().any(|c| c.is_ascii_uppercase()))
        // Need at least one underscore OR length >= 5 so we don't pick up
        // single-word ALLCAPS shouting like "HELLO".
        .filter(|t| t.contains('_') || t.len() >= 5)
        .max_by_key(|t| t.len())
        .map(|s| s.to_string())
}

fn extract_identifier(prompt: &str) -> Option<String> {
    let mut best: Option<(String, i32)> = None;
    for tok in prompt.split(|c: char| !is_ident_char(c)) {
        if tok.len() < 2 {
            continue;
        }
        if !tok.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            continue;
        }
        if is_stopword(tok) {
            continue;
        }
        let has_upper = tok.chars().any(|c| c.is_ascii_uppercase());
        let has_lower = tok.chars().any(|c| c.is_ascii_lowercase());
        let has_case_mix = has_upper && has_lower;
        let has_sep = tok.contains('_') || tok.contains("::") || tok.contains('.');
        let is_screaming = tok
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        let mut score = tok.len() as i32;
        if has_case_mix {
            score += 5;
        }
        if has_sep {
            score += 4;
        }
        // SCREAMING_SNAKE is the env-var extractor's territory.
        if is_screaming {
            score -= 3;
        }
        match best.as_ref() {
            None => best = Some((tok.to_string(), score)),
            Some((_, s)) if score > *s => best = Some((tok.to_string(), score)),
            _ => {}
        }
    }
    best.map(|(s, _)| s)
}

fn extract_table_name(prompt: &str) -> Option<String> {
    // "schema of users table", "columns for orders table".
    let tokens: Vec<&str> = prompt.split_whitespace().collect();
    for (i, t) in tokens.iter().enumerate() {
        let lower = t.to_ascii_lowercase();
        let bare: String = lower.chars().filter(|c| c.is_ascii_alphabetic()).collect();
        if (bare == "table" || bare == "tables") && i > 0 {
            let prev: String = tokens[i - 1]
                .chars()
                .take_while(|&c| is_ident_char(c))
                .collect();
            if !prev.is_empty() && !is_stopword(&prev) {
                return Some(prev);
            }
        }
    }
    extract_identifier(prompt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_camel_case_identifier() {
        assert_eq!(
            extract_identifier("who calls processPayment now"),
            Some("processPayment".to_string())
        );
    }

    #[test]
    fn extracts_snake_case_identifier() {
        assert_eq!(
            extract_identifier("what does login_user invoke"),
            Some("login_user".to_string())
        );
    }

    #[test]
    fn extracts_pascal_case_identifier() {
        assert_eq!(
            extract_identifier("show me the UserDto"),
            Some("UserDto".to_string())
        );
    }

    #[test]
    fn extracts_qualified_identifier() {
        // Module::Symbol-style picks up the longer form via the `:`/`.` allowance.
        let pick = extract_identifier("who calls auth::Session::new").unwrap();
        assert!(pick.contains("Session") || pick.contains("auth::Session::new"));
    }

    #[test]
    fn skips_stopwords() {
        let pick = extract_identifier("what does this function do");
        // Either nothing extractable, or what was extracted isn't a stopword.
        if let Some(s) = pick {
            assert!(!is_stopword(&s), "got stopword: {s}");
        }
    }

    #[test]
    fn extracts_route() {
        assert_eq!(
            extract_route("how does /api/users work"),
            Some("/api/users".to_string())
        );
        assert_eq!(
            extract_route("who handles /v2/login?"),
            Some("/v2/login".to_string())
        );
    }

    #[test]
    fn extracts_env_var() {
        assert_eq!(
            extract_env_var("where is API_KEY defined"),
            Some("API_KEY".to_string())
        );
        assert_eq!(
            extract_env_var("how is DATABASE_URL set"),
            Some("DATABASE_URL".to_string())
        );
        // Short uppercase words shouldn't qualify.
        assert!(extract_env_var("HEY who set this").is_none());
    }

    #[test]
    fn extracts_table_name() {
        assert_eq!(
            extract_table_name("schema of users table"),
            Some("users".to_string())
        );
        assert_eq!(
            extract_table_name("columns for orders table"),
            Some("orders".to_string())
        );
    }

    #[test]
    fn cosine_basic() {
        let a = vec![1.0, 0.0, 0.0];
        let b = vec![1.0, 0.0, 0.0];
        let c = vec![0.0, 1.0, 0.0];
        assert!((cosine(&a, &b) - 1.0).abs() < 1e-6);
        assert!(cosine(&a, &c).abs() < 1e-6);
    }
}
