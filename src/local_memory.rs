//! Local fallback for code_memory when no MemOS is configured.
//!
//! Stores entries as JSONL under ~/.gng/memory/<project>.jsonl. Embeds each
//! entry text on save using the existing Ollama provider (same one
//! code_embed_index uses). On recall, embeds the query and ranks entries
//! by cosine similarity. Supports save / recall / list / delete.
//!
//! This exists so a fresh user with no GL_MEMOS_KEY and no self-hosted
//! MemOS can still use code_memory out of the box — needs only Ollama
//! running locally (`nomic-embed-text` or whatever GL_EMBED_MODEL
//! points at).
//!
//! NOTE: This is intentionally minimal. If the user has a key it falls
//! back to MemOS — see McpServer::tool_memory.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalMemoryEntry {
    pub id: String,
    pub text: String,
    pub tags: Vec<String>,
    pub created_at: String,
    pub project: String,
    /// Embedding vector. Empty if Ollama wasn't reachable at save time;
    /// the entry still works for keyword search.
    #[serde(default)]
    pub embedding: Vec<f32>,
    #[serde(default)]
    pub embedding_model: String,
    /// One of the canonical buckets in [`CATEGORIES`]. Empty on entries
    /// written before the categories feature shipped.
    #[serde(default)]
    pub category: String,
    /// Lifecycle status. Only meaningful when `category == "todo"`:
    ///   ""      — implicit "open" for new todos (and all non-todo entries)
    ///   "open"  — explicit open
    ///   "done"  — completed; entry stays for history
    #[serde(default)]
    pub status: String,
}

/// The fixed taxonomy of memory categories. Order matters — the first match
/// wins when validating user-supplied strings.
pub const CATEGORIES: &[&str] = &[
    "todo",
    "followup",
    "debug",
    "decision",
    "question",
    "gotcha",
    "session",
    "feedback",
    "project",
    "reference",
];

/// Normalize and validate a user-supplied category string. Returns the
/// canonical form (lowercase, trimmed) if it's one of [`CATEGORIES`];
/// returns `Err` otherwise.
pub fn normalize_category(raw: &str) -> Result<String> {
    let lc = raw.trim().to_ascii_lowercase();
    if CATEGORIES.contains(&lc.as_str()) {
        Ok(lc)
    } else {
        Err(anyhow!(
            "unknown category '{}' — pick one of: {}",
            raw,
            CATEGORIES.join(", ")
        ))
    }
}

/// LLM-backed classifier. Calls Ollama's `/api/generate` with a tight
/// system prompt that constrains the answer to one of [`CATEGORIES`].
/// Returns `None` on any failure (network, model unavailable, unparseable
/// reply, off-list answer) so the caller falls through to the heuristic.
/// The reason is reported on stderr rather than swallowed, so a stopped
/// daemon, a wrong `OLLAMA_URL` or an unpulled model is diagnosable instead
/// of silently degrading every save.
///
/// Honors the same env vars as the embedding path:
///   * `OLLAMA_URL`                — default `http://localhost:11434`
///   * `GL_OLLAMA_CHAT_MODEL`      — default `llama3.2:1b` (small + fast)
///   * `GL_DISABLE_LLM_CLASSIFY`   — when set to "1", skip the LLM call
///                                    entirely and return None.
pub fn ollama_classify(text: &str) -> Option<String> {
    if std::env::var("GL_DISABLE_LLM_CLASSIFY").as_deref() == Ok("1") {
        return None;
    }
    match ollama_classify_inner(text) {
        Ok(category) => Some(category),
        Err(e) => {
            report_classify_failure(&e);
            None
        }
    }
}

