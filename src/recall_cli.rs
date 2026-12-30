//! `gng recall` — local engram browse / search / delete.
//!
//! Reads directly from the JSONL files at `~/.gng/memory/<ganglion>.jsonl`
//! that `code_memory` writes when no self-hosted server is configured.
//! No network — this is the "body" side of the architecture.
//!
//! Four subcommands:
//! - `list`   — newest-first paginated listing
//! - `search` — Ollama embedding cosine + substring fallback
//! - `delete` — remove an engram by id
//! - `import` — copy engrams from another local ganglion into this project

use anyhow::{Context, Result, anyhow};
use serde_json::json;
use std::path::PathBuf;

use crate::embeddings::EmbeddingProvider;
use crate::embeddings::ollama::OllamaProvider;
use crate::local_memory::{self, LocalMemoryEntry, cosine};

#[derive(clap::Subcommand, Debug, Clone)]
pub enum RecallCmd {
    /// List engrams (newest first). Spans every ganglion unless --ganglion
    /// pins to one.
    List {
        /// Limit to a single ganglion (mem_cube). When omitted, scans every
        /// `~/.gng/memory/*.jsonl` and merges.
        #[arg(long)]
        ganglion: Option<String>,

        /// Maximum number of engrams to print. Default 20.
        #[arg(long, default_value = "20")]
        limit: usize,

        /// Emit JSON instead of the table format. Useful for piping into jq.
        #[arg(long)]
        json: bool,
    },

    /// Write an engram from the command line.
    ///
    /// The escape hatch for when the MCP server is unreachable. `code_memory`
    /// was the only writer, so a failed handshake left no way to record
    /// anything — while the Stop gate kept demanding a save that could not be
    /// made. Writes the same JSONL `code_memory(action="save")` does.
    Save {
        /// What to remember. Wrap in quotes.
        text: String,

        /// Project scope. Defaults to the current directory's name, matching
        /// how the MCP server scopes a save.
        #[arg(long)]
        project: Option<String>,

        /// Canonical bucket (todo/followup/debug/decision/question/gotcha/
        /// session/feedback/project/reference). Classified from the text when
        /// omitted.
        #[arg(long)]
        category: Option<String>,

        /// Repeatable free-form tag.
        #[arg(long = "tag")]
        tags: Vec<String>,

        #[arg(long)]
        json: bool,
    },

    /// Search engrams by free-form query. Uses Ollama embedding cosine when
    /// available; falls back to case-insensitive token overlap otherwise.
    Search {
        /// The query. Wrap multi-word queries in quotes.
        query: String,

        #[arg(long)]
        ganglion: Option<String>,

        /// How many results to return.
        #[arg(long, default_value = "10")]
        top_k: usize,

        #[arg(long)]
        json: bool,
    },

    /// Delete an engram by id. When --ganglion is omitted, scans every
    /// JSONL to find the owner.
    Delete {
        /// The `mem_<unixtime>_<hex>` identifier.
        engram_id: String,

        #[arg(long)]
        ganglion: Option<String>,
    },

    /// Import engrams from another local ganglion into the current project,
    /// tagging each with its provenance (`imported`, `from:<src>`,
    /// `src-id:<origid>`). Idempotent: re-running skips engrams already
    /// imported from the same source. See `gng recall list` for ganglion names.
    Import {
        /// Source ganglion to copy from. Omit to pick interactively (a TTY
        /// picker: choose a source, then multi-select engrams).
        #[arg(long)]
        from: Option<String>,

        /// Destination project. Defaults to the current directory's project.
        #[arg(long)]
        to: Option<String>,

        /// Only import engrams matching this query (semantic/keyword ranked).
        #[arg(long)]
        query: Option<String>,

        /// Only import engrams in this category (todo, decision, gotcha, …).
        #[arg(long)]
        category: Option<String>,

        /// Import specific engram id(s). Repeatable; overrides --query/--category.
        #[arg(long = "id")]
        ids: Vec<String>,

        /// Cap the count when using --query or the newest-first default.
        #[arg(long, default_value = "20")]
        limit: usize,

        /// Show what would be imported without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
}

/// Entry point from main.rs.
pub fn run(cmd: &RecallCmd) -> Result<()> {
    match cmd {
        RecallCmd::List {
            ganglion,
            limit,
            json,
        } => cmd_list(ganglion.as_deref(), *limit, *json),
        RecallCmd::Save {
            text,
            project,
            category,
            tags,
            json,
        } => cmd_save(text, project.as_deref(), category.as_deref(), tags, *json),
        RecallCmd::Search {
            query,
            ganglion,
            top_k,
            json,
        } => cmd_search(query, ganglion.as_deref(), *top_k, *json),
        RecallCmd::Delete {
            engram_id,
            ganglion,
        } => cmd_delete(engram_id, ganglion.as_deref()),
        RecallCmd::Import {
            from,
            to,
            query,
            category,
            ids,
            limit,
            dry_run,
        } => match from {
            Some(f) => cmd_import(
                f,
                to.as_deref(),
                query.as_deref(),
                category.as_deref(),
                ids,
                *limit,
                *dry_run,
            ),
            None => crate::recall_picker::run(to.as_deref()),
        },
    }
}

/// The project engrams import *into* — the basename of the working directory,
/// matching how `code_memory` scopes a project.
pub(crate) fn current_project() -> Result<String> {
    let cwd = std::env::current_dir().context("cannot read current directory")?;
    Ok(cwd
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "default".to_string()))
}

