//! Best-effort rule-based triple extraction from engram text.
//!
//! Pure Rust, no LLM required. Catches the most common "X verb Y"
//! patterns where X and Y look like identifiers — code names,
//! file names, env var names, etc. Misses anything subtle.
//!
//! Intended as a body-local baseline so `gng signal` can ship synapses
//! even without Ollama or cloud. A richer extractor (LLM-based) can
//! replace this without changing the wire format.

use regex::Regex;
use std::collections::HashSet;
use std::sync::OnceLock;

use crate::graph_store::Synapse;

static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();

fn patterns() -> &'static [(Regex, &'static str)] {
    PATTERNS.get_or_init(|| {
        let raw: &[(&str, &str)] = &[
            // (regex, predicate) — patterns are tried in order; first
            // match wins per (subject, object) pair via dedupe below.
            (r"\b([A-Za-z_][\w:.]*)\s+validates?\s+(?:the\s+|a\s+|an\s+)?([A-Za-z_][\w:.]*)", "validates"),
            (r"\b([A-Za-z_][\w:.]*)\s+(?:reads from|reads)\s+(?:the\s+)?([A-Za-z_][\w:.]*)", "reads"),
            (r"\b([A-Za-z_][\w:.]*)\s+(?:writes to|writes)\s+(?:the\s+)?([A-Za-z_][\w:.]*)", "writes"),
            (r"\b([A-Za-z_][\w:.]*)\s+(?:invokes?|calls?)\s+(?:the\s+)?([A-Za-z_][\w:.]*)", "calls"),
            (r"\b([A-Za-z_][\w:.]*)\s+(?:is used by|used by)\s+(?:the\s+)?([A-Za-z_][\w:.]*)", "used_by"),
            (r"\b([A-Za-z_][\w:.]*)\s+(?:uses|using)\s+(?:the\s+)?([A-Za-z_][\w:.]*)", "uses"),
            (r"\b([A-Za-z_][\w:.]*)\s+depends?\s+on\s+(?:the\s+)?([A-Za-z_][\w:.]*)", "depends_on"),
            (r"\b([A-Za-z_][\w:.]*)\s+returns?\s+(?:a\s+|an\s+|the\s+)?([A-Za-z_][\w:.]*)", "returns"),
            (r"\b([A-Za-z_][\w:.]*)\s+(?:stores|saves)\s+(?:to\s+|in\s+)?(?:the\s+)?([A-Za-z_][\w:.]*)", "stores"),
            (r"\b([A-Za-z_][\w:.]*)\s+handles?\s+(?:the\s+)?([A-Za-z_][\w:.]*)", "handles"),
            (r"\b([A-Za-z_][\w:.]*)\s+(?:implements?|extends?)\s+([A-Za-z_][\w:.]*)", "implements"),
            (r"\b([A-Za-z_][\w:.]*)\s+contains?\s+(?:a\s+|an\s+|the\s+)?([A-Za-z_][\w:.]*)", "contains"),
            (r"\b([A-Za-z_][\w:.]*)\s+imports?\s+(?:from\s+)?([A-Za-z_][\w:.]*)", "imports"),
        ];
        raw.iter()
            .map(|(p, pred)| (Regex::new(&format!("(?i){p}")).expect("synapse regex"), *pred))
            .collect()
    })
}

const STOPWORDS: &[&str] = &[
    "the", "a", "an", "this", "that", "it", "its", "we", "i", "you", "they", "he", "she", "is",
    "are", "was", "were", "be", "been", "in", "on", "at", "to", "of", "for", "by", "with", "from",
    "into", "and", "or", "but", "if", "so", "function", "method", "class", "code", "file",
    "module", "data", "value", "string", "number", "result", "object", "user", "users", "system",
];

fn is_stopword(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    STOPWORDS.iter().any(|w| *w == lower)
}

/// Strip trailing sentence punctuation that the identifier class would
/// otherwise keep attached, so dedupe doesn't see `Beta.` ≠ `Beta`.
fn trim_terminal_punct(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '!' | '?' | ')' | '('))
}

fn is_identifier_flavored(s: &str) -> bool {
    if s.contains('_') || s.contains("::") || s.contains('.') {
        return true;
    }
    let has_upper = s.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = s.chars().any(|c| c.is_ascii_lowercase());
    has_upper && has_lower
}