fn ollama_classify_inner(text: &str) -> Result<String> {
    let base = std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://localhost:11434".to_string());
    let model = std::env::var("GL_OLLAMA_CHAT_MODEL").unwrap_or_else(|_| "llama3.2:1b".to_string());
    let url = format!("{}/api/generate", base.trim_end_matches('/'));

    // Truncate long bodies so we don't blow the model's context for what's
    // essentially a one-line classification problem.
    let snippet: &str = crate::mcp::safe_prefix(text, 1000);
    let prompt = format!(
        "Classify the following note into exactly one of these categories: {}.\n\
         Reply with only the category name, lowercase, no punctuation, no explanation.\n\
         \n\
         Note: {}\n\
         \n\
         Category:",
        CATEGORIES.join(", "),
        snippet,
    );

    #[derive(serde::Serialize)]
    struct Req<'a> {
        model: &'a str,
        prompt: &'a str,
        stream: bool,
    }
    #[derive(serde::Deserialize)]
    struct Resp {
        #[serde(default)]
        response: String,
    }

    let body = Req {
        model: &model,
        prompt: &prompt,
        stream: false,
    };
    let resp = ureq::post(&url)
        .timeout(std::time::Duration::from_secs(8))
        .send_json(&body)
        .map_err(|e| describe_ureq_error(&url, &model, e))?;
    let parsed: Resp = resp
        .into_json()
        .map_err(|e| anyhow!("ollama classify ({url}): unreadable response body: {e}"))?;

    // Pull the first word out of the model's reply; bail if it's not one of
    // the canonical buckets. Small models sometimes wrap the answer in quotes
    // or trail punctuation — strip both.
    let first_word = parsed.response.split_whitespace().next().unwrap_or("");
    let cleaned: String = first_word
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase();
    if CATEGORIES.contains(&cleaned.as_str()) {
        Ok(cleaned)
    } else {
        Err(anyhow!(
            "ollama classify ({url}): model '{model}' replied {:?}, not one of: {}",
            crate::mcp::safe_prefix(parsed.response.trim(), 80),
            CATEGORIES.join(", ")
        ))
    }
}

/// Render a `ureq` failure with the detail that makes it actionable: the status
/// code *plus* the server's error body, or the transport error behind a
/// connection failure. A bare `.ok()?` hides all of that.
fn describe_ureq_error(url: &str, model: &str, err: ureq::Error) -> anyhow::Error {
    match err {
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            // Ollama reports failures as {"error": "..."}; fall back to the raw body.
            let detail = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| {
                    v.get("error")
                        .and_then(|m| m.as_str())
                        .map(|s| s.to_string())
                })
                .unwrap_or(body);
            let detail = crate::mcp::safe_prefix(detail.trim(), 300);
            let hint = if code == 404 {
                format!(" (model '{model}' may not be pulled — run `ollama pull {model}`)")
            } else {
                String::new()
            };
            if detail.is_empty() {
                anyhow!("ollama classify ({url}): HTTP {code}{hint}")
            } else {
                anyhow!("ollama classify ({url}): HTTP {code} — {detail}{hint}")
            }
        }
        ureq::Error::Transport(t) => {
            anyhow!(
                "ollama classify ({url}): {t} — is ollama running? (set OLLAMA_URL, or GL_DISABLE_LLM_CLASSIFY=1 to skip the LLM call)"
            )
        }
    }
}

/// Warn once per process so a missing Ollama does not spam every save; set
/// `GL_DEBUG_CLASSIFY=1` to see every failure.
fn report_classify_failure(err: &anyhow::Error) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let verbose = std::env::var("GL_DEBUG_CLASSIFY").as_deref() == Ok("1");
    if verbose || !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        // stderr only: stdout carries the MCP protocol stream.
        eprintln!("gng: auto-classify unavailable, using keyword rules — {err:#}");
    }
}