fn push_unique(v: &mut Vec<String>, s: String) {
    if !v.contains(&s) {
        v.push(s);
    }
}

/// Copy selected engrams from `from` into `to` (or the current project),
/// preserving their text/embedding/category and stamping provenance tags.
fn cmd_import(
    from: &str,
    to: Option<&str>,
    query: Option<&str>,
    category: Option<&str>,
    ids: &[String],
    limit: usize,
    dry_run: bool,
) -> Result<()> {
    let dest = match to {
        Some(t) => t.to_string(),
        None => current_project()?,
    };
    if from == dest {
        return Err(anyhow!(
            "--from '{from}' is the current project — nothing to import"
        ));
    }

    let src_entries = local_memory::load_all(from)?;
    if src_entries.is_empty() {
        println!("(no engrams in ganglion '{from}')");
        return Ok(());
    }

    // Select which engrams to import.
    let selected: Vec<LocalMemoryEntry> = if !ids.is_empty() {
        src_entries
            .into_iter()
            .filter(|e| ids.iter().any(|id| e.id == *id))
            .collect()
    } else {
        let mut pool: Vec<LocalMemoryEntry> = src_entries
            .into_iter()
            .filter(|e| category.is_none_or(|c| e.category.eq_ignore_ascii_case(c)))
            .collect();
        if let Some(q) = query {
            pool = rank(&pool, q)
                .into_iter()
                .filter(|(_, s)| *s > 0.0)
                .map(|(e, _)| e)
                .take(limit)
                .collect();
        } else {
            pool.sort_by(|a, b| b.created_at.cmp(&a.created_at)); // newest first
            pool.truncate(limit);
        }
        pool
    };
    if selected.is_empty() {
        println!("(nothing matched — 0 imported)");
        return Ok(());
    }

    if dry_run {
        // Still honor idempotence in the preview so counts match a real run.
        let already = imported_src_ids(&dest);
        let mut imported = 0usize;
        let mut skipped = 0usize;
        for e in &selected {
            if already.contains(&e.id) {
                skipped += 1;
            } else {
                println!("+ {}  {}", e.id, truncate(&e.text, 80));
                imported += 1;
            }
        }
        report_import(true, imported, skipped, from, &dest);
        return Ok(());
    }

    let (imported, skipped) = import_entries(from, &dest, &selected)?;
    report_import(false, imported, skipped, from, &dest);
    Ok(())
}

/// The set of source ids already imported into `dest` (from any source),
/// read off the `src-id:<id>` provenance tags — the idempotence key.
pub(crate) fn imported_src_ids(dest: &str) -> std::collections::HashSet<String> {
    local_memory::load_all(dest)
        .unwrap_or_default()
        .iter()
        .flat_map(|e| e.tags.iter())
        .filter_map(|t| t.strip_prefix("src-id:").map(|s| s.to_string()))
        .collect()
}

/// Copy `entries` (from ganglion `from`) into `dest`, stamping provenance tags
/// and skipping any already imported from the same source id. Returns
/// `(imported, skipped)`. Shared by the CLI and the interactive picker.
pub(crate) fn import_entries(
    from: &str,
    dest: &str,
    entries: &[LocalMemoryEntry],
) -> Result<(usize, usize)> {
    let already = imported_src_ids(dest);
    let mut imported = 0usize;
    let mut skipped = 0usize;
    for e in entries {
        if already.contains(&e.id) {
            skipped += 1;
            continue;
        }
        let mut tags = e.tags.clone();
        push_unique(&mut tags, "imported".to_string());
        push_unique(&mut tags, format!("from:{from}"));
        push_unique(&mut tags, format!("src-id:{}", e.id));
        let entry = LocalMemoryEntry {
            id: local_memory::new_id(),
            text: e.text.clone(),
            tags,
            created_at: e.created_at.clone(), // preserve when it was learned
            project: dest.to_string(),
            embedding: e.embedding.clone(),
            embedding_model: e.embedding_model.clone(),
            category: e.category.clone(),
            status: e.status.clone(),
        };
        local_memory::append(dest, &entry)?;
        imported += 1;
    }
    Ok((imported, skipped))
}

