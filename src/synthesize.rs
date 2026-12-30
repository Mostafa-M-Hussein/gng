//! Biography synthesis pipeline — function, file, and module levels.
//!
//! ## Overview
//!
//! Three synthesis levels run in strict dependency order:
//!
//! 1. **Function** — one biography per code symbol (FUNCTION/METHOD/CLASS/STRUCT/…).
//!    Facts: kind, name, signature, callers, callees, file path.
//!
//! 2. **File** — one biography per indexed source file.
//!    Bottom-up: aggregates the element names + signatures from the file AND the
//!    already-synthesized function biographies for those elements.
//!
//! 3. **Module** — one biography per unique directory that contains indexed files.
//!    Bottom-up: aggregates the file biographies for all files under the directory.
//!
//! ## Hash propagation
//!
//! Every level computes a deterministic `bio_hash` over its input facts so the
//! pipeline can skip synthesis when nothing has changed:
//!
//! - Function hash: `blake3(fingerprint_string)`
//! - File hash:     `blake3(file_facts + sorted child fn bio_hashes)`
//! - Module hash:   `blake3(module_facts + sorted child file bio_hashes)`
//!
//! When a function biography changes its hash changes ⇒ the parent file's hash
//! changes ⇒ the parent module's hash changes ⇒ re-synthesis propagates upward.
//!
//! ## entity_id scheme
//!
//! | Level    | entity_id value    | Example                       |
//! |----------|--------------------|-------------------------------|
//! | function | symbol node id     | `"fn:authenticate_user"`      |
//! | file     | file path string   | `"src/auth/service.rs"`       |
//! | module   | directory path     | `"src/auth"`                  |
//!
//! ## Graceful-skip
//!
//! When no TextProvider is configured (`GL_TEXT_PROVIDER=none` or missing env),
//! every level silently skips synthesis — no panic, no hard error. The bio_hash
//! is still computed and stored so callers can detect staleness later.
//!
//! ## CLI
//!
//! `gng synthesize [--all | --dirty] [--path <dir>] [--level function|file|module|all]`
//! - `--all`   re-synthesize every entity (ignores stored hashes)
//! - `--dirty` only synthesize entities whose computed hash differs from stored hash (default)
//!
//! Levels run in dependency order regardless of the `--level` flag value.

use crate::backend::Store;
use crate::embeddings::{EmbeddingProvider, fingerprint};
use crate::llm::TextProvider;
use anyhow::Result;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

// ─────────────────────────────────────────────────────────────────────────────
// Public entry points
// ─────────────────────────────────────────────────────────────────────────────

/// Summary of a single synthesis run across all three levels.
#[derive(Debug, Default, Clone)]
pub struct SynthesisReport {
    pub functions_synthesized: usize,
    pub functions_skipped: usize,
    pub functions_failed: usize,
    pub files_synthesized: usize,
    pub files_skipped: usize,
    pub files_failed: usize,
    pub modules_synthesized: usize,
    pub modules_skipped: usize,
    pub modules_failed: usize,
}

impl std::fmt::Display for SynthesisReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "functions: {} synthesized, {} skipped, {} failed\n\
             files:     {} synthesized, {} skipped, {} failed\n\
             modules:   {} synthesized, {} skipped, {} failed",
            self.functions_synthesized,
            self.functions_skipped,
            self.functions_failed,
            self.files_synthesized,
            self.files_skipped,
            self.files_failed,
            self.modules_synthesized,
            self.modules_skipped,
            self.modules_failed,
        )
    }
}

/// The set of synthesis levels selected for a run. Levels always execute in
/// dependency order: function → file → module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SynthesisLevels {
    function: bool,
    file: bool,
    module: bool,
}

impl SynthesisLevels {
    /// Every level — the default for a full run.
    pub const fn all() -> Self {
        Self {
            function: true,
            file: true,
            module: true,
        }
    }

    /// Function level only. Currently only constructed by tests; ungate when a
    /// non-test caller needs to request a single level directly.
    #[cfg(test)]
    pub const fn functions() -> Self {
        Self {
            function: true,
            file: false,
            module: false,
        }
    }

    /// File level only. Test-only — see [`SynthesisLevels::functions`].
    #[cfg(test)]
    pub const fn files() -> Self {
        Self {
            function: false,
            file: true,
            module: false,
        }
    }

    /// Module level only. Test-only — see [`SynthesisLevels::functions`].
    #[cfg(test)]
    pub const fn modules() -> Self {
        Self {
            function: false,
            file: false,
            module: true,
        }
    }

    /// Parse a comma-separated level list. Tokens are trimmed and lowercased;
    /// `"all"` anywhere expands to every level. Returns `Err` on any unknown
    /// token or an empty/whitespace-only selection — the caller is expected to
    /// surface this as a hard error rather than silently synthesizing anything.
    pub fn parse(s: &str) -> Result<Self, String> {
        let mut levels = Self {
            function: false,
            file: false,
            module: false,
        };
        let mut any = false;
        for raw in s.split(',') {
            let tok = raw.trim().to_lowercase();
            if tok.is_empty() {
                continue;
            }
            any = true;
            match tok.as_str() {
                "all" => levels = Self::all(),
                "function" | "fn" => levels.function = true,
                "file" => levels.file = true,
                "module" | "mod" | "directory" | "dir" => levels.module = true,
                other => {
                    return Err(format!(
                        "unknown synthesis level '{}'; valid: function, file, module, all",
                        other
                    ));
                }
            }
        }
        if !any {
            return Err("no synthesis level specified".to_string());
        }
        Ok(levels)
    }

    fn includes_function(self) -> bool {
        self.function
    }

    fn includes_file(self) -> bool {
        self.file
    }

    fn includes_module(self) -> bool {
        self.module
    }
}