/// Heuristic auto-classifier — returns the most likely category for a
/// memory entry's text. Used when the caller didn't pass an explicit
/// `category` and the LLM classifier path isn't wired up (or is offline).
///
/// Order matters: rules are tried top-to-bottom and the first hit wins.
/// Buckets each have a small set of high-signal markers; everything that
/// doesn't match falls through to "session" (the generic recap bucket).
pub fn classify_text(text: &str) -> &'static str {
    let lc = text.to_ascii_lowercase();

    // question — explicit questions win over everything else. We check this
    // first because question-words like "should" appear in both todo and
    // question phrasing, and an explicit '?' is the strongest possible
    // signal that this is something unresolved rather than actionable.
    if lc
        .trim_end_matches(|c: char| !c.is_alphanumeric())
        .ends_with('?')
    {
        return "question";
    }

    // todo — imperative verbs and explicit todo markers.
    let todo_markers = [
        "todo:",
        "todo ",
        "[ ]",
        "[x]",
        "need to ",
        "must ",
        "remember to ",
        "don't forget",
        "next step",
        "follow up:",
    ];
    if todo_markers.iter().any(|m| lc.contains(m)) {
        return "todo";
    }

    // followup — parked threads, "waiting on", deferred items
    let followup_markers = [
        "waiting on",
        "blocked on",
        "blocked by",
        "deferred",
        "parked",
        "follow-up",
        "followup",
        "circle back",
        "revisit",
    ];
    if followup_markers.iter().any(|m| lc.contains(m)) {
        return "followup";
    }

    // debug — error / stack / crash / panic / bug investigation
    let debug_markers = [
        "error:",
        "panic",
        "stack trace",
        "stacktrace",
        "crash",
        "exception:",
        "traceback",
        "segfault",
        "deadlock",
        "race condition",
        "regression",
        "fails with",
        "broken:",
    ];
    if debug_markers.iter().any(|m| lc.contains(m)) {
        return "debug";
    }

    // bug-fix language is debug too
    if (lc.contains("bug") && (lc.contains("fix") || lc.contains("repro"))) || lc.contains("hotfix")
    {
        return "debug";
    }

    // gotcha — surprising / unexpected behaviour
    let gotcha_markers = [
        "gotcha",
        "surprising",
        "turns out",
        "actually ",
        "footgun",
        "caveat:",
        "pitfall",
        "weird:",
    ];
    if gotcha_markers.iter().any(|m| lc.contains(m)) {
        return "gotcha";
    }

    // question — unresolved questions without an explicit '?' (the
    // trailing-'?' branch already short-circuited above).
    let question_starters = [
        "why ",
        "how ",
        "what ",
        "should we ",
        "should i ",
        "is it ",
        "do we ",
    ];
    if question_starters
        .iter()
        .any(|m| lc.trim_start().starts_with(m))
    {
        return "question";
    }

    // decision — explicit decision language
    let decision_markers = [
        "decided",
        "decision:",
        "going with",
        "we'll use",
        "we will use",
        "chose ",
        "picked ",
        "opted for",
        "rationale:",
    ];
    if decision_markers.iter().any(|m| lc.contains(m)) {
        return "decision";
    }

    // feedback — user preference / rule statements
    let feedback_markers = [
        "user prefers",
        "user wants",
        "user asked",
        "preference:",
        "don't ",
        "stop ",
        "always ",
        "never ",
    ];
    if feedback_markers.iter().any(|m| lc.contains(m)) {
        return "feedback";
    }

    // reference — pointer to an external system
    let reference_markers = [
        "linear project",
        "jira ticket",
        "notion page",
        "slack channel",
        "grafana dashboard",
        "github issue",
        "https://",
        "docs at ",
    ];
    if reference_markers.iter().any(|m| lc.contains(m)) {
        return "reference";
    }

    // project — long-form initiative descriptions
    let project_markers = [
        "initiative",
        "roadmap",
        "milestone",
        "epic:",
        "stakeholder",
        "deadline:",
    ];
    if project_markers.iter().any(|m| lc.contains(m)) {
        return "project";
    }

    // Default — generic session recap.
    "session"
}

/// Resolve the JSONL path for a given project name.
pub fn memory_path(project: &str) -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("HOME not set"))?;
    let dir = home.join(".gng").join("memory");
    std::fs::create_dir_all(&dir)?;
    let safe: String = project
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok(dir.join(format!("{}.jsonl", safe)))
}

pub fn load_all(project: &str) -> Result<Vec<LocalMemoryEntry>> {
    let path = memory_path(project)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = std::fs::read_to_string(&path)?;
    let mut out = Vec::new();
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<LocalMemoryEntry>(line) {
            Ok(e) => out.push(e),
            Err(_) => continue,
        }
    }
    Ok(out)
}

pub fn append(project: &str, entry: &LocalMemoryEntry) -> Result<()> {
    let path = memory_path(project)?;
    let line = serde_json::to_string(entry)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    use std::io::Write;
    writeln!(f, "{}", line)?;
    Ok(())
}

/// Rewrite the file with the supplied entries (used for delete + update).
pub fn rewrite(project: &str, entries: &[LocalMemoryEntry]) -> Result<()> {
    let path = memory_path(project)?;
    let tmp = path.with_extension("jsonl.tmp");
    let mut buf = String::new();
    for e in entries {
        buf.push_str(&serde_json::to_string(e)?);
        buf.push('\n');
    }
    std::fs::write(&tmp, buf)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Cosine similarity for two equal-length vectors.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || b.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom == 0.0 { 0.0 } else { dot / denom }
}