fn report_import(dry_run: bool, imported: usize, skipped: usize, from: &str, dest: &str) {
    let verb = if dry_run { "would import" } else { "imported" };
    let tail = if skipped > 0 {
        format!(" ({skipped} already imported, skipped)")
    } else {
        String::new()
    };
    println!("{verb} {imported} engram(s) from '{from}' → '{dest}'{tail}");
}

/// Write one engram. Deliberately reuses `local_memory::append` and
/// `new_id` rather than formatting JSONL here — a second writer that drifts
/// from the MCP one would produce entries `gng recall search` cannot read.
fn cmd_save(
    text: &str,
    project: Option<&str>,
    category: Option<&str>,
    tags: &[String],
    json: bool,
) -> Result<()> {
    if text.trim().is_empty() {
        anyhow::bail!("refusing to save empty text");
    }
    let project = match project {
        Some(p) => p.to_string(),
        None => std::env::current_dir()
            .ok()
            .and_then(|d| d.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| "default".to_string()),
    };
    let category = match category {
        Some(raw) => crate::local_memory::normalize_category(raw)?,
        None => crate::local_memory::classify_text(text).to_string(),
    };

    // Embed on write, like the MCP path. Without this an engram saved while
    // the server was down — which is the entire reason this command exists —
    // is stored but invisible to semantic recall afterwards.
    let (embedding, embedding_model) = try_embed(text);
    let entry = crate::local_memory::LocalMemoryEntry {
        id: crate::local_memory::new_id(),
        text: text.to_string(),
        tags: tags.to_vec(),
        created_at: chrono::Utc::now().to_rfc3339(),
        project: project.clone(),
        embedding,
        embedding_model,
        category: category.clone(),
        status: initial_status(&category),
    };
    crate::local_memory::append(&project, &entry)?;

    if json {
        println!(
            "{}",
            serde_json::json!({
                "id": entry.id,
                "project": project,
                "category": category,
                "path": crate::local_memory::display_path(&project),
            })
        );
    } else {
        println!(
            "saved {} to {} [{}]",
            entry.id,
            crate::local_memory::display_path(&project),
            category
        );
    }
    Ok(())
}

fn cmd_list(ganglion: Option<&str>, limit: usize, json: bool) -> Result<()> {
    let entries = load_filtered(ganglion)?;
    let mut entries = entries;
    entries.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let taken: Vec<_> = entries.into_iter().take(limit).collect();
    if json {
        emit_json(&taken)
    } else {
        emit_table(&taken, "engrams (newest first)")
    }
}

fn cmd_search(query: &str, ganglion: Option<&str>, top_k: usize, json: bool) -> Result<()> {
    let entries = load_filtered(ganglion)?;
    if entries.is_empty() {
        if !json {
            eprintln!("no engrams to search");
        } else {
            println!("[]");
        }
        return Ok(());
    }
    let scored = rank(&entries, query);
    let taken: Vec<_> = scored
        .into_iter()
        .take(top_k.max(1).min(50))
        .map(|(e, _)| e)
        .collect();
    if json {
        emit_json(&taken)
    } else {
        emit_table(&taken, &format!("top matches for: {query}"))
    }
}

fn cmd_delete(engram_id: &str, ganglion: Option<&str>) -> Result<()> {
    let candidate_ganglia: Vec<String> = match ganglion {
        Some(g) => vec![g.to_string()],
        None => list_ganglia()?,
    };

    for g in &candidate_ganglia {
        let mut entries = local_memory::load_all(g).context("load")?;
        let before = entries.len();
        entries.retain(|e| e.id != engram_id);
        if entries.len() != before {
            local_memory::rewrite(g, &entries).context("rewrite")?;
            println!("deleted engram {} from ganglion {}", engram_id, g);
            return Ok(());
        }
    }
    Err(anyhow!(
        "engram {} not found in any local ganglion",
        engram_id
    ))
}