/// Extract synapses from a chunk of free-form text. `engram_id` is
/// attached to each synapse as `from_engram`. Deduplicates on
/// (subject, predicate, object).
pub fn extract(text: &str, engram_id: &str) -> Vec<Synapse> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (re, predicate) in patterns() {
        for cap in re.captures_iter(text) {
            // Capture groups can pick up trailing sentence punctuation
            // because the identifier class allows `.` (for `foo.bar` style).
            // Strip leading/trailing `.,:;!?` so `Beta.` and `Beta` dedupe.
            let raw_subject = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let raw_object = cap.get(2).map(|m| m.as_str()).unwrap_or("");
            let subject = trim_terminal_punct(raw_subject);
            let object = trim_terminal_punct(raw_object);
            if subject.len() < 2 || object.len() < 2 {
                continue;
            }
            if is_stopword(subject) || is_stopword(object) {
                continue;
            }
            let key = format!("{subject}--{predicate}--{object}");
            if !seen.insert(key) {
                continue;
            }
            // Salience boosts when both sides look like real identifiers,
            // not generic English words. Cheap proxy for "this is probably
            // talking about code, not prose."
            let salience = if is_identifier_flavored(subject) && is_identifier_flavored(object) {
                0.85
            } else {
                0.55
            };
            out.push(Synapse {
                subject: subject.to_string(),
                predicate: (*predicate).to_string(),
                object: object.to_string(),
                salience,
                from_engram: engram_id.to_string(),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_validates() {
        let triples = extract("verifyStripeSignature validates the webhook payload", "e1");
        let t = triples.iter().find(|t| t.predicate == "validates").unwrap();
        assert_eq!(t.subject, "verifyStripeSignature");
        assert_eq!(t.object, "webhook");
        assert!(t.salience > 0.5);
        assert_eq!(t.from_engram, "e1");
    }

    #[test]
    fn extracts_uses() {
        let triples = extract("AuthService uses JwtToken to sign requests", "e2");
        assert!(triples.iter().any(|t| t.predicate == "uses"
            && t.subject == "AuthService"
            && t.object == "JwtToken"));
    }

    #[test]
    fn extracts_depends_on() {
        let triples = extract("UserController depends on UserRepository", "e3");
        let t = triples
            .iter()
            .find(|t| t.predicate == "depends_on")
            .unwrap();
        assert_eq!(t.subject, "UserController");
        assert_eq!(t.object, "UserRepository");
    }

    #[test]
    fn dedupes_repeats() {
        // Use ≥2-char identifiers so they survive the `subject.len() < 2`
        // filter; single letters are intentionally dropped as too vague.
        let triples = extract("Alpha calls Beta. Later, Alpha calls Beta again.", "e4");
        let calls: Vec<_> = triples.iter().filter(|t| t.predicate == "calls").collect();
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn skips_stopword_subjects() {
        let triples = extract("the user calls the function", "e5");
        // "user calls function" — both ends are stopwords, should drop.
        assert!(
            triples
                .iter()
                .all(|t| { !is_stopword(&t.subject) && !is_stopword(&t.object) })
        );
    }

    #[test]
    fn identifier_pair_scores_higher() {
        // Identifier-flavored pair (camelCase + SCREAMING) should outscore
        // a plain-English pair. Uses "uses" (not "used_by") to actually
        // match one of the regex patterns.
        let triples = extract(
            "verifyStripeSignature uses STRIPE_WEBHOOK_SECRET. \
             AuthService calls handler.",
            "e6",
        );
        assert!(
            !triples.is_empty(),
            "expected at least one extracted synapse"
        );
        let mut by_salience = triples.clone();
        by_salience.sort_by(|a, b| b.salience.partial_cmp(&a.salience).unwrap());
        let top = &by_salience[0];
        assert!(
            is_identifier_flavored(&top.subject) && is_identifier_flavored(&top.object),
            "top-scoring triple should be identifier-flavored on both sides; got {:?}",
            top
        );
    }

    #[test]
    fn empty_text_returns_empty() {
        assert!(extract("", "e7").is_empty());
        assert!(extract("   ", "e8").is_empty());
    }

    #[test]
    fn is_identifier_flavored_examples() {
        assert!(is_identifier_flavored("snake_case"));
        assert!(is_identifier_flavored("camelCase"));
        assert!(is_identifier_flavored("PascalCase"));
        assert!(is_identifier_flavored("a::b"));
        assert!(is_identifier_flavored("a.b"));
        assert!(!is_identifier_flavored("hello"));
        assert!(!is_identifier_flavored("HELLO"));
    }
}