/// Generate an ID from the current time + a short random tail.
pub fn new_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut tail = [0u8; 4];
    use rand_core::RngCore;
    rand_core::OsRng.fill_bytes(&mut tail);
    let tail_hex: String = tail.iter().map(|b| format!("{:02x}", b)).collect();
    format!("mem_{}_{}", secs, tail_hex)
}

/// Resolve the absolute file path users see in CLI / tool output.
pub fn display_path(project: &str) -> String {
    memory_path(project)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unset>".to_string())
}

/// Companion marker file written next to the JSONL after a successful one-time
/// graph import. Presence tells handlers_memory not to re-run the importer.
/// Users can delete this file to force a re-import (or after a schema reset).
pub fn graph_import_marker_path(project: &str) -> Result<PathBuf> {
    let p = memory_path(project)?;
    Ok(p.with_extension("graph_imported"))
}

pub fn is_graph_imported(project: &str) -> bool {
    graph_import_marker_path(project)
        .map(|p| p.exists())
        .unwrap_or(false)
}

pub fn mark_graph_imported(project: &str) -> Result<()> {
    let p = graph_import_marker_path(project)?;
    std::fs::write(&p, chrono::Utc::now().to_rfc3339())?;
    Ok(())
}

/// Extract symbol and file mentions from memory text for auto-linking.
///
/// Symbol mentions: any backtick-delimited identifier-like token, e.g. ``Foo``,
/// ``my_fn``, ``foo::bar`` (last segment kept), ``obj.method`` (rightmost kept).
/// File mentions: any double-bracketed `[[path]]` whose body contains `/`
/// or ends in a known source extension. The double-bracket convention is what
/// MEMORY.md already uses for cross-memory links — files reuse the same syntax.
///
/// Returns `(symbols, files)`. Either may be empty.
pub fn extract_mentions(text: &str) -> (Vec<String>, Vec<String>) {
    let mut symbols: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();

    // Backtick-delimited tokens. Avoid triple-backtick code fences by skipping
    // any run that is itself preceded/followed by another backtick.
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        // Skip triple-backtick code fences.
        if i + 2 < bytes.len() && bytes[i + 1] == b'`' && bytes[i + 2] == b'`' {
            i += 3;
            // Advance past the fence body to avoid grabbing tokens inside it.
            while i + 2 < bytes.len()
                && !(bytes[i] == b'`' && bytes[i + 1] == b'`' && bytes[i + 2] == b'`')
            {
                i += 1;
            }
            i = (i + 3).min(bytes.len());
            continue;
        }
        let start = i + 1;
        let mut end = start;
        while end < bytes.len() && bytes[end] != b'`' && bytes[end] != b'\n' {
            end += 1;
        }
        if end < bytes.len() && bytes[end] == b'`' {
            let raw = &text[start..end];
            if let Some(name) = canonicalize_symbol_token(raw) {
                symbols.push(name);
            }
            i = end + 1;
        } else {
            i = end;
        }
    }

    // [[bracket-bracket]] mentions — file path if it contains `/` or ends with
    // a source-file extension. Memory-to-memory links (no slash, no extension)
    // are intentionally left to the existing MEMORY.md / `code_memory` link
    // pathway; v0.1 only handles file mentions.
    for cap in double_bracket_re().captures_iter(text) {
        if let Some(m) = cap.get(1) {
            let body = m.as_str().trim();
            if body.contains('/') || has_source_ext(body) {
                files.push(body.to_string());
            }
        }
    }

    // Dedup while preserving first-seen order.
    let symbols = dedup_keep_order(symbols);
    let files = dedup_keep_order(files);
    (symbols, files)
}