// ── Loading ───────────────────────────────────────────────────────────

fn load_filtered(ganglion: Option<&str>) -> Result<Vec<LocalMemoryEntry>> {
    match ganglion {
        Some(g) => local_memory::load_all(g),
        None => {
            // No filter — merge every JSONL in the memory dir. Skip the
            // memory-server's `server__<hash>__<cube>.jsonl` files since
            // those belong to other users in a shared deploy.
            let mut out = Vec::new();
            for g in list_ganglia()? {
                if let Ok(entries) = local_memory::load_all(&g) {
                    out.extend(entries);
                }
            }
            Ok(out)
        }
    }
}

pub(crate) fn list_ganglia() -> Result<Vec<String>> {
    let dir = memory_dir()?;
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(stem) = name.strip_suffix(".jsonl") {
            // Skip per-user server files — those are owned by the
            // memory-server, not the local body's CLI.
            if stem.starts_with("server__") {
                continue;
            }
            out.push(stem.to_string());
        }
    }
    Ok(out)
}

fn memory_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("HOME not set"))?;
    Ok(home.join(".gng").join("memory"))
}

// ── Ranking ───────────────────────────────────────────────────────────

fn rank(entries: &[LocalMemoryEntry], query: &str) -> Vec<(LocalMemoryEntry, f32)> {
    let q = query.trim();
    let query_vec = if !q.is_empty() {
        try_embed(q).0
    } else {
        Vec::new()
    };

    let mut scored: Vec<(LocalMemoryEntry, f32)> =
        if !query_vec.is_empty() && entries.iter().any(|e| !e.embedding.is_empty()) {
            entries
                .iter()
                .map(|e| {
                    let s = if e.embedding.is_empty() {
                        crate::textscore::keyword_score(&e.text, q)
                    } else {
                        cosine(&query_vec, &e.embedding)
                    };
                    (e.clone(), s)
                })
                .collect()
        } else {
            entries
                .iter()
                .map(|e| (e.clone(), crate::textscore::keyword_score(&e.text, q)))
                .collect()
        };
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    scored
}

/// Embed `text`, reporting which model produced the vector.
///
/// Returns an empty vector when Ollama is unreachable — callers degrade to
/// keyword scoring rather than failing, and an entry saved without a vector is
/// still found by `rank`'s keyword fallback.
fn try_embed(text: &str) -> (Vec<f32>, String) {
    let model =
        std::env::var("GL_OLLAMA_EMBED_MODEL").unwrap_or_else(|_| "nomic-embed-text".to_string());
    let base = std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://localhost:11434".to_string());
    let provider = OllamaProvider::new(base, model.clone());
    match provider.embed(&[text]).ok().and_then(|mut v| v.pop()) {
        Some(vec) if !vec.is_empty() => (vec, model),
        _ => (Vec::new(), String::new()),
    }
}

/// Mirror the MCP writer: a todo starts open, everything else carries none.
///
/// `code_memory(action="todos")` filters on this, so a todo written here
/// without it existed but never showed up in the todo list.
fn initial_status(category: &str) -> String {
    if category == "todo" {
        "open".to_string()
    } else {
        String::new()
    }
}

// ── Output ────────────────────────────────────────────────────────────

fn emit_table(entries: &[LocalMemoryEntry], header: &str) -> Result<()> {
    if entries.is_empty() {
        println!("(no engrams)");
        return Ok(());
    }
    println!("{}", header);
    println!("{}", "─".repeat(header.len().min(80)));
    for e in entries {
        let when = short_time(&e.created_at);
        let g = if e.project.is_empty() {
            "-"
        } else {
            e.project.as_str()
        };
        let preview = truncate(&e.text, 90);
        let tags = if e.tags.is_empty() {
            String::new()
        } else {
            format!("  [{}]", e.tags.join(","))
        };
        println!("{}  {}  {}  {}{}", when, e.id, g, preview, tags);
    }
    Ok(())
}

fn emit_json(entries: &[LocalMemoryEntry]) -> Result<()> {
    let arr: Vec<_> = entries
        .iter()
        .map(|e| {
            json!({
                "id": e.id,
                "text": e.text,
                "tags": e.tags,
                "ganglion": e.project,
                "created_at": e.created_at,
                "has_embedding": !e.embedding.is_empty(),
                "embedding_model": e.embedding_model,
            })
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&arr)?);
    Ok(())
}

fn short_time(rfc3339: &str) -> String {
    // 2026-05-16T12:34:56+00:00 → "2026-05-16 12:34"
    let trimmed = rfc3339.replace('T', " ");
    trimmed.chars().take(16).collect()
}

