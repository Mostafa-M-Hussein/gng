//! Compose a short text "fingerprint" per symbol to feed into the embedder.
//!
//! Embedding raw code bodies is noisy — the body has boilerplate, whitespace,
//! imports, error handling. Intent lives in the signature, docstring, and call
//! graph. This module composes a tight string that captures what the symbol
//! *is for*, not how it's implemented.
//!
//! Format (one line per field):
//! ```
//! function authenticate_user(email: String, password: String) -> Result<User, AuthError>
//! docstring: Validates credentials and returns the user if valid.
//! calls: hash_password, lookup_user, issue_session
//! callers: login_handler, reset_password
//! file: src/auth/service.rs
//! ```
//!
//! Stable + deterministic so blake3(fingerprint) is a useful staleness marker.

use std::fmt::Write;

/// Inputs to the fingerprint. All fields optional — missing ones are skipped.
#[derive(Debug, Clone, Default)]
pub struct SymbolInput<'a> {
    pub kind: &'a str, // "function", "class", "method", ...
    pub name: &'a str,
    pub signature: Option<&'a str>,
    pub docstring: Option<&'a str>,
    pub calls: &'a [&'a str],
    pub callers: &'a [&'a str],
    pub file: Option<&'a str>,
}

/// Turn the inputs into a single string suitable for embedding.
///
/// Output is intentionally short (~200-500 chars). Longer fingerprints
/// dilute the vector — we want concentrated purpose, not a full dump.
pub fn compose(input: &SymbolInput<'_>) -> String {
    let mut out = String::with_capacity(256);

    // Line 1: kind + name + signature (the most informative line)
    let kind = if input.kind.is_empty() {
        "symbol"
    } else {
        input.kind
    };
    let _ = write!(out, "{} {}", kind, input.name);
    if let Some(sig) = input.signature {
        let _ = write!(out, " {}", sig.trim());
    }
    out.push('\n');

    // Docstring — preserve meaning, truncate hard at 240 chars.
    if let Some(doc) = input.docstring.filter(|d| !d.trim().is_empty()) {
        let cleaned = clean_docstring(doc);
        let truncated = truncate_chars(&cleaned, 240);
        let _ = writeln!(out, "docstring: {}", truncated);
    }

    // Calls — up to 8 most distinctive neighbors (join short).
    if !input.calls.is_empty() {
        let list = take_distinct(input.calls, 8).join(", ");
        if !list.is_empty() {
            let _ = writeln!(out, "calls: {}", list);
        }
    }

    // Callers — up to 6.
    if !input.callers.is_empty() {
        let list = take_distinct(input.callers, 6).join(", ");
        if !list.is_empty() {
            let _ = writeln!(out, "callers: {}", list);
        }
    }

    if let Some(f) = input.file {
        let _ = writeln!(out, "file: {}", f.trim_start_matches("./"));
    }

    out
}

fn clean_docstring(s: &str) -> String {
    // Collapse whitespace; strip common doc comment markers.
    s.replace("///", "")
        .replace("//", "")
        .replace("/*", "")
        .replace("*/", "")
        .replace("*", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

fn take_distinct<'a>(items: &'a [&'a str], limit: usize) -> Vec<&'a str> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(limit);
    for &item in items {
        if seen.insert(item) {
            out.push(item);
            if out.len() == limit {
                break;
            }
        }
    }
    out
}

/// blake3 hash of the composed string — used to detect staleness so we only
/// re-embed symbols whose fingerprint actually changed.
pub fn hash(fingerprint: &str) -> String {
    let h = blake3::hash(fingerprint.as_bytes());
    h.to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_fingerprint() {
        let fp = compose(&SymbolInput {
            kind: "function",
            name: "foo",
            ..Default::default()
        });
        assert_eq!(fp.trim(), "function foo");
    }

    #[test]
    fn full_fingerprint_includes_all_fields() {
        let fp = compose(&SymbolInput {
            kind: "function",
            name: "authenticate",
            signature: Some("(email: String, pw: String) -> Result<User, Err>"),
            docstring: Some("/// Validates credentials."),
            calls: &["hash_password", "lookup_user"],
            callers: &["login_handler"],
            file: Some("./src/auth.rs"),
        });
        assert!(fp.contains("function authenticate"));
        assert!(fp.contains("email: String"));
        assert!(fp.contains("docstring: Validates credentials."));
        assert!(fp.contains("calls: hash_password, lookup_user"));
        assert!(fp.contains("callers: login_handler"));
        assert!(fp.contains("file: src/auth.rs"));
    }

    #[test]
    fn docstring_truncated() {
        let long_doc: String = "x".repeat(400);
        let fp = compose(&SymbolInput {
            kind: "fn",
            name: "x",
            docstring: Some(&long_doc),
            ..Default::default()
        });
        let doc_line = fp.lines().find(|l| l.starts_with("docstring")).unwrap();
        assert!(doc_line.len() < 300);
        assert!(doc_line.ends_with('…'));
    }

    #[test]
    fn distinct_calls_deduped_and_capped() {
        let calls: Vec<&str> = vec!["a", "b", "a", "c", "b", "d"];
        let fp = compose(&SymbolInput {
            kind: "fn",
            name: "x",
            calls: &calls,
            ..Default::default()
        });
        let line = fp.lines().find(|l| l.starts_with("calls")).unwrap();
        assert_eq!(line, "calls: a, b, c, d");
    }

    #[test]
    fn hash_is_deterministic() {
        let fp = compose(&SymbolInput {
            kind: "fn",
            name: "x",
            ..Default::default()
        });
        assert_eq!(hash(&fp), hash(&fp));
    }

    #[test]
    fn hash_differs_on_change() {
        let a = compose(&SymbolInput {
            kind: "fn",
            name: "x",
            ..Default::default()
        });
        let b = compose(&SymbolInput {
            kind: "fn",
            name: "y",
            ..Default::default()
        });
        assert_ne!(hash(&a), hash(&b));
    }
}