fn canonicalize_symbol_token(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 128 {
        return None;
    }
    // Strip qualifier prefixes — keep the rightmost segment, which is what
    // the graph indexes by `name`.
    let tail = s
        .rsplit_once("::")
        .map(|(_, t)| t)
        .or_else(|| s.rsplit_once('.').map(|(_, t)| t))
        .unwrap_or(s)
        .trim();
    if tail.is_empty() {
        return None;
    }
    // Must look like an identifier: starts with letter/_, then word chars.
    let first = tail.chars().next()?;
    if !(first.is_alphabetic() || first == '_') {
        return None;
    }
    if !tail.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    // Filter out very common English words that match the identifier pattern.
    // Saves a lot of useless resolve-to-None lookups during import.
    const STOPWORDS: &[&str] = &[
        "a", "an", "and", "as", "at", "be", "by", "for", "if", "in", "is", "it", "no", "not", "of",
        "on", "or", "so", "the", "to", "up", "we", "you",
    ];
    if STOPWORDS.contains(&tail.to_ascii_lowercase().as_str()) {
        return None;
    }
    Some(tail.to_string())
}

fn has_source_ext(s: &str) -> bool {
    const EXTS: &[&str] = &[
        ".rs", ".ts", ".tsx", ".js", ".jsx", ".py", ".go", ".java", ".cs", ".rb", ".php", ".kt",
        ".swift", ".c", ".cc", ".cpp", ".h", ".hpp", ".md", ".astro", ".vue", ".svelte", ".yml",
        ".yaml", ".toml", ".json", ".sql",
    ];
    EXTS.iter().any(|e| s.ends_with(e))
}

fn dedup_keep_order(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        if seen.insert(it.clone()) {
            out.push(it);
        }
    }
    out
}

fn double_bracket_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\[\[([^\]\n]+)\]\]").unwrap())
}

/// Set, to the test's name, in the child process that runs that test alone.
#[cfg(test)]
const OWN_PROCESS: &str = "GNG_TEST_OWN_PROCESS";