fn truncate(s: &str, max: usize) -> String {
    let s = s.replace('\n', " ");
    if s.chars().count() > max {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Bundles the shared HOME mutex guard together with a HOME-restoring
    /// guard. Field order matters: `_home` drops first (restoring HOME),
    /// then `_lock` drops (releasing the mutex) — so the next test to
    /// acquire the lock always sees a correctly-restored HOME.
    #[allow(dead_code)]
    struct HomeTestGuard(crate::local_memory::HomeGuard, MutexGuard<'static, ()>);

    /// Returns (guard, tempdir). The guard comes from a shared global lock
    /// in `local_memory` so concurrent tests in *other* modules that also
    /// mutate HOME can't clobber us.
    fn fresh_home() -> (HomeTestGuard, tempfile::TempDir) {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let guard = crate::local_memory::home_lock();
        let home_guard = crate::local_memory::guard_home();
        let dir = tempfile::Builder::new()
            .prefix(&format!("gng_recall_test_{}_", seq))
            .tempdir()
            .unwrap();
        // SAFETY: HOME mutation is gated by `guard`, which is held for the
        // entire body of the calling test, so no other test reads HOME
        // while we're holding it.
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        (HomeTestGuard(home_guard, guard), dir)
    }

    fn make_entry(id: &str, ganglion: &str, text: &str, ts: &str) -> LocalMemoryEntry {
        LocalMemoryEntry {
            id: id.to_string(),
            text: text.to_string(),
            tags: vec![],
            created_at: ts.to_string(),
            project: ganglion.to_string(),
            embedding: vec![],
            embedding_model: String::new(),
            category: String::new(),
            status: String::new(),
        }
    }

    #[test]
    fn list_ganglia_skips_server_files() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        let dir = memory_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project_a.jsonl"), "").unwrap();
        std::fs::write(dir.join("project_b.jsonl"), "").unwrap();
        std::fs::write(dir.join("server__abc__shared.jsonl"), "").unwrap();
        let mut got = list_ganglia().unwrap();
        got.sort();
        assert_eq!(got, vec!["project_a", "project_b"]);
    }

    #[test]
    fn keyword_score_orders_correctly() {
        let a = crate::textscore::keyword_score("nothing matches here", "alpha bravo");
        let b = crate::textscore::keyword_score("alpha is one", "alpha bravo");
        let c = crate::textscore::keyword_score("alpha bravo charlie", "alpha bravo");
        assert!(b > a);
        assert!(c > b);
        assert!((c - 1.0).abs() < 1e-6);
    }

    #[test]
    fn load_filtered_returns_only_target_ganglion() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        local_memory::append(
            "alpha",
            &make_entry("e1", "alpha", "from alpha", "2026-05-16T10:00:00Z"),
        )
        .unwrap();
        local_memory::append(
            "beta",
            &make_entry("e2", "beta", "from beta", "2026-05-16T11:00:00Z"),
        )
        .unwrap();
        let got = load_filtered(Some("alpha")).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "e1");
    }

    #[test]
    fn load_filtered_merges_all_when_no_ganglion() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        local_memory::append(
            "alpha",
            &make_entry("e1", "alpha", "from alpha", "2026-05-16T10:00:00Z"),
        )
        .unwrap();
        local_memory::append(
            "beta",
            &make_entry("e2", "beta", "from beta", "2026-05-16T11:00:00Z"),
        )
        .unwrap();
        let got = load_filtered(None).unwrap();
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn delete_targets_matching_id_across_ganglia() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        local_memory::append(
            "alpha",
            &make_entry("e1", "alpha", "first", "2026-05-16T10:00:00Z"),
        )
        .unwrap();
        local_memory::append(
            "beta",
            &make_entry("e2", "beta", "second", "2026-05-16T11:00:00Z"),
        )
        .unwrap();
        cmd_delete("e2", None).unwrap();
        let alpha = local_memory::load_all("alpha").unwrap();
        let beta = local_memory::load_all("beta").unwrap();
        assert_eq!(alpha.len(), 1);
        assert_eq!(beta.len(), 0);
    }

    #[test]
    fn delete_missing_id_errors() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        local_memory::append(
            "alpha",
            &make_entry("e1", "alpha", "first", "2026-05-16T10:00:00Z"),
        )
        .unwrap();
        let err = cmd_delete("nonexistent", None);
        assert!(err.is_err());
    }

    #[test]
    fn rank_with_no_embeddings_uses_keyword_fallback() {
        let entries = vec![
            make_entry("e1", "g", "nothing here", "2026-05-16T10:00:00Z"),
            make_entry("e2", "g", "alpha bravo charlie", "2026-05-16T10:00:00Z"),
            make_entry("e3", "g", "alpha by itself", "2026-05-16T10:00:00Z"),
        ];
        let scored = rank(&entries, "alpha bravo");
        // e2 (matches both tokens) should rank above e3 (matches one).
        assert_eq!(scored[0].0.id, "e2");
        assert_eq!(scored[1].0.id, "e3");
    }

    #[test]
    fn short_time_strips_timezone_suffix() {
        assert_eq!(short_time("2026-05-16T12:34:56+00:00"), "2026-05-16 12:34");
        assert_eq!(short_time("2026-05-16T08:00:00Z"), "2026-05-16 08:00");
    }

    #[test]
    fn truncate_caps_long_text() {
        assert_eq!(truncate("hi", 10), "hi");
        let long = "a".repeat(100);
        let cut = truncate(&long, 10);
        assert!(cut.ends_with('…'));
        assert_eq!(cut.chars().count(), 11);
    }

    #[test]
    fn import_copies_with_provenance_and_is_idempotent() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        local_memory::append(
            "alpha",
            &make_entry("a1", "alpha", "learned in alpha", "2026-05-16T10:00:00Z"),
        )
        .unwrap();
        local_memory::append(
            "alpha",
            &make_entry("a2", "alpha", "second alpha note", "2026-05-16T11:00:00Z"),
        )
        .unwrap();

        cmd_import("alpha", Some("dest"), None, None, &[], 20, false).unwrap();

        let dest = local_memory::load_all("dest").unwrap();
        assert_eq!(dest.len(), 2, "both engrams imported");
        // Text and category preserved; provenance stamped; fresh id (not the src id).
        let e = dest.iter().find(|e| e.text == "learned in alpha").unwrap();
        assert_eq!(e.project, "dest");
        assert_ne!(e.id, "a1", "imported engram gets a fresh id");
        assert!(e.tags.contains(&"imported".to_string()));
        assert!(e.tags.contains(&"from:alpha".to_string()));
        assert!(e.tags.contains(&"src-id:a1".to_string()));

        // Re-import is a no-op (idempotent via src-id).
        cmd_import("alpha", Some("dest"), None, None, &[], 20, false).unwrap();
        assert_eq!(
            local_memory::load_all("dest").unwrap().len(),
            2,
            "re-import must not duplicate"
        );
    }

    #[test]
    fn import_dry_run_writes_nothing() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        local_memory::append(
            "alpha",
            &make_entry("a1", "alpha", "note", "2026-05-16T10:00:00Z"),
        )
        .unwrap();
        cmd_import("alpha", Some("dest"), None, None, &[], 20, true).unwrap();
        assert!(
            local_memory::load_all("dest").unwrap().is_empty(),
            "dry-run must not write"
        );
    }

    #[test]
    fn import_rejects_same_source_and_dest() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        assert!(cmd_import("same", Some("same"), None, None, &[], 20, false).is_err());
    }

    #[test]
    fn import_selects_specific_ids() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        for (id, txt) in [("a1", "keep me"), ("a2", "skip me"), ("a3", "keep too")] {
            local_memory::append(
                "alpha",
                &make_entry(id, "alpha", txt, "2026-05-16T10:00:00Z"),
            )
            .unwrap();
        }
        cmd_import(
            "alpha",
            Some("dest"),
            None,
            None,
            &["a1".to_string(), "a3".to_string()],
            20,
            false,
        )
        .unwrap();
        let dest = local_memory::load_all("dest").unwrap();
        assert_eq!(dest.len(), 2);
        assert!(dest.iter().all(|e| e.text != "skip me"));
    }
}

#[cfg(test)]
mod cli_save_parity_tests {
    use super::initial_status;

    #[test]
    fn a_todo_saved_from_the_cli_starts_open() {
        // `code_memory(action="todos")` lists open todos by filtering on this
        // field. The MCP writer sets it; when the CLI did not, a todo written
        // during an outage existed but never appeared in the todo list.
        assert_eq!(initial_status("todo"), "open");
    }

    #[test]
    fn everything_else_has_no_status() {
        for c in ["gotcha", "project", "decision", "reference", "session"] {
            assert!(initial_status(c).is_empty(), "{c} should carry no status");
        }
    }
}