impl std::fmt::Display for SynthesisLevels {
    /// Canonical form: `"all"` when every level is set, otherwise a comma-joined
    /// list in dependency order, e.g. `"function,file"`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.function && self.file && self.module {
            return write!(f, "all");
        }
        let mut parts = Vec::new();
        if self.function {
            parts.push("function");
        }
        if self.file {
            parts.push("file");
        }
        if self.module {
            parts.push("module");
        }
        write!(f, "{}", parts.join(","))
    }
}

/// Run the full biography synthesis pipeline.
///
/// - `provider`: text generation provider; `None` → hash-only mode (no LLM calls,
///   biographies will be empty strings but hashes are computed and stored).
/// - `embed`: optional embedding provider; when `Some`, narrative vectors are
///   computed and stored after each biography is written. When `None` (or when
///   the provider is unreachable), biography is stored with an empty vector —
///   this is never fatal.
/// - `force`: when `true` re-synthesize every entity even if the stored hash
///   matches. When `false` skip entities whose hash is unchanged.
/// - `levels`: which levels to run (use `SynthesisLevels::all()` for the full run).
pub async fn run(
    store: &Store,
    provider: Option<Arc<dyn TextProvider>>,
    embed: Option<Arc<dyn EmbeddingProvider>>,
    force: bool,
    levels: SynthesisLevels,
) -> Result<SynthesisReport> {
    let mut report = SynthesisReport::default();

    if levels.includes_function() {
        synthesize_functions(
            store,
            provider.as_deref(),
            embed.as_deref(),
            force,
            &mut report,
        )
        .await?;
    }

    if levels.includes_file() {
        synthesize_files(
            store,
            provider.as_deref(),
            embed.as_deref(),
            force,
            &mut report,
        )
        .await?;
    }

    if levels.includes_module() {
        synthesize_modules(
            store,
            provider.as_deref(),
            embed.as_deref(),
            force,
            &mut report,
        )
        .await?;
    }

    Ok(report)
}

/// Bootstrapped dependencies for a biography synthesis run.
///
/// [`SynthesisContext::init`] resolves, from a project root and a level string,
/// everything a synthesis needs: the local Cozo store, the optional text
/// provider, and the optional embedding provider. Both providers degrade
/// gracefully — an unconfigured or unreachable provider becomes `None` rather
/// than aborting the call, so a run can still recompute and store hashes.
///
/// This keeps the dependency wiring in one testable place, separate from the CLI
/// orchestration in `run_synthesize` and from the pure pipeline in [`run`].
pub struct SynthesisContext {
    /// Local Cozo-backed store for the project.
    pub store: Store,
    /// Text generation provider, or `None` for hash-only mode.
    pub provider: Option<Arc<dyn TextProvider>>,
    /// Embedding provider, or `None` to store biographies without vectors.
    pub embed: Option<Arc<dyn EmbeddingProvider>>,
    /// Which levels the run will synthesize.
    pub levels: SynthesisLevels,
}

impl SynthesisContext {
    /// Build a synthesis context for `project_root`.
    ///
    /// Opens the project's Cozo store and constructs the text and embedding
    /// providers from environment configuration. `level_str` is parsed via
    /// [`SynthesisLevels::parse`] — an unknown or empty level selection is a
    /// hard error and aborts before any synthesis. Also returns an error when
    /// the store cannot be opened; provider construction never fails the call
    /// (it degrades to `None`).
    pub fn init(project_root: &Path, level_str: &str) -> Result<Self> {
        // Parse the level selection first — a bad level is a hard error and
        // must not open the store or do any work.
        let levels = SynthesisLevels::parse(level_str)
            .map_err(|e| anyhow::anyhow!("invalid --level: {}", e))?;

        // Open the local Cozo store for this project.
        let cozo_path = crate::backend::resolve_cozo_path(project_root);
        let cs = crate::cozo_store::CozoStore::new(&cozo_path)?;
        let store = Store::Cozo(cs);

        // Build text provider from env (graceful-skip on missing config).
        let provider = crate::llm::create_provider().unwrap_or(None);

        // Build embedding provider — graceful-skip when not configured.
        let embed = crate::embeddings::create_provider().ok();

        Ok(Self {
            store,
            provider,
            embed,
            levels,
        })
    }

    /// Run the synthesis pipeline with these dependencies.
    ///
    /// Consumes the providers and delegates to [`run`]. `force` re-synthesizes
    /// every entity even when its stored hash is unchanged.
    pub async fn run(self, force: bool) -> Result<SynthesisReport> {
        run(&self.store, self.provider, self.embed, force, self.levels).await
    }
}