/// `HOME`, `PATH` and the working directory are process-wide, so a test that
/// changes one breaks whichever tests happen to run beside it. Call this first:
/// `true` means run the body, `false` means a child process already ran it and
/// it passed.
#[cfg(test)]
pub fn in_own_process() -> bool {
    let thread = std::thread::current();
    let name = thread.name().expect("libtest names the test thread");
    if std::env::var(OWN_PROCESS).is_ok_and(|v| v == name) {
        return true;
    }
    let out = std::process::Command::new(std::env::current_exe().expect("test binary path"))
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(OWN_PROCESS, name)
        .output()
        .expect("spawn the test binary");
    let stdout = String::from_utf8_lossy(&out.stdout);
    // "1 passed" also catches a filter that matched nothing.
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{name} failed in its own process:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

/// Shared test-only lock for any test that mutates `HOME`. Tests in
/// multiple modules touch HOME via `dirs::home_dir()`, and `HOME` is
/// process-wide — they must serialize across modules, not just within
/// one. Use as: `let _g = home_lock();` at the top of the test body.
#[cfg(test)]
pub fn home_lock() -> std::sync::MutexGuard<'static, ()> {
    assert!(
        std::env::var_os(OWN_PROCESS).is_some(),
        "a test that changes HOME must start with `if !in_own_process() {{ return; }}`"
    );
    use std::sync::{Mutex, OnceLock};
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// RAII guard that restores `HOME` to its prior value on drop. Any test that
/// mutates the process-global `HOME` must hold one (alongside `home_lock()`),
/// so a tempdir path never leaks into later HOME-dependent tests (git/cozo).
#[cfg(test)]
pub struct HomeGuard(Option<String>);
#[cfg(test)]
impl Drop for HomeGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.0 {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
    }
}
/// Snapshot `HOME` now; restore it when the returned guard drops.
#[cfg(test)]
pub fn guard_home() -> HomeGuard {
    HomeGuard(std::env::var("HOME").ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- cosine ---

    #[test]
    fn cosine_identical_vectors_is_one() {
        let v = vec![1.0, 2.0, 3.0];
        let sim = cosine(&v, &v);
        assert!((sim - 1.0).abs() < 1e-6, "got {}", sim);
    }

    #[test]
    fn cosine_orthogonal_vectors_is_zero() {
        let a = vec![1.0, 0.0];
        let b = vec![0.0, 1.0];
        assert!((cosine(&a, &b)).abs() < 1e-6);
    }

    #[test]
    fn cosine_opposite_vectors_is_minus_one() {
        let a = vec![1.0, 0.0];
        let b = vec![-1.0, 0.0];
        assert!((cosine(&a, &b) + 1.0).abs() < 1e-6);
    }

    #[test]
    fn cosine_empty_vectors_returns_zero() {
        assert_eq!(cosine(&[], &[]), 0.0);
    }

    #[test]
    fn cosine_mismatched_lengths_returns_zero() {
        assert_eq!(cosine(&[1.0, 2.0], &[1.0]), 0.0);
    }

    #[test]
    fn cosine_zero_vector_returns_zero() {
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 2.0]), 0.0);
    }

    #[test]
    fn cosine_scaled_vector_is_still_one() {
        let a = vec![1.0, 2.0, 3.0];
        let b = vec![2.0, 4.0, 6.0]; // 2× scale
        assert!((cosine(&a, &b) - 1.0).abs() < 1e-6);
    }

    // --- new_id ---

    #[test]
    fn new_id_starts_with_mem_prefix() {
        assert!(new_id().starts_with("mem_"));
    }

    #[test]
    fn new_id_has_three_parts() {
        let id = new_id();
        let parts: Vec<&str> = id.splitn(3, '_').collect();
        assert_eq!(parts.len(), 3, "expected mem_<ts>_<hex>, got: {}", id);
    }

    #[test]
    fn new_id_timestamp_part_is_numeric() {
        let id = new_id();
        let ts_part = id.split('_').nth(1).unwrap_or("");
        assert!(
            ts_part.parse::<u64>().is_ok(),
            "timestamp '{}' not numeric",
            ts_part
        );
    }

    #[test]
    fn new_id_hex_part_is_8_chars() {
        let id = new_id();
        let hex_part = id.rsplit('_').next().unwrap_or("");
        assert_eq!(
            hex_part.len(),
            8,
            "hex tail '{}' should be 8 chars",
            hex_part
        );
    }

    #[test]
    fn new_id_is_unique() {
        let a = new_id();
        let b = new_id();
        // Extremely unlikely to collide (different random tail)
        assert_ne!(a, b);
    }

    // --- memory_path sanitization ---

    #[test]
    fn memory_path_sanitizes_slashes_to_underscore() {
        let path = memory_path("my/project").unwrap();
        let filename = path.file_name().unwrap().to_string_lossy();
        assert!(!filename.contains('/'), "slash not sanitized: {}", filename);
        assert!(filename.contains('_'));
    }

    #[test]
    fn memory_path_sanitizes_spaces() {
        let path = memory_path("my project").unwrap();
        let filename = path.file_name().unwrap().to_string_lossy();
        assert!(!filename.contains(' '), "space not sanitized: {}", filename);
    }

    #[test]
    fn memory_path_preserves_alphanumeric_and_dash() {
        let path = memory_path("my-project_123").unwrap();
        let filename = path.file_name().unwrap().to_string_lossy();
        assert!(filename.contains("my-project_123"));
    }

    #[test]
    fn memory_path_ends_with_jsonl() {
        let path = memory_path("testproject").unwrap();
        assert!(path.to_string_lossy().ends_with(".jsonl"));
    }

    // --- LocalMemoryEntry round-trip serialization ---

    #[test]
    fn entry_serializes_and_deserializes() {
        let entry = LocalMemoryEntry {
            id: "mem_123_abcd1234".to_string(),
            text: "some context".to_string(),
            tags: vec!["architecture".to_string()],
            created_at: "2026-05-11T12:00:00Z".to_string(),
            project: "gng_hotfix".to_string(),
            embedding: vec![0.1, 0.2, 0.3],
            embedding_model: "nomic-embed-text".to_string(),
            category: String::new(),
            status: String::new(),
        };
        let json = serde_json::to_string(&entry).unwrap();
        let back: LocalMemoryEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, entry.id);
        assert_eq!(back.text, entry.text);
        assert_eq!(back.tags, entry.tags);
        assert_eq!(back.project, entry.project);
    }

    #[test]
    fn entry_defaults_embedding_to_empty() {
        let json = r#"{"id":"x","text":"t","tags":[],"created_at":"","project":"p"}"#;
        let entry: LocalMemoryEntry = serde_json::from_str(json).unwrap();
        assert!(entry.embedding.is_empty());
        assert!(entry.embedding_model.is_empty());
    }

    // --- extract_mentions (Graph Memory v0.1) ---

    #[test]
    fn extract_mentions_single_backtick_symbol() {
        let (syms, files) = extract_mentions("see `LocalMemoryEntry` for the layout");
        assert_eq!(syms, vec!["LocalMemoryEntry".to_string()]);
        assert!(files.is_empty());
    }

    #[test]
    fn extract_mentions_strips_qualifiers() {
        let (syms, _) = extract_mentions("calls `mod::Type::method` and `obj.method2`");
        assert_eq!(syms, vec!["method".to_string(), "method2".to_string()]);
    }

    #[test]
    fn extract_mentions_skips_code_fences() {
        let body = "before\n```rust\n`not_a_symbol`\n```\nand `real_symbol` after";
        let (syms, _) = extract_mentions(body);
        assert_eq!(syms, vec!["real_symbol".to_string()]);
    }

    #[test]
    fn extract_mentions_files_need_slash_or_extension() {
        let (_, files) =
            extract_mentions("see [[src/local_memory.rs]] and [[README.md]] but not [[topic]]");
        assert_eq!(
            files,
            vec!["src/local_memory.rs".to_string(), "README.md".to_string()]
        );
    }

    #[test]
    fn extract_mentions_dedups() {
        let (syms, _) = extract_mentions("`Foo` and `Foo` and again `Foo`");
        assert_eq!(syms, vec!["Foo".to_string()]);
    }

    #[test]
    fn extract_mentions_rejects_stopwords_and_nonidents() {
        let (syms, _) = extract_mentions("look at `the` and `a` and `42abc`");
        assert!(syms.is_empty(), "got: {:?}", syms);
    }

    #[test]
    fn extract_mentions_caps_token_length() {
        let big = format!("`{}`", "a".repeat(200));
        let (syms, _) = extract_mentions(&big);
        assert!(syms.is_empty(), "200-char token must be rejected");
    }

    #[test]
    fn normalize_category_accepts_canonical_buckets() {
        assert_eq!(normalize_category("todo").unwrap(), "todo");
        assert_eq!(normalize_category("DEBUG").unwrap(), "debug");
        assert_eq!(normalize_category("  feedback  ").unwrap(), "feedback");
        for cat in CATEGORIES {
            assert!(normalize_category(cat).is_ok(), "{} should be valid", cat);
        }
    }

    #[test]
    fn normalize_category_rejects_unknown_strings() {
        assert!(normalize_category("urgent").is_err());
        assert!(normalize_category("").is_err());
        assert!(normalize_category("todo!").is_err());
    }

    #[test]
    fn classify_text_routes_imperative_to_todo() {
        assert_eq!(classify_text("TODO: ship the docs action"), "todo");
        assert_eq!(classify_text("need to follow up with Sam"), "todo");
        assert_eq!(classify_text("[ ] write the migration"), "todo");
        assert_eq!(classify_text("don't forget to bump the version"), "todo");
    }

    #[test]
    fn classify_text_routes_errors_to_debug() {
        assert_eq!(
            classify_text("Error: connection refused at startup"),
            "debug"
        );
        assert_eq!(classify_text("got a panic during boot"), "debug");
        assert_eq!(classify_text("stack trace points to the parser"), "debug");
        assert_eq!(classify_text("bug repro: open dashboard, click X"), "debug");
    }

    #[test]
    fn classify_text_routes_questions_to_question() {
        assert_eq!(
            classify_text("Why does the upload fail on Sundays?"),
            "question"
        );
        assert_eq!(classify_text("how do we cache this?"), "question");
        assert_eq!(
            classify_text("should we drop the legacy field?"),
            "question"
        );
    }

    #[test]
    fn classify_text_routes_decisions() {
        assert_eq!(
            classify_text("Decided: we'll use postgres for the queue"),
            "decision"
        );
        assert_eq!(classify_text("going with composite index"), "decision");
    }

    #[test]
    fn classify_text_routes_feedback() {
        assert_eq!(
            classify_text("user prefers terse responses over headers"),
            "feedback"
        );
        assert_eq!(
            classify_text("always pull --rebase before push"),
            "feedback"
        );
    }

    #[test]
    fn classify_text_routes_followup() {
        assert_eq!(classify_text("waiting on legal sign-off"), "followup");
        assert_eq!(classify_text("blocked on the npm release"), "followup");
    }

    #[test]
    fn classify_text_routes_gotcha() {
        assert_eq!(
            classify_text("Gotcha: cargo fmt drops the trailing comma"),
            "gotcha"
        );
        assert_eq!(classify_text("turns out the api caches per-IP"), "gotcha");
    }

    #[test]
    fn classify_text_routes_reference() {
        assert_eq!(
            classify_text("Linear project INGEST tracks pipeline bugs"),
            "reference"
        );
        assert_eq!(
            classify_text("see https://example.com/runbook"),
            "reference"
        );
    }

    #[test]
    fn classify_text_defaults_to_session() {
        assert_eq!(
            classify_text("shipped 4 commits, master at abc123"),
            "session"
        );
        assert_eq!(classify_text("ran the build, all green"), "session");
    }

    #[test]
    fn classify_text_picks_first_matching_rule() {
        // Imperative marker wins over an error marker further along.
        assert_eq!(classify_text("TODO: investigate panic in startup"), "todo");
    }

    #[test]
    fn ollama_classify_disabled_returns_none() {
        // The explicit kill-switch should never hit the network.
        unsafe {
            std::env::set_var("GL_DISABLE_LLM_CLASSIFY", "1");
        }
        let got = ollama_classify("Need to fix the auth flow");
        unsafe {
            std::env::remove_var("GL_DISABLE_LLM_CLASSIFY");
        }
        assert_eq!(got, None);
    }

    #[test]
    fn ollama_classify_unreachable_endpoint_returns_none() {
        // Point at an unreachable port and confirm the function returns
        // None rather than panicking or hanging. This is the contract
        // the save handler relies on for graceful-degradation: when
        // Ollama is offline, classify_text() always runs as the fallback.
        unsafe {
            std::env::set_var("OLLAMA_URL", "http://127.0.0.1:1");
            std::env::remove_var("GL_DISABLE_LLM_CLASSIFY");
        }
        let got = ollama_classify("Need to fix the auth flow");
        unsafe {
            std::env::remove_var("OLLAMA_URL");
        }
        assert_eq!(got, None);
    }

    fn status_err(code: u16, body: &str) -> ureq::Error {
        ureq::Error::Status(
            code,
            ureq::Response::new(code, "Error", body).expect("build response"),
        )
    }

    #[test]
    fn ureq_status_error_surfaces_the_server_error_body() {
        let msg = describe_ureq_error(
            "http://localhost:11434/api/generate",
            "llama3.2:1b",
            status_err(400, r#"{"error":"invalid options"}"#),
        )
        .to_string();
        assert!(msg.contains("HTTP 400"), "{msg}");
        assert!(msg.contains("invalid options"), "{msg}");
        assert!(msg.contains("http://localhost:11434/api/generate"), "{msg}");
    }

    #[test]
    fn ureq_404_hints_at_pulling_the_model() {
        let msg = describe_ureq_error(
            "http://localhost:11434/api/generate",
            "llama3.2:1b",
            status_err(404, r#"{"error":"model 'llama3.2:1b' not found"}"#),
        )
        .to_string();
        assert!(msg.contains("not found"), "{msg}");
        assert!(msg.contains("ollama pull llama3.2:1b"), "{msg}");
    }

    #[test]
    fn ureq_status_error_falls_back_to_raw_body_then_bare_code() {
        let raw = describe_ureq_error(
            "http://x/api/generate",
            "m",
            status_err(500, "upstream exploded"),
        )
        .to_string();
        assert!(raw.contains("upstream exploded"), "{raw}");

        let bare =
            describe_ureq_error("http://x/api/generate", "m", status_err(502, "")).to_string();
        assert!(bare.ends_with("HTTP 502"), "{bare}");
    }

    #[test]
    fn ureq_transport_error_names_the_connection_failure() {
        let err = ureq::post("http://127.0.0.1:1/api/generate")
            .timeout(std::time::Duration::from_secs(2))
            .send_json(serde_json::json!({}))
            .expect_err("port 1 should refuse the connection");
        let msg = describe_ureq_error("http://127.0.0.1:1/api/generate", "m", err).to_string();
        assert!(msg.contains("is ollama running?"), "{msg}");
        assert!(msg.contains("127.0.0.1:1"), "{msg}");
    }
}