/// Embed a biography text and return the f32 vector.
///
/// Returns an empty Vec when the provider is unavailable or fails — never
/// panics. The caller stores the empty slice, which is valid (no vector yet).
fn embed_bio_text(embed: Option<&dyn EmbeddingProvider>, text: &str) -> Vec<f32> {
    let Some(ep) = embed else {
        return Vec::new();
    };
    if text.is_empty() {
        return Vec::new();
    }
    match ep.embed(&[text]) {
        Ok(mut vecs) if !vecs.is_empty() => vecs.remove(0),
        Ok(_) => Vec::new(),
        Err(e) => {
            eprintln!("synthesize: embed failed (skipping vector): {}", e);
            Vec::new()
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Function-level synthesis (Phase 3)
// ─────────────────────────────────────────────────────────────────────────────

async fn synthesize_functions(
    store: &Store,
    provider: Option<&dyn TextProvider>,
    embed: Option<&dyn EmbeddingProvider>,
    force: bool,
    report: &mut SynthesisReport,
) -> Result<()> {
    let symbols = store.query_symbols_for_embedding().await?;
    if symbols.is_empty() {
        return Ok(());
    }

    for (id, name, kind, file, sig) in &symbols {
        let callers = store.get_callers(name).await.unwrap_or_default();
        let callees = store.get_callees(name).await.unwrap_or_default();

        let callers_ref: Vec<&str> = callers.iter().map(|s| s.as_str()).collect();
        let callees_ref: Vec<&str> = callees.iter().map(|s| s.as_str()).collect();

        let fp = fingerprint::compose(&fingerprint::SymbolInput {
            kind: kind.to_lowercase().as_str(),
            name,
            signature: if sig.is_empty() { None } else { Some(sig) },
            docstring: None,
            calls: &callees_ref,
            callers: &callers_ref,
            file: Some(file),
        });
        let bio_hash = fingerprint::hash(&fp);

        if !force
            && let Ok(Some(stored)) = store.get_biography_hash(id, "function").await
            && stored == bio_hash
        {
            report.functions_skipped += 1;
            continue;
        }

        let bio_text = match provider {
            None => String::new(),
            Some(p) => {
                let system = "You are a code documentation expert. Write a concise, precise \
                              one-to-three sentence biography of the given code symbol. Focus on \
                              purpose and role, not implementation details. Use plain prose.";
                let user = format!(
                    "Symbol: {} `{}` in `{}`\nSignature: {}\nCalls: {}\nCalled by: {}",
                    kind,
                    name,
                    file,
                    if sig.is_empty() { "(unknown)" } else { sig },
                    callees.join(", "),
                    callers.join(", "),
                );
                match p.generate(system, &user, 256) {
                    Ok(text) => text,
                    Err(e) => {
                        eprintln!("synthesize: fn `{}` generation failed: {}", name, e);
                        report.functions_failed += 1;
                        continue;
                    }
                }
            }
        };

        let model_id = provider.map(|p| p.model_id()).unwrap_or("none");

        // Gate: only embed if bio_text changed (non-empty) and we have a provider.
        // Empty text skips embedding even when embed is Some.
        let bio_vector = embed_bio_text(embed, &bio_text);

        match store
            .upsert_biography(id, "function", &bio_text, &bio_vector, &bio_hash, model_id)
            .await
        {
            Ok(()) => report.functions_synthesized += 1,
            Err(e) => {
                eprintln!("synthesize: fn `{}` upsert failed: {}", name, e);
                report.functions_failed += 1;
            }
        }
    }

    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// File-level synthesis (Phase 4)
// ─────────────────────────────────────────────────────────────────────────────

async fn synthesize_files(
    store: &Store,
    provider: Option<&dyn TextProvider>,
    embed: Option<&dyn EmbeddingProvider>,
    force: bool,
    report: &mut SynthesisReport,
) -> Result<()> {
    // Collect all indexed files.
    let files = store.get_indexed_files().await?;
    if files.is_empty() {
        return Ok(());
    }

    // Pre-fetch all symbols once — used to build per-file member lists.
    let all_symbols = store
        .query_symbols_for_embedding()
        .await
        .unwrap_or_default();
    // Map file_path → Vec<(id, name, kind, sig)>
    let mut file_to_symbols: HashMap<String, Vec<(String, String, String, String)>> =
        HashMap::new();
    for (id, name, kind, file, sig) in &all_symbols {
        file_to_symbols.entry(file.clone()).or_default().push((
            id.clone(),
            name.clone(),
            kind.clone(),
            sig.clone(),
        ));
    }

    for file_path in &files {
        let members = file_to_symbols.get(file_path).cloned().unwrap_or_default();

        // Collect existing function bio hashes for each member — these feed
        // into the file's own hash so changes propagate upward.
        let mut child_hashes: Vec<String> = Vec::with_capacity(members.len());
        let mut member_bios: Vec<(String, String)> = Vec::new(); // (name, bio_text)
        for (sym_id, sym_name, _kind, _sig) in &members {
            if let Ok(Some(h)) = store.get_biography_hash(sym_id, "function").await {
                child_hashes.push(h.clone());
                // Optionally include bio_text for richer file prompt.
                if let Ok(Some(bio)) = store.get_biography(sym_id, "function").await
                    && !bio.bio_text.is_empty()
                {
                    member_bios.push((sym_name.clone(), bio.bio_text.clone()));
                }
            }
        }

        // Build the file's own fact string.
        let fact_string = build_file_facts(file_path, &members);

        // Compute the composite hash: own facts + sorted child hashes.
        let bio_hash = compute_composite_hash(&fact_string, &child_hashes);

        if !force
            && let Ok(Some(stored)) = store.get_biography_hash(file_path, "file").await
            && stored == bio_hash
        {
            report.files_skipped += 1;
            continue;
        }

        let bio_text = match provider {
            None => String::new(),
            Some(p) => {
                let system = "You are a code documentation expert. Write a concise one-to-three \
                              sentence biography of the given source file. Describe its purpose \
                              and responsibilities. Use plain prose.";
                let member_names: Vec<&str> =
                    members.iter().map(|(_, n, _, _)| n.as_str()).collect();
                let bio_summaries: Vec<String> = member_bios
                    .iter()
                    .take(6)
                    .map(|(n, t)| format!("- {}: {}", n, first_sentence(t)))
                    .collect();
                let user = format!(
                    "File: {}\nMembers ({}): {}\nFunction summaries:\n{}",
                    file_path,
                    member_names.len(),
                    member_names.join(", "),
                    if bio_summaries.is_empty() {
                        "(none synthesized yet)".to_string()
                    } else {
                        bio_summaries.join("\n")
                    }
                );
                match p.generate(system, &user, 256) {
                    Ok(text) => text,
                    Err(e) => {
                        eprintln!("synthesize: file `{}` generation failed: {}", file_path, e);
                        report.files_failed += 1;
                        continue;
                    }
                }
            }
        };

        let model_id = provider.map(|p| p.model_id()).unwrap_or("none");
        let bio_vector = embed_bio_text(embed, &bio_text);
        match store
            .upsert_biography(
                file_path,
                "file",
                &bio_text,
                &bio_vector,
                &bio_hash,
                model_id,
            )
            .await
        {
            Ok(()) => report.files_synthesized += 1,
            Err(e) => {
                eprintln!("synthesize: file `{}` upsert failed: {}", file_path, e);
                report.files_failed += 1;
            }
        }
    }

    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Module-level synthesis (Phase 4)
// ─────────────────────────────────────────────────────────────────────────────

async fn synthesize_modules(
    store: &Store,
    provider: Option<&dyn TextProvider>,
    embed: Option<&dyn EmbeddingProvider>,
    force: bool,
    report: &mut SynthesisReport,
) -> Result<()> {
    let files = store.get_indexed_files().await?;
    if files.is_empty() {
        return Ok(());
    }

    // Group files by their parent directory (module = directory).
    let mut dir_to_files: HashMap<String, Vec<String>> = HashMap::new();
    for file_path in &files {
        let dir = parent_dir(file_path);
        dir_to_files.entry(dir).or_default().push(file_path.clone());
    }

    // Sort directories for deterministic ordering.
    let mut dirs: Vec<String> = dir_to_files.keys().cloned().collect();
    dirs.sort();

    for dir_path in &dirs {
        let dir_files = dir_to_files.get(dir_path).unwrap();

        // Collect existing file bio hashes for each member file.
        let mut child_hashes: Vec<String> = Vec::with_capacity(dir_files.len());
        let mut file_bios: Vec<(String, String)> = Vec::new(); // (file_path, bio_text)
        for fp in dir_files {
            if let Ok(Some(h)) = store.get_biography_hash(fp, "file").await {
                child_hashes.push(h.clone());
                if let Ok(Some(bio)) = store.get_biography(fp, "file").await
                    && !bio.bio_text.is_empty()
                {
                    file_bios.push((fp.clone(), bio.bio_text.clone()));
                }
            }
        }

        // Build the module's own fact string.
        let fact_string = build_module_facts(dir_path, dir_files);

        // Composite hash: own facts + sorted child file hashes.
        let bio_hash = compute_composite_hash(&fact_string, &child_hashes);

        if !force
            && let Ok(Some(stored)) = store.get_biography_hash(dir_path, "module").await
            && stored == bio_hash
        {
            report.modules_skipped += 1;
            continue;
        }

        let bio_text = match provider {
            None => String::new(),
            Some(p) => {
                let system = "You are a code documentation expert. Write a concise one-to-three \
                              sentence biography of the given code module (directory). Describe \
                              its role in the overall system. Use plain prose.";
                let bio_summaries: Vec<String> = file_bios
                    .iter()
                    .take(6)
                    .map(|(fp, t)| format!("- {}: {}", fp, first_sentence(t)))
                    .collect();
                let user = format!(
                    "Module directory: {}\nFiles ({}): {}\nFile summaries:\n{}",
                    dir_path,
                    dir_files.len(),
                    dir_files.join(", "),
                    if bio_summaries.is_empty() {
                        "(none synthesized yet)".to_string()
                    } else {
                        bio_summaries.join("\n")
                    }
                );
                match p.generate(system, &user, 256) {
                    Ok(text) => text,
                    Err(e) => {
                        eprintln!("synthesize: module `{}` generation failed: {}", dir_path, e);
                        report.modules_failed += 1;
                        continue;
                    }
                }
            }
        };

        let model_id = provider.map(|p| p.model_id()).unwrap_or("none");
        let bio_vector = embed_bio_text(embed, &bio_text);
        match store
            .upsert_biography(
                dir_path,
                "module",
                &bio_text,
                &bio_vector,
                &bio_hash,
                model_id,
            )
            .await
        {
            Ok(()) => report.modules_synthesized += 1,
            Err(e) => {
                eprintln!("synthesize: module `{}` upsert failed: {}", dir_path, e);
                report.modules_failed += 1;
            }
        }
    }

    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Hash helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Build a deterministic fact string for a file entity.
///
/// Format:
/// ```text
/// file src/auth/service.rs
/// members: authenticate_user, hash_password, lookup_user
/// kinds: FUNCTION, FUNCTION, FUNCTION
/// ```
fn build_file_facts(file_path: &str, members: &[(String, String, String, String)]) -> String {
    let mut names: Vec<&str> = members.iter().map(|(_, n, _, _)| n.as_str()).collect();
    names.sort_unstable();
    let mut kinds: Vec<&str> = members.iter().map(|(_, _, k, _)| k.as_str()).collect();
    kinds.sort_unstable();
    format!(
        "file {}\nmembers: {}\nkinds: {}",
        file_path,
        names.join(", "),
        kinds.join(", ")
    )
}

/// Build a deterministic fact string for a module entity.
fn build_module_facts(dir_path: &str, files: &[String]) -> String {
    let mut sorted = files.to_vec();
    sorted.sort();
    format!("module {}\nfiles: {}", dir_path, sorted.join(", "))
}

/// Compute the composite bio_hash for a file or module:
/// `blake3(own_facts + "\n" + sorted_child_hashes.join(","))`
///
/// Sorting the child hashes makes the result independent of member ordering.
fn compute_composite_hash(own_facts: &str, child_hashes: &[String]) -> String {
    let mut sorted = child_hashes.to_vec();
    sorted.sort();
    let input = format!("{}\nchildren: {}", own_facts, sorted.join(","));
    fingerprint::hash(&input)
}

/// Extract the parent directory of a file path, normalizing to a consistent
/// string. Falls back to `"."` for top-level files with no directory component.
fn parent_dir(file_path: &str) -> String {
    // Use std::path for cross-platform correctness.
    let p = std::path::Path::new(file_path);
    match p.parent() {
        Some(parent) if parent != std::path::Path::new("") => {
            parent.to_str().unwrap_or(".").to_string()
        }
        _ => ".".to_string(),
    }
}

/// Return the first sentence of a text string (up to first `.`, `!`, or `?`).
/// Falls back to the first 120 characters if no sentence boundary is found.
fn first_sentence(text: &str) -> &str {
    let end = text
        .find(['.', '!', '?'])
        .map(|i| i + 1)
        .unwrap_or_else(|| {
            text.char_indices()
                .take(120)
                .last()
                .map(|(i, c)| i + c.len_utf8())
                .unwrap_or(text.len())
        });
    text[..end.min(text.len())].trim_end()
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Store;
    use crate::cozo_store::CozoStore;
    use crate::graph::{EdgeRelation, GraphChanges, GraphEdge, GraphNode};
    use crate::llm::mock::MockTextProvider;

    // ── helpers ──────────────────────────────────────────────────────────────

    fn make_store_with_nodes() -> Store {
        let cs = CozoStore::new_in_memory().unwrap();
        let nodes = vec![
            GraphNode {
                id: "fn:foo".to_string(),
                name: "foo".to_string(),
                kind: "FUNCTION".to_string(),
                file_path: "src/a.rs".to_string(),
                start_line: 1,
                end_line: 10,
                start_col: 0,
                end_col: 0,
                signature: Some("() -> ()".to_string()),
                return_type: None,
                decorators: vec![],
                framework_role: None,
            },
            GraphNode {
                id: "fn:bar".to_string(),
                name: "bar".to_string(),
                kind: "FUNCTION".to_string(),
                file_path: "src/a.rs".to_string(),
                start_line: 12,
                end_line: 20,
                start_col: 0,
                end_col: 0,
                signature: Some("(x: i32) -> i32".to_string()),
                return_type: None,
                decorators: vec![],
                framework_role: None,
            },
            GraphNode {
                id: "fn:baz".to_string(),
                name: "baz".to_string(),
                kind: "FUNCTION".to_string(),
                file_path: "src/b.rs".to_string(),
                start_line: 1,
                end_line: 5,
                start_col: 0,
                end_col: 0,
                signature: None,
                return_type: None,
                decorators: vec![],
                framework_role: None,
            },
        ];
        let changes = GraphChanges {
            nodes,
            edges: vec![GraphEdge {
                source_id: "fn:foo".to_string(),
                target_id: "fn:bar".to_string(),
                relation: EdgeRelation::Calls,
                target_name: Some("bar".to_string()),
                call_line: 5,
            }],
            file_path: "src/a.rs".to_string(),
        };
        cs.apply_changes(&changes).unwrap();
        // Also insert baz separately.
        let changes_b = GraphChanges {
            nodes: vec![],
            edges: vec![],
            file_path: "src/b.rs".to_string(),
        };
        cs.apply_changes(&changes_b).unwrap();
        Store::Cozo(cs)
    }

    // ── hash helpers ─────────────────────────────────────────────────────────

    #[test]
    fn compute_composite_hash_is_deterministic() {
        let h1 = compute_composite_hash(
            "file src/a.rs\nmembers: foo, bar",
            &["abc".to_string(), "def".to_string()],
        );
        let h2 = compute_composite_hash(
            "file src/a.rs\nmembers: foo, bar",
            &["def".to_string(), "abc".to_string()],
        );
        // Order of child hashes should NOT matter — both produce the same hash.
        assert_eq!(h1, h2, "hash must be order-independent");
    }

    #[test]
    fn compute_composite_hash_changes_when_child_changes() {
        let h1 = compute_composite_hash("file src/a.rs\nmembers: foo", &["old_hash".to_string()]);
        let h2 = compute_composite_hash("file src/a.rs\nmembers: foo", &["new_hash".to_string()]);
        assert_ne!(h1, h2, "changing a child hash must change the file hash");
    }

    #[test]
    fn compute_composite_hash_changes_when_facts_change() {
        let h1 = compute_composite_hash("file src/a.rs\nmembers: foo", &["h1".to_string()]);
        let h2 = compute_composite_hash("file src/a.rs\nmembers: foo, bar", &["h1".to_string()]);
        assert_ne!(h1, h2, "adding a member must change the file hash");
    }

    #[test]
    fn parent_dir_returns_directory() {
        assert_eq!(parent_dir("src/auth/service.rs"), "src/auth");
        assert_eq!(parent_dir("src/main.rs"), "src");
        assert_eq!(parent_dir("main.rs"), ".");
        assert_eq!(parent_dir("a/b/c/d.rs"), "a/b/c");
    }

    #[test]
    fn first_sentence_extracts_sentence() {
        assert_eq!(first_sentence("Hello world. Rest."), "Hello world.");
        assert_eq!(first_sentence("No punctuation here"), "No punctuation here");
        assert_eq!(first_sentence("Short!"), "Short!");
    }

    #[test]
    fn build_file_facts_is_deterministic() {
        let members = vec![
            (
                "id1".to_string(),
                "bar".to_string(),
                "FUNCTION".to_string(),
                "".to_string(),
            ),
            (
                "id2".to_string(),
                "foo".to_string(),
                "FUNCTION".to_string(),
                "".to_string(),
            ),
        ];
        let f1 = build_file_facts("src/a.rs", &members);
        // Same members in reverse order.
        let members_rev = vec![
            (
                "id2".to_string(),
                "foo".to_string(),
                "FUNCTION".to_string(),
                "".to_string(),
            ),
            (
                "id1".to_string(),
                "bar".to_string(),
                "FUNCTION".to_string(),
                "".to_string(),
            ),
        ];
        let f2 = build_file_facts("src/a.rs", &members_rev);
        assert_eq!(f1, f2, "build_file_facts must be order-independent");
    }

    // ── function synthesis ───────────────────────────────────────────────────

    #[tokio::test]
    async fn function_synthesis_with_mock_provider() {
        let store = make_store_with_nodes();
        let provider: Arc<dyn TextProvider> =
            Arc::new(MockTextProvider::new("This function does things."));
        let report = run(
            &store,
            Some(provider),
            None,
            false,
            SynthesisLevels::functions(),
        )
        .await
        .unwrap();
        assert!(
            report.functions_synthesized >= 2,
            "expected at least 2 functions synthesized"
        );
        assert_eq!(report.functions_failed, 0);

        // Verify biography was stored.
        let bio = store
            .get_biography("fn:foo", "function")
            .await
            .unwrap()
            .expect("biography for fn:foo should exist");
        assert_eq!(bio.bio_text, "This function does things.");
        assert!(!bio.bio_hash.is_empty());
    }

    #[tokio::test]
    async fn function_synthesis_skip_gate_works() {
        let store = make_store_with_nodes();
        let provider: Arc<dyn TextProvider> = Arc::new(MockTextProvider::new("Bio text."));

        // First run — synthesizes everything.
        let r1 = run(
            &store,
            Some(provider.clone()),
            None,
            false,
            SynthesisLevels::functions(),
        )
        .await
        .unwrap();
        let total1 = r1.functions_synthesized;
        assert!(total1 > 0, "first run should synthesize some functions");

        // Second run — hashes unchanged → everything skipped.
        let r2 = run(
            &store,
            Some(provider),
            None,
            false,
            SynthesisLevels::functions(),
        )
        .await
        .unwrap();
        assert_eq!(
            r2.functions_synthesized, 0,
            "second run should skip unchanged functions"
        );
        assert_eq!(r2.functions_skipped, total1);
    }

    #[tokio::test]
    async fn function_synthesis_force_resynthesizes() {
        let store = make_store_with_nodes();
        let provider: Arc<dyn TextProvider> = Arc::new(MockTextProvider::new("Bio text."));

        let r1 = run(
            &store,
            Some(provider.clone()),
            None,
            false,
            SynthesisLevels::functions(),
        )
        .await
        .unwrap();
        let total = r1.functions_synthesized;

        let r2 = run(
            &store,
            Some(provider),
            None,
            true,
            SynthesisLevels::functions(),
        )
        .await
        .unwrap();
        assert_eq!(
            r2.functions_synthesized, total,
            "force should re-synthesize all"
        );
        assert_eq!(r2.functions_skipped, 0);
    }

    #[tokio::test]
    async fn function_synthesis_no_provider_stores_empty_bio() {
        let store = make_store_with_nodes();
        let report = run(&store, None, None, false, SynthesisLevels::functions())
            .await
            .unwrap();
        assert!(
            report.functions_synthesized > 0,
            "hash-only mode must store entries"
        );
        assert_eq!(report.functions_failed, 0);

        let bio = store
            .get_biography("fn:foo", "function")
            .await
            .unwrap()
            .expect("entry should exist even in hash-only mode");
        assert!(
            bio.bio_text.is_empty(),
            "bio_text should be empty in hash-only mode"
        );
        assert!(!bio.bio_hash.is_empty(), "bio_hash must still be computed");
    }

    // ── file synthesis ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn file_synthesis_creates_biography() {
        let store = make_store_with_nodes();
        let provider: Arc<dyn TextProvider> =
            Arc::new(MockTextProvider::new("This file handles authentication."));

        // Run all levels.
        let report = run(&store, Some(provider), None, false, SynthesisLevels::all())
            .await
            .unwrap();
        assert!(
            report.files_synthesized >= 1,
            "expected at least one file biography"
        );
        assert_eq!(report.files_failed, 0);

        let bio = store
            .get_biography("src/a.rs", "file")
            .await
            .unwrap()
            .expect("file biography for src/a.rs should exist");
        assert_eq!(bio.bio_text, "This file handles authentication.");
        assert!(!bio.bio_hash.is_empty());
    }

    #[tokio::test]
    async fn file_hash_includes_child_function_hashes() {
        let store = make_store_with_nodes();

        // Step 1: synthesize functions (hash-only mode).
        run(&store, None, None, false, SynthesisLevels::functions())
            .await
            .unwrap();

        // Grab the function bio hash before we change it.
        let fn_hash_before = store
            .get_biography_hash("fn:foo", "function")
            .await
            .unwrap()
            .expect("fn:foo hash should exist");

        // Step 2: synthesize files (hash-only mode).
        run(&store, None, None, false, SynthesisLevels::files())
            .await
            .unwrap();
        let file_hash_before = store
            .get_biography_hash("src/a.rs", "file")
            .await
            .unwrap()
            .expect("file hash should exist");

        // Step 3: manually overwrite the function biography with a different hash.
        store
            .upsert_biography("fn:foo", "function", "updated", &[], "NEW_HASH_XYZ", "test")
            .await
            .unwrap();

        // Step 4: force re-synthesize the file. Its hash must change because a
        // child hash changed.
        run(&store, None, None, true, SynthesisLevels::files())
            .await
            .unwrap();
        let file_hash_after = store
            .get_biography_hash("src/a.rs", "file")
            .await
            .unwrap()
            .expect("file hash should exist after re-synthesis");

        // The function hash changed → the file hash must be different.
        assert_ne!(fn_hash_before, "NEW_HASH_XYZ");
        assert_ne!(
            file_hash_before, file_hash_after,
            "file hash must change when a child function hash changes"
        );
    }

    #[tokio::test]
    async fn file_skip_gate_works() {
        let store = make_store_with_nodes();
        let provider: Arc<dyn TextProvider> = Arc::new(MockTextProvider::new("File bio."));

        let r1 = run(
            &store,
            Some(provider.clone()),
            None,
            false,
            SynthesisLevels::all(),
        )
        .await
        .unwrap();
        let files_synthesized = r1.files_synthesized;
        assert!(files_synthesized > 0);

        // Second pass: nothing changed → all skipped.
        let r2 = run(&store, Some(provider), None, false, SynthesisLevels::all())
            .await
            .unwrap();
        assert_eq!(
            r2.files_synthesized, 0,
            "second run should skip unchanged files"
        );
        assert_eq!(r2.files_skipped, files_synthesized);
    }

    // ── module synthesis ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn module_synthesis_creates_biography() {
        let store = make_store_with_nodes();
        let provider: Arc<dyn TextProvider> =
            Arc::new(MockTextProvider::new("The src module does things."));

        let report = run(&store, Some(provider), None, false, SynthesisLevels::all())
            .await
            .unwrap();
        assert!(
            report.modules_synthesized >= 1,
            "expected at least one module biography"
        );
        assert_eq!(report.modules_failed, 0);

        // All files live under "src" → module entity_id is "src".
        let bio = store
            .get_biography("src", "module")
            .await
            .unwrap()
            .expect("module biography for 'src' should exist");
        assert_eq!(bio.bio_text, "The src module does things.");
        assert!(!bio.bio_hash.is_empty());
    }

    #[tokio::test]
    async fn module_hash_propagates_from_file_hash_change() {
        let store = make_store_with_nodes();

        // Synthesize all levels (hash-only, no LLM).
        run(&store, None, None, false, SynthesisLevels::all())
            .await
            .unwrap();

        let module_hash_before = store
            .get_biography_hash("src", "module")
            .await
            .unwrap()
            .expect("module hash should exist");

        // Manually update one file's biography to simulate a change.
        store
            .upsert_biography(
                "src/a.rs",
                "file",
                "changed",
                &[],
                "CHANGED_FILE_HASH",
                "test",
            )
            .await
            .unwrap();

        // Re-synthesize modules only (force).
        run(&store, None, None, true, SynthesisLevels::modules())
            .await
            .unwrap();

        let module_hash_after = store
            .get_biography_hash("src", "module")
            .await
            .unwrap()
            .expect("module hash should exist after re-synthesis");

        assert_ne!(
            module_hash_before, module_hash_after,
            "module hash must change when a child file hash changes"
        );
    }

    #[tokio::test]
    async fn module_skip_gate_works() {
        let store = make_store_with_nodes();
        let provider: Arc<dyn TextProvider> = Arc::new(MockTextProvider::new("Module bio."));

        let r1 = run(
            &store,
            Some(provider.clone()),
            None,
            false,
            SynthesisLevels::all(),
        )
        .await
        .unwrap();
        let mods_synthesized = r1.modules_synthesized;
        assert!(mods_synthesized > 0);

        let r2 = run(&store, Some(provider), None, false, SynthesisLevels::all())
            .await
            .unwrap();
        assert_eq!(
            r2.modules_synthesized, 0,
            "second run should skip unchanged modules"
        );
        assert_eq!(r2.modules_skipped, mods_synthesized);
    }

    // ── level isolation ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn level_isolation_function_only() {
        let store = make_store_with_nodes();
        let provider: Arc<dyn TextProvider> = Arc::new(MockTextProvider::new("bio"));

        let report = run(
            &store,
            Some(provider),
            None,
            false,
            SynthesisLevels::functions(),
        )
        .await
        .unwrap();

        // Files and modules must not have been touched.
        assert_eq!(report.files_synthesized, 0);
        assert_eq!(report.modules_synthesized, 0);
    }

    #[tokio::test]
    async fn level_isolation_file_only() {
        let store = make_store_with_nodes();
        let provider: Arc<dyn TextProvider> = Arc::new(MockTextProvider::new("bio"));

        let report = run(
            &store,
            Some(provider),
            None,
            false,
            SynthesisLevels::files(),
        )
        .await
        .unwrap();

        assert_eq!(report.functions_synthesized, 0);
        assert_eq!(report.modules_synthesized, 0);
    }

    #[tokio::test]
    async fn level_isolation_module_only() {
        let store = make_store_with_nodes();
        let provider: Arc<dyn TextProvider> = Arc::new(MockTextProvider::new("bio"));

        let report = run(
            &store,
            Some(provider),
            None,
            false,
            SynthesisLevels::modules(),
        )
        .await
        .unwrap();

        assert_eq!(report.functions_synthesized, 0);
        assert_eq!(report.files_synthesized, 0);
    }

    // ── SynthesisLevels::parse ───────────────────────────────────────────────

    #[test]
    fn synthesis_levels_parse() {
        // Single levels and aliases.
        assert_eq!(
            SynthesisLevels::parse("function"),
            Ok(SynthesisLevels::functions())
        );
        assert_eq!(
            SynthesisLevels::parse("fn"),
            Ok(SynthesisLevels::functions())
        );
        assert_eq!(SynthesisLevels::parse("file"), Ok(SynthesisLevels::files()));
        assert_eq!(
            SynthesisLevels::parse("module"),
            Ok(SynthesisLevels::modules())
        );
        assert_eq!(
            SynthesisLevels::parse("mod"),
            Ok(SynthesisLevels::modules())
        );
        assert_eq!(
            SynthesisLevels::parse("directory"),
            Ok(SynthesisLevels::modules())
        );
        assert_eq!(
            SynthesisLevels::parse("dir"),
            Ok(SynthesisLevels::modules())
        );

        // `all` expands to every level.
        assert_eq!(SynthesisLevels::parse("all"), Ok(SynthesisLevels::all()));

        // Combination: function + file, but not module.
        let fn_file = SynthesisLevels::parse("function,file").unwrap();
        assert!(fn_file.includes_function());
        assert!(fn_file.includes_file());
        assert!(!fn_file.includes_module());

        // Whitespace tolerance and order-independence.
        assert_eq!(
            SynthesisLevels::parse(" function , file "),
            SynthesisLevels::parse("file,function")
        );

        // `all` combined with another token is still all.
        assert_eq!(
            SynthesisLevels::parse("function,all"),
            Ok(SynthesisLevels::all())
        );

        // Unknown token → Err, whether alone or alongside valid tokens.
        assert!(SynthesisLevels::parse("bogus").is_err());
        assert!(SynthesisLevels::parse("function,bogus").is_err());

        // Empty / whitespace / comma-only selection → Err.
        assert!(SynthesisLevels::parse("").is_err());
        assert!(SynthesisLevels::parse("   ").is_err());
        assert!(SynthesisLevels::parse(",,").is_err());

        // Display round-trips in canonical (dependency) order.
        assert_eq!(SynthesisLevels::all().to_string(), "all");
        assert_eq!(
            SynthesisLevels::parse("file,function").unwrap().to_string(),
            "function,file"
        );
        assert_eq!(SynthesisLevels::functions().to_string(), "function");
    }

    // ── SynthesisContext::init ───────────────────────────────────────────────

    /// `init` opens a Cozo store for the project and parses the level string,
    /// degrading missing providers to `None` instead of failing.
    #[test]
    fn synthesis_context_init_opens_store_and_parses_level() {
        let tmp = tempfile::tempdir().unwrap();

        let ctx = SynthesisContext::init(tmp.path(), "file")
            .expect("init must succeed on a fresh project dir");

        assert_eq!(ctx.levels, SynthesisLevels::files());
        // A Cozo-backed store is always constructed.
        assert!(matches!(ctx.store, Store::Cozo(_)));
        // Providers degrade gracefully — never a hard error during init.
        // (They may be Some or None depending on the host's env config.)
    }

    /// An unknown level string is a hard error — `init` must fail rather than
    /// silently synthesizing everything.
    #[test]
    fn synthesis_context_init_unknown_level_errors() {
        let tmp = tempfile::tempdir().unwrap();

        // `expect_err` would require `SynthesisContext: Debug`; match instead.
        let err = match SynthesisContext::init(tmp.path(), "not-a-level") {
            Ok(_) => panic!("init must reject an unknown level"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("unknown synthesis level"));
    }

    // ── narrative embedding gate ─────────────────────────────────────────────

    /// A mock embedding provider that returns a fixed-dim vector of 1.0 values.
    struct MockEmbeddingProvider {
        dim: usize,
    }
    impl MockEmbeddingProvider {
        fn new(dim: usize) -> Self {
            Self { dim }
        }
    }
    impl crate::embeddings::EmbeddingProvider for MockEmbeddingProvider {
        fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|_| vec![1.0_f32; self.dim]).collect())
        }
        fn dim(&self) -> usize {
            self.dim
        }
        fn model_id(&self) -> &str {
            "mock-embed"
        }
    }

    #[tokio::test]
    async fn embedding_stored_after_synthesis() {
        let store = make_store_with_nodes();
        let text_provider: Arc<dyn TextProvider> =
            Arc::new(MockTextProvider::new("Bio with embedding."));
        let embed_provider: Arc<dyn crate::embeddings::EmbeddingProvider> =
            Arc::new(MockEmbeddingProvider::new(4));

        let report = run(
            &store,
            Some(text_provider),
            Some(embed_provider),
            false,
            SynthesisLevels::functions(),
        )
        .await
        .unwrap();
        assert!(report.functions_synthesized >= 1);

        // Biography should have a non-empty vector.
        let bio = store
            .get_biography("fn:foo", "function")
            .await
            .unwrap()
            .expect("biography should exist");
        assert!(
            !bio.bio_vector.is_empty(),
            "bio_vector must be populated when embed provider is present"
        );
        assert_eq!(
            bio.bio_vector.len(),
            4,
            "vector dim should match provider dim"
        );
    }

    #[tokio::test]
    async fn embedding_skipped_when_no_provider() {
        let store = make_store_with_nodes();
        let text_provider: Arc<dyn TextProvider> =
            Arc::new(MockTextProvider::new("Bio without embedding."));

        // No embedding provider — biography should still succeed.
        let report = run(
            &store,
            Some(text_provider),
            None,
            false,
            SynthesisLevels::functions(),
        )
        .await
        .unwrap();
        assert!(report.functions_synthesized >= 1);

        let bio = store
            .get_biography("fn:foo", "function")
            .await
            .unwrap()
            .expect("biography should exist even without embeddings");
        assert!(
            bio.bio_vector.is_empty(),
            "bio_vector must be empty when no embed provider"
        );
        assert_eq!(bio.bio_text, "Bio without embedding.");
    }

    #[tokio::test]
    async fn embedding_gate_skips_empty_text() {
        // embed_bio_text with empty text must return empty vec even when provider present.
        let ep = MockEmbeddingProvider::new(4);
        let result = embed_bio_text(Some(&ep), "");
        assert!(result.is_empty(), "empty text must produce empty vector");
    }

    #[tokio::test]
    async fn embedding_gate_skips_when_no_embed_provider() {
        let result = embed_bio_text(None, "some text");
        assert!(result.is_empty(), "None provider must produce empty vector");
    }

    #[tokio::test]
    async fn embedding_hash_gate_skips_reembedding_unchanged_bio() {
        // Second run with same text → functions skipped (hash unchanged) →
        // embed provider is never called again for unchanged entities.
        let store = make_store_with_nodes();
        let text_provider: Arc<dyn TextProvider> = Arc::new(MockTextProvider::new("Stable bio."));
        let embed_provider: Arc<dyn crate::embeddings::EmbeddingProvider> =
            Arc::new(MockEmbeddingProvider::new(4));

        // First run — synthesizes and embeds.
        let r1 = run(
            &store,
            Some(text_provider.clone()),
            Some(embed_provider.clone()),
            false,
            SynthesisLevels::functions(),
        )
        .await
        .unwrap();
        let first_count = r1.functions_synthesized;
        assert!(first_count > 0);

        // Second run — nothing changed → all skipped.
        let r2 = run(
            &store,
            Some(text_provider),
            Some(embed_provider),
            false,
            SynthesisLevels::functions(),
        )
        .await
        .unwrap();
        assert_eq!(
            r2.functions_synthesized, 0,
            "second run must skip unchanged entities"
        );
        assert_eq!(r2.functions_skipped, first_count);
    }
}
