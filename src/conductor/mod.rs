//! Conductor — semantic worktree/PR conflict coordination.
//!
//! M0 · T1: overlay model + `open_overlay`. See `CONDUCTOR_M0_BACKEND_SPEC.md`
//! and `CONDUCTOR_M0_TASKS.md`. Later tasks add the conflict engine (T4), the
//! coordinator daemon (T6), and the MCP/CI surfaces (T5, T7, T8).
#![allow(dead_code)] // types below are populated by later tasks (T3-T8)

pub mod chat;
pub mod checkpoint;
mod daemon;
pub mod master;
pub mod sandbox;
pub mod squad;
pub mod squad_launch;
pub mod squad_preflight;
pub mod squad_tui;
pub use daemon::{default_socket, serve};

use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::analyze::{self, BreakingChange};
use crate::backend::{self, Store};
use crate::config::Config;
use crate::project::ProjectConfig;
use crate::watcher;

/// What an overlay's code state came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayKind {
    /// A local git worktree checked out on disk.
    Worktree,
    /// A fetched git ref (e.g. a PR head) materialized at `path`.
    Ref,
}

/// One code state to compare: a worktree or a fetched ref.
#[derive(Debug, Clone)]
pub struct Overlay {
    /// Stable id (branch name, PR number, or caller-supplied label).
    pub id: String,
    pub kind: OverlayKind,
    /// Filesystem root that gets indexed.
    pub path: PathBuf,
    /// HEAD commit sha of `path` — the graph cache key in T2.
    pub sha: String,
}

impl Overlay {
    /// Build a worktree overlay from a path, resolving its current HEAD sha.
    pub fn worktree(id: impl Into<String>, path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let sha = git_head_sha(&path)?;
        Ok(Self {
            id: id.into(),
            kind: OverlayKind::Worktree,
            path,
            sha,
        })
    }
}

/// An opened, indexed overlay: metadata + a query handle to its graph.
pub struct OverlayGraph {
    pub overlay: Overlay,
    /// Read-only handle to this overlay's graph for impact/conflict queries.
    pub store: Store,
    /// Node count after indexing (T1 gate: must be > 0 for a real project).
    pub node_count: usize,
    /// True if this overlay's graph was served from cache (no re-index this call).
    pub cache_hit: bool,
}

/// Severity of a detected conflict (scored in T4). Ordered Low < Med < High.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub enum Severity {
    Low,
    Med,
    High,
}

/// Why two overlays conflict.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
pub enum ConflictKind {
    /// Both sides changed the same symbol's contract incompatibly.
    DivergentContract,
    /// One side changed a symbol's contract; the other keeps callers of the old form.
    BrokenCaller,
}

/// A single semantic-conflict finding between two overlays (populated in T4).
#[derive(Debug, Clone, serde::Serialize)]
pub struct Conflict {
    pub symbol: String,
    pub kind: ConflictKind,
    pub severity: Severity,
    pub reason: String,
}

/// Open an overlay: load its project config, index its tree, return a query handle.
///
/// Opens two store handles (the indexer/query split used across `main.rs`): one
/// consumed by `quick_index`, one read-only handle kept for later queries.
pub async fn open_overlay(overlay: &Overlay) -> Result<OverlayGraph> {
    let pc = ProjectConfig::load_or_create(&overlay.path).await?;
    // Conductor overlays are ephemeral, per-worktree graphs — always use the
    // embedded cozo backend, never the shared graph service (falkor/redis). This
    // keeps the swarm/gate zero-dependency even when the project is configured for
    // a shared backend that isn't running.
    let backend = "cozo";
    let config = Config {
        watch_path: overlay.path.clone(),
        redis_host: pc.redis_host.clone(),
        redis_port: pc.redis_port,
        graph_name: pc.graph_name.clone(),
        flush_interval_ms: 1000,
        exclude_patterns: pc.exclude_paths.clone(),
    };

    // Cache: if this overlay's tree is unchanged since we last indexed it this
    // process, skip the (expensive) re-index and just open a query handle.
    let sig = tree_signature(&overlay.path);
    if let Some(ref s) = sig {
        let hit = cache().lock().unwrap().get(&overlay.path).cloned();
        if let Some((cached_sig, node_count)) = hit
            && &cached_sig == s
        {
            let store = backend::open_store_read_only(backend, &overlay.path, &config).await?;
            return Ok(OverlayGraph {
                overlay: overlay.clone(),
                store,
                node_count,
                cache_hit: true,
            });
        }
    }

    let index_store = backend::open_store(backend, &overlay.path, &config).await?;
    let node_count = watcher::quick_index(&config, index_store).await?;
    if let Some(s) = sig {
        cache()
            .lock()
            .unwrap()
            .insert(overlay.path.clone(), (s, node_count));
    }

    let store = backend::open_store_read_only(backend, &overlay.path, &config).await?;
    Ok(OverlayGraph {
        overlay: overlay.clone(),
        store,
        node_count,
        cache_hit: false,
    })
}

/// Contract delta for one side of a comparison: symbols whose public contract
/// (signature / arity / removal) changed between `base` and `head` at `path`.
///
/// M0 uses the heuristic diff-text scanner (`analyze::detect_breaking_changes`):
/// cheap and language-aware, but coarse — it flags any removed/changed definition
/// line, so e.g. adding a defaulted parameter can register as a change. T9 swaps
/// in a precise graph-signature diff across the two overlay stores; this function
/// is the seam where that upgrade lands without touching callers.
pub fn contract_delta(path: &Path, base: &str, head: &str) -> Result<Vec<BreakingChange>> {
    analyze::detect_breaking_changes(path, base, head)
}

/// Detect semantic conflicts between two opened overlays (spec §3).
///
/// `base` = `git merge-base(a, b)`. Each side's contract delta is computed vs
/// base; then:
/// - **Case 1 (divergent contract):** both sides changed the same symbol's
///   contract — a direct collision.
/// - **Case 2/3 (broken caller):** one side changed a symbol's contract and the
///   *other* side has callers of it. This is the case git can't see — the two
///   sides touch different files, so the merge is clean, but the build breaks.
///
/// M0 flags on *impact* (any caller of a contract-changed symbol). It does not
/// yet check call-site arity — `ImpactAnalysis` gives who-calls, not the call
/// arguments — so a caller already updated on the other side can over-report.
/// Precise arity matching is T9.
pub async fn conflicts(a: &OverlayGraph, b: &OverlayGraph) -> Result<Vec<Conflict>> {
    // Self-vs-self: identical state, nothing to compare.
    if a.overlay.sha == b.overlay.sha {
        return Ok(Vec::new());
    }
    // No common ancestor (unrelated histories): we can't reason about who changed
    // what, so report nothing rather than crash or emit false positives.
    let base = match merge_base(&a.overlay.path, &a.overlay.sha, &b.overlay.sha) {
        Ok(b) => b,
        Err(_) => return Ok(Vec::new()),
    };
    let delta_a = contract_delta(&a.overlay.path, &base, &a.overlay.sha)?;
    let delta_b = contract_delta(&b.overlay.path, &base, &b.overlay.sha)?;

    // T9 precision: read each overlay's actual symbol signatures from the graph
    // so we can suppress findings where both sides agree on the contract (the
    // heuristic delta flags any touched def line; the graph tells us if it really
    // diverged). `sigs_consistent` = the symbol exists in both with equal sig.
    let locs_a = node_locs(&a.store).await?;
    let locs_b = node_locs(&b.store).await?;
    let consistent = |name: &str| match (
        symbol_source(&a.overlay.path, &locs_a, name),
        symbol_source(&b.overlay.path, &locs_b, name),
    ) {
        (Some(x), Some(y)) => x.trim() == y.trim(),
        _ => false,
    };

    let names_a: HashSet<&str> = delta_a.iter().map(|c| c.name.as_str()).collect();
    let names_b: HashSet<&str> = delta_b.iter().map(|c| c.name.as_str()).collect();

    let mut out: Vec<Conflict> = Vec::new();

    // Case 1: both sides changed the same symbol — only a conflict if the
    // resulting signatures actually differ (identical edits are consistent).
    for ca in &delta_a {
        if names_b.contains(ca.name.as_str()) && !consistent(&ca.name) {
            out.push(Conflict {
                symbol: ca.name.clone(),
                kind: ConflictKind::DivergentContract,
                severity: Severity::High,
                reason: format!(
                    "both `{}` and `{}` changed the contract of `{}` divergently",
                    a.overlay.id, b.overlay.id, ca.name
                ),
            });
        }
    }

    // Case 2: A changed a contract; B has callers of it. Skip symbols already
    // reported as divergent (Case 1) and those both sides agree on.
    for ca in &delta_a {
        if names_b.contains(ca.name.as_str()) || consistent(&ca.name) {
            continue;
        }
        let n = caller_count(&b.store, &ca.name).await?;
        if n > 0 {
            out.push(broken_caller(&ca.name, &a.overlay.id, &b.overlay.id, n));
        }
    }

    // Case 3: mirror — B changed a contract; A has callers of it.
    for cb in &delta_b {
        if names_a.contains(cb.name.as_str()) || consistent(&cb.name) {
            continue;
        }
        let n = caller_count(&a.store, &cb.name).await?;
        if n > 0 {
            out.push(broken_caller(&cb.name, &b.overlay.id, &a.overlay.id, n));
        }
    }

    dedupe_conflicts(&mut out);
    Ok(out)
}

/// Map of symbol name → (file, start_line, end_line) for an overlay's graph.
/// (The stored `signature` column is unreliable across languages — empty for
/// Rust — so we locate symbols and compare their actual source instead.)
async fn node_locs(store: &Store) -> Result<HashMap<String, (String, i64, i64)>> {
    let nodes = store.query_all_nodes().await?;
    let mut m = HashMap::new();
    for (_id, name, _label, file, start, end) in nodes {
        m.entry(name).or_insert((file, start, end));
    }
    Ok(m)
}

/// The source text of `name`'s definition in the overlay rooted at `root`, read
/// from its file+line range. Used to decide whether two overlays' versions of a
/// symbol are identical (line indexing only needs to be *consistent* across the
/// two sides for the equality check, so off-by-one conventions don't matter).
fn symbol_source(
    root: &Path,
    locs: &HashMap<String, (String, i64, i64)>,
    name: &str,
) -> Option<String> {
    let (file, start, end) = locs.get(name)?;
    let full = std::fs::read_to_string(root.join(file)).ok()?;
    let lines: Vec<&str> = full.lines().collect();
    let s = (*start).max(0) as usize;
    let e = ((*end as usize) + 1).min(lines.len());
    if s >= e || s >= lines.len() {
        return None;
    }
    Some(lines[s..e].join("\n"))
}

/// Resolve the merge-base of two commits. `repo_path` must share an object store
/// with both shas (true for two worktrees of the same repo).
fn merge_base(repo_path: &Path, a: &str, b: &str) -> Result<String> {
    let out = git_cmd(repo_path).args(["merge-base", a, b]).output()?;
    if !out.status.success() {
        anyhow::bail!("git merge-base {a} {b} failed in {}", repo_path.display());
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

/// Number of callers/dependents of `symbol` in `store` (0 if absent).
async fn caller_count(store: &Store, symbol: &str) -> Result<usize> {
    Ok(store.get_impact_analysis(symbol, 1).await?.affected.len())
}

fn broken_caller(symbol: &str, changed_in: &str, callers_in: &str, n: usize) -> Conflict {
    Conflict {
        symbol: symbol.to_string(),
        kind: ConflictKind::BrokenCaller,
        severity: severity_for(n),
        reason: format!(
            "`{symbol}` contract changed in `{changed_in}`; `{callers_in}` has {n} caller(s) of the prior form"
        ),
    }
}

fn severity_for(caller_sites: usize) -> Severity {
    match caller_sites {
        0 => Severity::Low,
        1..=2 => Severity::Med,
        _ => Severity::High,
    }
}

/// Collapse duplicate findings for the same (symbol, kind).
fn dedupe_conflicts(v: &mut Vec<Conflict>) {
    let mut seen: HashSet<(String, ConflictKind)> = HashSet::new();
    v.retain(|c| seen.insert((c.symbol.clone(), c.kind.clone())));
}

// ---------------------------------------------------------------------------
// T5 · CI mode — `gng conductor --ci <base> <head>` (the merge-gate surface)
// ---------------------------------------------------------------------------

/// A broken caller breaks the build, so the gate trips at `Med` by default —
/// a single-site break must not pass silently under a `High`-only gate.
pub const DEFAULT_FAIL_ON: Severity = Severity::Med;

/// Result of a CI conflict check between two refs.
#[derive(Debug, serde::Serialize)]
pub struct CiReport {
    /// Merge-base sha the two refs were compared against.
    pub base: String,
    pub conflicts: Vec<Conflict>,
}

impl CiReport {
    pub fn max_severity(&self) -> Option<Severity> {
        self.conflicts.iter().map(|c| c.severity).max()
    }
}

/// Compare two git refs in `repo` for semantic conflicts.
///
/// Materializes each ref in a temporary detached worktree (sharing `repo`'s
/// object store), indexes both, runs [`conflicts`], and tears the worktrees
/// down. Works for any two refs present locally — branches, tags, or PR heads
/// already fetched. (Auto-fetching missing PR refs is a later refinement.)
pub async fn run_ci(repo: &Path, base: &str, head: &str) -> Result<CiReport> {
    let base_wt = TempWorktree::add(repo, base)?;
    let head_wt = TempWorktree::add(repo, head)?;

    let ov_base = Overlay {
        id: base.to_string(),
        kind: OverlayKind::Ref,
        path: base_wt.path.clone(),
        sha: resolve_ref(repo, base)?,
    };
    let ov_head = Overlay {
        id: head.to_string(),
        kind: OverlayKind::Ref,
        path: head_wt.path.clone(),
        sha: resolve_ref(repo, head)?,
    };

    let g_base = open_overlay(&ov_base).await?;
    let g_head = open_overlay(&ov_head).await?;

    let found = conflicts(&g_base, &g_head).await?;
    let merge_base_sha = merge_base(repo, &ov_base.sha, &ov_head.sha)?;

    // g_base/g_head (stores) drop before base_wt/head_wt (worktree removal).
    Ok(CiReport {
        base: merge_base_sha,
        conflicts: found,
    })
}

/// Exit code for a CI run: 1 if any conflict is at/above `fail_on`, else 0.
/// (Engine errors are mapped to 2 by the caller.)
pub fn ci_exit_code(report: &CiReport, fail_on: Severity) -> i32 {
    if report.conflicts.iter().any(|c| c.severity >= fail_on) {
        1
    } else {
        0
    }
}

/// Render a CI report as text or JSON.
pub fn format_report(report: &CiReport, json: bool) -> String {
    if json {
        return serde_json::to_string_pretty(report)
            .unwrap_or_else(|e| format!("{{\"error\":\"serialize: {e}\"}}"));
    }
    if report.conflicts.is_empty() {
        return format!("No semantic conflicts (base {}).", short_sha(&report.base));
    }
    let mut s = format!(
        "{} semantic conflict(s) vs base {}:\n",
        report.conflicts.len(),
        short_sha(&report.base)
    );
    for c in &report.conflicts {
        s.push_str(&format!(
            "  [{:?}] {} — {}\n",
            c.severity, c.symbol, c.reason
        ));
    }
    s
}

fn short_sha(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

// ---------------------------------------------------------------------------
// T7 · agent surface backing — conflicts of the current work vs other worktrees
// ---------------------------------------------------------------------------

/// Conflicts found comparing the current HEAD against one other ref/worktree.
#[derive(Debug, serde::Serialize)]
pub struct PairConflicts {
    /// The other ref/branch compared against.
    pub other: String,
    /// Merge-base sha.
    pub base: String,
    pub conflicts: Vec<Conflict>,
}

/// Compare `repo`'s current HEAD against each ref in `against` (or, when empty,
/// every *other* git worktree of the repo) and return the conflicts per pair.
///
/// This is the backing for the `code_worktree_conflicts` MCP tool: an agent
/// about to edit asks "am I about to clobber another in-flight worktree?".
pub async fn worktree_conflicts(repo: &Path, against: &[String]) -> Result<Vec<PairConflicts>> {
    let targets: Vec<String> = if against.is_empty() {
        other_worktrees(repo)?
    } else {
        against.to_vec()
    };
    let mut out = Vec::new();
    for t in targets {
        let report = run_ci(repo, &t, "HEAD").await?;
        out.push(PairConflicts {
            other: t,
            base: report.base,
            conflicts: report.conflicts,
        });
    }
    Ok(out)
}

/// Branch (or detached HEAD sha) of every git worktree of `repo` except the one
/// at `repo` itself. Parses `git worktree list --porcelain`.
fn other_worktrees(repo: &Path) -> Result<Vec<String>> {
    let out = git_cmd(repo)
        .args(["worktree", "list", "--porcelain"])
        .output()?;
    if !out.status.success() {
        anyhow::bail!("git worktree list failed in {}", repo.display());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let canon_repo = canonical(repo);

    let mut result = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut head: Option<String> = None;
    let mut branch: Option<String> = None;
    // Trailing "" flushes the final block.
    for line in text.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if let Some(p) = path.take()
                && canonical(&p) != canon_repo
            {
                if let Some(b) = branch.take() {
                    result.push(b);
                } else if let Some(h) = head.take() {
                    result.push(h);
                }
            }
            head = None;
            branch = None;
        } else if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(p));
        } else if let Some(h) = line.strip_prefix("HEAD ") {
            head = Some(h.to_string());
        } else if let Some(b) = line.strip_prefix("branch ") {
            branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        }
    }
    Ok(result)
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

// ---------------------------------------------------------------------------
// Feature assistant — "where do I build X?" ranked against the real graph.
// ---------------------------------------------------------------------------

/// A ranked suggestion of where in the codebase a feature touches / belongs.
#[derive(Debug, serde::Serialize)]
pub struct Suggestion {
    pub symbol: String,
    pub file: String,
    pub line: i64,
    pub score: f64,
    pub reason: String,
}

/// Build the embedding index for the project (CLI path) so semantic `--suggest`
/// and `code_semantic_search` work. Runs in a fresh process with the retrying
/// ollama client, writing into the project's shared store.
pub async fn embed_index(repo: &Path) -> Result<String> {
    let pc = ProjectConfig::load_or_create(repo).await?;
    let config = Config {
        watch_path: repo.to_path_buf(),
        redis_host: pc.redis_host.clone(),
        redis_port: pc.redis_port,
        graph_name: pc.graph_name.clone(),
        flush_interval_ms: 1000,
        exclude_patterns: pc.exclude_paths.clone(),
    };
    // Ensure nodes exist, then open a writable handle for the embedding write.
    let index_store = backend::open_store(&pc.backend, repo, &config).await?;
    watcher::quick_index(&config, index_store).await?;
    let store = backend::open_store(&pc.backend, repo, &config).await?;
    if !store.supports_embeddings() {
        anyhow::bail!("this backend does not support embeddings (need Cozo/local)");
    }
    let provider = crate::embeddings::create_provider()?;
    let report = crate::embeddings::index_all_symbols(&store, provider, false, 32).await?;
    Ok(report.to_string())
}

/// Semantic ranking via the embedding index, when one exists. Embeds the feature
/// and cosine-ranks it against the indexed symbol embeddings. Returns `None` when
/// embeddings aren't available (caller falls back to keyword matching).
async fn suggest_semantic(store: &Store, feature: &str, limit: usize) -> Option<Vec<Suggestion>> {
    if !store.supports_embeddings() {
        return None;
    }
    let provider = crate::embeddings::create_provider().ok()?;
    let model_id = provider.model_id().to_string();
    if store.embedding_count(&model_id).await.ok()? == 0 {
        return None;
    }
    let query_vec = provider.embed(&[feature]).ok()?.into_iter().next()?;
    let all = store.load_embeddings_for_model(&model_id).await.ok()?;
    let mut scored: Vec<(String, f32)> = all
        .into_iter()
        .map(|(id, vec)| (id, crate::embeddings::cosine(&query_vec, &vec)))
        .collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    let mut out = Vec::with_capacity(limit);
    for (id, score) in scored {
        if out.len() >= limit {
            break;
        }
        let (name, _kind, file, line, _sig) = match store.get_symbol_meta(&id).await {
            Ok(Some(m)) => m,
            _ => continue,
        };
        if ["/out/", "/dist/", "/node_modules/", "/target/", "/.gng/"]
            .iter()
            .any(|d| file.contains(d))
        {
            continue;
        }
        let callers = caller_count(store, &name).await.unwrap_or(0);
        out.push(Suggestion {
            symbol: name,
            file,
            line,
            score: score as f64,
            reason: format!("semantic match ({score:.2}); {callers} caller(s)"),
        });
    }
    Some(out)
}

/// Given a free-text feature description, rank the project's symbols by how
/// relevant they are: keyword overlap with the symbol name/file, boosted by the
/// symbol's centrality (caller count). Graph-grounded — no LLM, deterministic —
/// it answers "where, in *this* codebase, does this feature belong?", best first.
pub async fn suggest(repo: &Path, feature: &str, limit: usize) -> Result<Vec<Suggestion>> {
    let overlay = Overlay {
        id: "repo".to_string(),
        kind: OverlayKind::Worktree,
        path: repo.to_path_buf(),
        sha: git_head_sha(repo).unwrap_or_default(),
    };
    let g = open_overlay(&overlay).await?;

    // Prefer SEMANTIC ranking (meaning, not keywords) when an embedding index
    // exists for this project. Falls back to keyword matching otherwise.
    if let Some(items) = suggest_semantic(&g.store, feature, limit).await
        && !items.is_empty()
    {
        return Ok(items);
    }

    let nodes = g.store.query_all_nodes().await?; // (id, name, labels, file, start, end)

    let keywords: Vec<String> = feature
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() > 2)
        .map(|s| s.to_string())
        .collect();
    if keywords.is_empty() {
        return Ok(Vec::new());
    }

    // First pass: keyword match scoring (cheap).
    let mut scored: Vec<(f64, String, String, i64)> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for (_id, name, _labels, file, start, _end) in nodes {
        // Skip non-symbol noise (import lines, statements) and generated/vendored code.
        if name.contains(|c: char| c.is_whitespace() || c == ';' || c == '{' || c == '(') {
            continue;
        }
        if ["/out/", "/dist/", "/node_modules/", "/target/", "/.gng/"]
            .iter()
            .any(|d| file.contains(d))
        {
            continue;
        }
        if !seen.insert((name.clone(), file.clone())) {
            continue;
        }
        let name_l = name.to_lowercase();
        let file_l = file.to_lowercase();
        let name_hits = keywords
            .iter()
            .filter(|k| name_l.contains(k.as_str()))
            .count();
        let file_hits = keywords
            .iter()
            .filter(|k| file_l.contains(k.as_str()))
            .count();
        if name_hits == 0 && file_hits == 0 {
            continue;
        }
        // Name matches matter more than file-path matches.
        let score = (name_hits as f64) * 2.0 + (file_hits as f64);
        scored.push((score, name, file, start));
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(limit * 3);

    // Second pass: boost by centrality (how many callers) for the shortlist.
    let mut out = Vec::with_capacity(scored.len());
    for (kw_score, name, file, line) in scored {
        let callers = caller_count(&g.store, &name).await.unwrap_or(0);
        let score = kw_score + (callers.min(10) as f64) * 0.3;
        out.push(Suggestion {
            symbol: name,
            file,
            line,
            score,
            reason: format!("matches the feature; {callers} caller(s)"),
        });
    }
    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out.truncate(limit);
    Ok(out)
}

/// Produce an LLM implementation plan for `feature`, GROUNDED in the real code:
/// the ranked `suggest` results are handed to the model as the only allowed
/// context, so the plan references actual files/symbols rather than inventing
/// them. Degrades to the ranked list when no LLM provider is configured/reachable.
/// Read up to `n` lines of source starting at `line` (0-based) from `repo/file`.
fn read_snippet(repo: &Path, file: &str, line: i64, n: usize) -> Option<String> {
    let content = std::fs::read_to_string(repo.join(file)).ok()?;
    let lines: Vec<&str> = content.lines().collect();
    let start = (line.max(0) as usize).min(lines.len());
    let end = (start + n).min(lines.len());
    if start >= end {
        return None;
    }
    Some(lines[start..end].join("\n"))
}

pub async fn plan(repo: &Path, feature: &str) -> Result<String> {
    let suggestions = suggest(repo, feature, 8).await?;
    // Ground the model in the ACTUAL code: include a snippet of the top few
    // symbols, then just list the rest.
    let mut context = String::new();
    for (i, s) in suggestions.iter().enumerate() {
        if i < 4
            && let Some(code) = read_snippet(repo, &s.file, s.line, 25)
        {
            context.push_str(&format!(
                "\n### `{}` — {}:{}\n```\n{}\n```\n",
                s.symbol, s.file, s.line, code
            ));
            continue;
        }
        context.push_str(&format!("- `{}`  ({}:{})\n", s.symbol, s.file, s.line));
    }
    if context.trim().is_empty() {
        context = "(no closely-related code found)".to_string();
    }

    let provider = crate::llm::create_provider().ok().flatten();
    let Some(p) = provider else {
        return Ok(format!(
            "# Plan: {feature}\n\n_No LLM provider configured (set GL_TEXT_PROVIDER). \
             Here is the relevant existing code, ranked:_\n\n{context}\n"
        ));
    };

    let system = "You are a senior engineer planning a change in an EXISTING codebase. \
        Use ONLY the real code locations provided as context — do not invent files or symbols. \
        Output a concise, concrete implementation plan in markdown: numbered steps, each naming \
        the exact file/symbol to change or add and what to reuse. End with risks to watch."
        .to_string();
    let user = format!(
        "Feature request: {feature}\n\nRelevant existing code (ranked by relevance):\n{context}\n\nWrite the implementation plan."
    );

    let feature_owned = feature.to_string();
    let generated = tokio::task::spawn_blocking(move || p.generate(&system, &user, 900)).await;
    match generated {
        Ok(Ok(text)) => Ok(format!("# Plan: {feature_owned}\n\n{}", text.trim())),
        _ => Ok(format!(
            "# Plan: {feature_owned}\n\n_LLM unavailable — relevant existing code, ranked:_\n\n{context}\n"
        )),
    }
}

/// One independent subtask in a swarm decomposition — scoped to real files/symbols
/// so it can run as its own agent in its own worktree without colliding.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Subtask {
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub symbols: Vec<String>,
}

fn whole_feature(feature: &str) -> Subtask {
    Subtask {
        title: feature.to_string(),
        description: format!("Implement: {feature}"),
        files: Vec::new(),
        symbols: Vec::new(),
    }
}

/// Decompose a feature into up to `max_tasks` INDEPENDENT subtasks (disjoint symbols),
/// graph-grounded via `suggest` + the LLM. Falls back to one whole-feature subtask
/// when no LLM is available or the output can't be parsed. Swarm step 1.
pub async fn decompose(repo: &Path, feature: &str, max_tasks: usize) -> Result<Vec<Subtask>> {
    let suggestions = suggest(repo, feature, 14).await?;
    let context = suggestions
        .iter()
        .map(|s| format!("- `{}` ({})", s.symbol, s.file))
        .collect::<Vec<_>>()
        .join("\n");

    let Some(p) = crate::llm::create_provider().ok().flatten() else {
        eprintln!(
            "squad: no text provider available (GL_TEXT_PROVIDER) \u{2014} cannot split this \
             feature, running it as ONE agent. This is a configuration problem, not a \
             judgement that the work is indivisible."
        );
        return Ok(vec![whole_feature(feature)]);
    };

    let system = format!(
        "You split a software feature into at most {max_tasks} INDEPENDENT subtasks that separate \
         agents can do in parallel WITHOUT editing the same symbols (so they never collide). Use \
         ONLY the provided real files/symbols. Each subtask's `symbols` MUST be disjoint from the \
         others'. Reply with ONLY a JSON array, no prose, no code fences: \
         [{{\"title\":\"...\",\"description\":\"...\",\"files\":[\"...\"],\"symbols\":[\"...\"]}}]"
    );
    let user = format!(
        "Feature: {feature}\n\nRelevant existing code:\n{context}\n\nReturn the JSON array of independent subtasks."
    );

    let raw = match tokio::task::spawn_blocking(move || p.generate(&system, &user, 1200)).await {
        Ok(Ok(text)) => text,
        // Print WHY. "did not respond" sent a whole investigation after a code bug when
        // the real answer was HTTP 402, insufficient credits, sitting in the error body.
        Ok(Err(e)) => {
            eprintln!(
                "squad: the text provider failed ({e}) \u{2014} cannot split this feature, \
                 running it as ONE agent. Try GL_TEXT_PROVIDER=ollama if a local model is up."
            );
            return Ok(vec![whole_feature(feature)]);
        }
        _ => {
            eprintln!(
                "squad: the text provider did not respond \u{2014} cannot split this feature, \
                 running it as ONE agent. Try GL_TEXT_PROVIDER=ollama if a local model is up."
            );
            return Ok(vec![whole_feature(feature)]);
        }
    };

    // Pull the JSON array out of the model output (tolerate surrounding prose/fences).
    let json = match (raw.find('['), raw.rfind(']')) {
        (Some(a), Some(b)) if b > a => &raw[a..=b],
        _ => {
            eprintln!(
                "squad: decomposition returned no JSON array \u{2014} cannot split this feature, \
                 running it as ONE agent."
            );
            return Ok(vec![whole_feature(feature)]);
        }
    };
    match serde_json::from_str::<Vec<Subtask>>(json) {
        Ok(mut tasks) => {
            tasks.retain(|t| !t.title.trim().is_empty());
            tasks.truncate(max_tasks);
            if tasks.is_empty() {
                tasks.push(whole_feature(feature));
            }
            Ok(tasks)
        }
        Err(e) => {
            eprintln!(
                "squad: decomposition JSON was malformed ({e}) \u{2014} cannot split this \
                 feature, running it as ONE agent."
            );
            Ok(vec![whole_feature(feature)])
        }
    }
}

fn slugify(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let s: String = out.trim_matches('-').chars().take(40).collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() { "task".to_string() } else { s }
}

/// One planned agent in a swarm: the worktree/branch it would get + the symbols it
/// would claim, plus any symbols that overlap an earlier subtask (would collide).
#[derive(Debug, serde::Serialize)]
pub struct SwarmItem {
    pub branch: String,
    pub worktree: String,
    pub subtask: Subtask,
    /// Symbols this subtask shares with an earlier one — agents would collide here.
    pub overlaps: Vec<String>,
}

/// A full swarm plan (preview). `dry_run` is always true until the executor lands.
#[derive(Debug, serde::Serialize)]
pub struct SwarmPlan {
    pub feature: String,
    pub dry_run: bool,
    pub items: Vec<SwarmItem>,
}

/// Plan a swarm WITHOUT side effects: decompose → assign each subtask a worktree +
/// branch + the symbols it would claim, and flag cross-subtask symbol overlaps
/// (where two agents would collide). Swarm step 2 (preview); the executor is step 3.
pub async fn swarm_plan(repo: &Path, feature: &str, max_agents: usize) -> Result<SwarmPlan> {
    let subtasks = decompose(repo, feature, max_agents).await?;

    let mut claimed: HashSet<String> = HashSet::new();
    let mut items = Vec::with_capacity(subtasks.len());
    for st in subtasks {
        let slug = slugify(&st.title);
        let branch = format!("agent/{slug}");
        // Organized layout: worktrees nest UNDER the project at
        // .conductor/worktrees/<slug> (git/gng-ignored), not scattered siblings.
        // Worktree base defaults to <repo>/.conductor/worktrees; override with the
        // GNG_SQUAD_WORKTREE_DIR env var (non-empty path) to relocate squad worktrees.
        let worktree_base = match std::env::var("GNG_SQUAD_WORKTREE_DIR") {
            Ok(dir) if !dir.trim().is_empty() => std::path::PathBuf::from(dir),
            _ => repo.join(".conductor").join("worktrees"),
        };
        let worktree = worktree_base.join(&slug).display().to_string();
        let overlaps: Vec<String> = st
            .symbols
            .iter()
            .filter(|s| !claimed.insert((*s).to_string()))
            .cloned()
            .collect();
        items.push(SwarmItem {
            branch,
            worktree,
            subtask: st,
            overlaps,
        });
    }
    Ok(SwarmPlan {
        feature: feature.to_string(),
        dry_run: true,
        items,
    })
}

/// Render a swarm plan as text.
pub fn format_swarm_plan(plan: &SwarmPlan) -> String {
    let mut s = format!(
        "Swarm plan for \"{}\" — {} agent(s) [DRY RUN — no worktrees/agents created]\n",
        plan.feature,
        plan.items.len()
    );
    for (i, it) in plan.items.iter().enumerate() {
        s.push_str(&format!("\n  Agent {}: {}\n", i + 1, it.subtask.title));
        s.push_str(&format!("    branch:   {}\n", it.branch));
        s.push_str(&format!("    worktree: {}\n", it.worktree));
        if !it.subtask.symbols.is_empty() {
            s.push_str(&format!(
                "    claims:   {}\n",
                it.subtask.symbols.join(", ")
            ));
        }
        if !it.subtask.files.is_empty() {
            s.push_str(&format!("    files:    {}\n", it.subtask.files.join(", ")));
        }
        if !it.overlaps.is_empty() {
            s.push_str(&format!(
                "    ⚠ COLLISION: {} already claimed by an earlier agent\n",
                it.overlaps.join(", ")
            ));
        }
    }
    let collisions: usize = plan.items.iter().map(|i| i.overlaps.len()).sum();
    s.push_str(&format!(
        "\n{}\n",
        if collisions == 0 {
            "✓ No symbol collisions — these agents can run in parallel.".to_string()
        } else {
            format!(
                "⚠ {collisions} symbol collision(s) — those subtasks must serialize or be re-split."
            )
        }
    ));
    s
}

fn tmux_available() -> bool {
    Command::new("tmux")
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Map a backend name to the shell command that launches it on a prompt. Known
/// agents get their native invocation; anything else is treated as a raw command
/// with the prompt appended.
fn agent_launch_cmd(backend: &str, prompt: &str) -> String {
    let q = sh_quote(prompt);
    match backend {
        "claude" => {
            if std::env::var("GNG_AGENT_YOLO").is_ok() {
                format!("claude --dangerously-skip-permissions {q}")
            } else {
                format!("claude {q}")
            }
        }
        "codex" => format!("codex {q}"),
        "aider" => format!("aider --yes --message {q}"),
        "gemini" => format!("gemini -p {q}"),
        other => format!("{other} {q}"),
    }
}

/// Execute a swarm (swarm step 3): create a worktree+branch per subtask, seed a
/// `.conductor/status.json`, record the run + claims in `.conductor/swarm.json`, and
/// (when `launch` + tmux) start an agent per worktree in a detached tmux session.
/// Aborts before any side effect if the plan has symbol collisions.
pub async fn swarm_run(
    repo: &Path,
    feature: &str,
    max_agents: usize,
    launch: bool,
    backend: &str,
    base: &str,
) -> Result<String> {
    let plan = swarm_plan(repo, feature, max_agents).await?;
    // Keep the nested agent worktrees out of the parent's git + gng index.
    squad::ensure_conductor_ignored(repo);
    let collisions: usize = plan.items.iter().map(|i| i.overlaps.len()).sum();
    if collisions > 0 {
        anyhow::bail!(
            "aborting: {collisions} symbol collision(s) in the plan — reduce --agents or re-split (preview with --swarm, no --run)"
        );
    }
    if plan.items.is_empty() {
        anyhow::bail!("nothing to run — decompose produced no subtasks");
    }

    if plan.items.len() == 1 {
        println!(
            "note: 1-agent squad. If a `squad:` line appeared above, the feature could not be \
             split because decomposition failed — not because the work is indivisible."
        );
    }
    let use_tmux = launch && tmux_available();
    // All agents go in ONE tmux session (a window each) so you attach once and
    // switch between them, instead of N detached sessions.
    let session = squad::session_name(repo);
    let mut report = String::new();
    let mut agents_json: Vec<serde_json::Value> = Vec::new();

    for (idx, it) in plan.items.iter().enumerate() {
        let add = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["worktree", "add", "-b", &it.branch, &it.worktree, base])
            .output();
        match add {
            Ok(o) if o.status.success() => {
                let cdir = Path::new(&it.worktree).join(".conductor");
                let _ = std::fs::create_dir_all(&cdir);
                let status = serde_json::json!({
                    "stage": "todo", "task": it.subtask.title, "todos": []
                });
                let _ = std::fs::write(
                    cdir.join("status.json"),
                    serde_json::to_string_pretty(&status).unwrap_or_default(),
                );
                // Force-MCP: every agent gets the gng MCP server + auto-trust so
                // it uses the code_* graph tools, not raw file reads.
                let _ = squad::write_force_mcp(Path::new(&it.worktree));
                // Eagerly init + index the worktree so its gng graph is ready now.
                if let Err(e) = squad::init_worktree_graph(Path::new(&it.worktree)).await {
                    eprintln!("  note: graph index deferred for {}: {e}", it.branch);
                }
                let win = slugify(&it.subtask.title);
                // Skill self-selection: the master picks a skill for each agent
                // from its task (local recommender; surfaced in the roster).
                let skill = squad::recommend_skill(&it.subtask.title);
                let mut tmux_session = serde_json::Value::Null;
                if use_tmux {
                    let task = if it.subtask.description.is_empty() {
                        it.subtask.title.clone()
                    } else {
                        it.subtask.description.clone()
                    };
                    // Prepend the preamble that forces graph-tool use over reads,
                    // and make the agent chat-aware (post progress, @mention the
                    // human) so the group conversation gets its messages.
                    let prompt = format!(
                        "{preamble}\n\nYou are agent '{win}' in a group of agents working on this \
                         project. Post short progress notes and any blocking questions to the group \
                         chat with: gng squad post --from {win} \"<message>\". @mention the human as \
                         @human when you need input, and reply when @mentioned.\n\nYour task:\n{task}",
                        preamble = crate::prompt_components::GNG_PREAMBLE
                    );
                    let inner = agent_launch_cmd(backend, &prompt);
                    // First agent creates the session; the rest add a window. Fall
                    // back to a window if the session already exists (prior swarm).
                    let made = idx == 0
                        && Command::new("tmux")
                            .args([
                                "new-session",
                                "-d",
                                "-s",
                                &session,
                                "-n",
                                &win,
                                "-c",
                                &it.worktree,
                                &inner,
                            ])
                            .status()
                            .map(|s| s.success())
                            .unwrap_or(false);
                    if !made {
                        let _ = Command::new("tmux")
                            .args([
                                "new-window",
                                "-t",
                                &session,
                                "-n",
                                &win,
                                "-c",
                                &it.worktree,
                                &inner,
                            ])
                            .status();
                    }
                    tmux_session = serde_json::Value::String(session.clone());
                }
                report.push_str(&format!(
                    "  ✓ {} → {}{}\n",
                    it.branch,
                    it.worktree,
                    if use_tmux { "  [agent launched]" } else { "" }
                ));
                agents_json.push(serde_json::json!({
                    "branch": it.branch, "worktree": it.worktree,
                    "title": it.subtask.title, "claims": it.subtask.symbols,
                    "window": win, "skill": skill,
                    "status": "todo", "tmux": tmux_session
                }));
            }
            Ok(o) => report.push_str(&format!(
                "  ✗ {} — {}\n",
                it.branch,
                String::from_utf8_lossy(&o.stderr).trim()
            )),
            Err(e) => report.push_str(&format!("  ✗ {} — {e}\n", it.branch)),
        }
    }

    let cdir = repo.join(".conductor");
    let _ = std::fs::create_dir_all(&cdir);
    let swarm =
        serde_json::json!({ "feature": feature, "backend": backend, "agents": agents_json });
    let _ = std::fs::write(
        cdir.join("swarm.json"),
        serde_json::to_string_pretty(&swarm).unwrap_or_default(),
    );

    let tail = if use_tmux {
        format!(
            "Agents running in tmux session '{session}' (one window each).\n  Attach:  tmux attach -t {session}\n  Switch:  Ctrl-b w (window list) · Ctrl-b n/p (next/prev)"
        )
    } else {
        "Worktrees + claims created. Start the agents with `gng squad run` (headless, no terminal needed), or re-run with --launch for a tmux/zellij session.".to_string()
    };
    Ok(format!(
        "Swarm for \"{feature}\" — {} agent(s):\n{report}\nState: {}/.conductor/swarm.json\n{tail}",
        plan.items.len(),
        repo.display()
    ))
}

fn current_branch(repo: &Path) -> Option<String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if o.status.success() {
        Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        None
    }
}

/// Resolve the repository's default integration branch.
///
/// Hardcoding `"main"` breaks repos whose default branch is `master` (or anything
/// else): `git worktree add … main` then dies with `fatal: invalid reference: main`.
/// Resolution order: the remote's HEAD (`origin/HEAD`), then whichever of
/// `main`/`master` actually exists, then the current branch, then `"main"`.
pub fn default_base_branch(repo: &Path) -> String {
    // 1. The remote's default branch, e.g. "origin/master" → "master".
    if let Ok(o) = git_cmd(repo)
        .args(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
        .output()
        && o.status.success()
    {
        let s = String::from_utf8_lossy(&o.stdout);
        if let Some(branch) = s.trim().strip_prefix("origin/")
            && !branch.is_empty()
        {
            return branch.to_string();
        }
    }
    // 2. Whichever conventional default actually resolves in this repo.
    for cand in ["main", "master"] {
        if git_cmd(repo)
            .args(["rev-parse", "--verify", "--quiet", cand])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return cand.to_string();
        }
    }
    // 3. Fall back to the current branch, then the historical default.
    current_branch(repo).unwrap_or_else(|| "main".to_string())
}

/// Gate + merge a swarm's agent branches (swarm step 4). Reads `.conductor/swarm.json`,
/// runs the semantic conflict gate (`run_ci`) on each branch vs `base`, and — when
/// `do_merge` — merges the green ones into `base` IN ORDER, re-gating each against the
/// updated base (so agent N is checked against agents 1..N-1's merged work). A branch
/// with a blocking conflict is skipped, never merged. Without `do_merge` it only reports.
/// Materialize a git ref into a temp worktree and index it as an overlay.
async fn open_ref_overlay(repo: &Path, refname: &str) -> Result<(TempWorktree, OverlayGraph)> {
    let wt = TempWorktree::add(repo, refname)?;
    let sha = resolve_ref(repo, refname)?;
    let g = open_overlay(&Overlay {
        id: refname.to_string(),
        kind: OverlayKind::Ref,
        path: wt.path.clone(),
        sha,
    })
    .await?;
    Ok((wt, g))
}

pub async fn swarm_merge(
    repo: &Path,
    base: &str,
    fail_on: Severity,
    do_merge: bool,
) -> Result<String> {
    let data =
        std::fs::read_to_string(repo.join(".conductor").join("swarm.json")).map_err(|_| {
            anyhow::anyhow!(
                "no .conductor/swarm.json — start a squad first: gng squad new \"<feature>\""
            )
        })?;
    let json: serde_json::Value = serde_json::from_str(&data)?;
    let agents = json["agents"].as_array().cloned().unwrap_or_default();
    fn branch_has_commits(repo: &Path, base: &str, branch: &str) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["rev-list", "--count", &format!("{base}..{branch}")])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<u32>().ok())
            .is_some_and(|n| n > 0)
    }
    // Untracked files are excluded on purpose: gng writes its own scaffolding
    // (.gng.json, .mcp.json, CLAUDE.md, __pycache__) into every worktree, and that is
    // not the agent's work. Only modified tracked files count as unsaved work.
    fn worktree_is_dirty(worktree: &str) -> bool {
        if worktree.is_empty() {
            return false;
        }
        // gng rewrites .mcp.json (and friends) inside every worktree at setup. Where
        // those files are TRACKED — as .mcp.json is in this repo — they show up as
        // modified in every agent's tree, and an agent with nothing but that would be
        // blocked and told to commit a file gng wrote itself. Only the agent's own
        // work counts. Found by running a squad on a real codebase; a fixture repo
        // that does not track .mcp.json never surfaces it.
        Command::new("git")
            .arg("-C")
            .arg(worktree)
            .args(["status", "--porcelain", "--untracked-files=no"])
            .output()
            .ok()
            .is_some_and(|o| {
                String::from_utf8_lossy(&o.stdout).lines().any(|l| {
                    let path = l.get(3..).unwrap_or("").trim();
                    !path.is_empty() && !squad::is_gng_scaffolding(path)
                })
            })
    }
    if agents.is_empty() {
        anyhow::bail!("swarm.json has no agents");
    }
    if do_merge {
        match current_branch(repo) {
            Some(b) if b == base => {}
            other => anyhow::bail!(
                "checkout '{base}' before --run (currently on {}) so merges land on the integration branch",
                other.unwrap_or_else(|| "?".to_string())
            ),
        }
    }

    let mut report = String::new();
    // How much of `report` has already reached the user. Verdicts used to be buffered
    // and printed only after every branch was processed, so a run that died partway --
    // as one did merging 3 branches on a 456-file repo, because each merge re-indexes
    // the whole project -- printed NOTHING, not even the branches it had already merged
    // successfully. Flush after each branch so partial progress is always visible.
    let mut flushed = 0usize;
    let (mut merged, mut blocked) = (0usize, 0usize);

    // Open the base overlay ONCE and reuse it across every branch gate — avoids
    // re-indexing the (large, shared) base N times. Only re-open it after an actual
    // merge advances the base, so re-gating still sees the merged work.
    let (mut base_wt, mut g_base) = open_ref_overlay(repo, base).await?;

    let agent_count = agents.len();
    for (agent_idx, a) in agents.iter().enumerate() {
        let Some(branch) = a["branch"].as_str() else {
            continue;
        };
        // A branch with no commits is not "clean, safe to merge" — it is empty. If the
        // agent's worktree still holds uncommitted edits, merging lands nothing while
        // reporting success, and the next `squad kill` deletes the only copy of that work.
        if !branch_has_commits(repo, base, branch) {
            let wt = a["worktree"].as_str().unwrap_or_default();
            if worktree_is_dirty(wt) {
                report.push_str(&format!(
                    "  ⛔ {branch} — nothing committed, but its worktree has uncommitted \
                     changes. Commit them first (git -C {wt} add -A && git commit) — \
                     otherwise they are lost on `gng squad kill`.\n"
                ));
                blocked += 1;
                continue;
            }
            report.push_str(&format!("  · {branch} — nothing to merge (no commits)\n"));
            continue;
        }
        let head_wt = TempWorktree::add(repo, branch)?;
        let g_head = open_overlay(&Overlay {
            id: branch.to_string(),
            kind: OverlayKind::Ref,
            path: head_wt.path.clone(),
            sha: resolve_ref(repo, branch)?,
        })
        .await?;
        let found = conflicts(&g_base, &g_head).await?;
        drop(g_head);
        drop(head_wt);

        let blocking: Vec<&Conflict> = found.iter().filter(|c| c.severity >= fail_on).collect();
        if !blocking.is_empty() {
            report.push_str(&format!(
                "  ⛔ {branch} — {} conflict(s) vs {base}: {}\n",
                blocking.len(),
                blocking[0].reason
            ));
            blocked += 1;
            continue;
        }
        if do_merge {
            let m = Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["merge", "--no-edit", branch])
                .output();
            match m {
                Ok(o) if o.status.success() => {
                    report.push_str(&format!("  ✓ merged {branch}\n"));
                    merged += 1;
                    // Base advanced — re-open it so the next gate sees the merged work.
                    // Re-open the base so the NEXT branch's gate sees the merged work.
                    // Each re-open re-indexes the whole project (minutes on a real
                    // repo), so skip it after the last branch -- nothing reads it.
                    if agent_idx + 1 < agent_count {
                        drop(g_base);
                        drop(base_wt);
                        let reopened = open_ref_overlay(repo, base).await?;
                        base_wt = reopened.0;
                        g_base = reopened.1;
                    }
                }
                Ok(o) => {
                    report.push_str(&format!(
                        "  ✗ {branch} — git merge failed: {}\n",
                        String::from_utf8_lossy(&o.stderr).trim()
                    ));
                    blocked += 1;
                }
                Err(e) => {
                    report.push_str(&format!("  ✗ {branch} — {e}\n"));
                    blocked += 1;
                }
            }
        } else {
            report.push_str(&format!("  ✓ {branch} — clean vs {base}, safe to merge\n"));
        }
        if report.len() > flushed {
            eprint!("{}", &report[flushed..]);
            let _ = std::io::Write::flush(&mut std::io::stderr());
            flushed = report.len();
        }
    }
    drop(g_base);
    drop(base_wt);

    let head = if do_merge {
        format!("Swarm merge into {base} — {merged} merged, {blocked} blocked:")
    } else {
        format!("Swarm gate vs {base} (preview — add --run to merge the green branches):")
    };
    Ok(format!("{head}\n{report}"))
}

/// A `git` command rooted at `dir` for both its working directory and `-C`, so
/// it works regardless of the process's current directory (which other code — or,
/// under a parallel test suite, another test — may have changed or removed).
fn git_cmd(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.current_dir(dir).arg("-C").arg(dir);
    c
}

// ---------------------------------------------------------------------------
// T8 · symbol claims — advisory soft-locks so parallel agents see in-flight work
// ---------------------------------------------------------------------------

/// Default claim lifetime: 30 minutes.
pub const DEFAULT_CLAIM_TTL_SECS: u64 = 1800;

/// An advisory claim a worktree holds on a symbol it's about to edit.
struct Claim {
    worktree: PathBuf,
    /// HEAD sha when claimed — the claim auto-clears once this worktree moves past it.
    head_sha: String,
    ts: u64,
    ttl: u64,
    note: Option<String>,
}

/// Outcome of a claim attempt.
#[derive(Debug, serde::Serialize)]
pub struct ClaimOutcome {
    pub claimed: bool,
    /// Set when the claim was refused — describes the current holder.
    pub existing: Option<ExistingClaim>,
}

#[derive(Debug, serde::Serialize)]
pub struct ExistingClaim {
    pub worktree: String,
    pub age_seconds: u64,
    pub note: Option<String>,
}

fn claims() -> &'static Mutex<HashMap<String, Claim>> {
    static C: OnceLock<Mutex<HashMap<String, Claim>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A claim is stale once its TTL elapses or the claiming worktree's HEAD advances
/// past the sha it was claimed at (i.e. the work was committed). No commit hook
/// exists in the watcher, so staleness is checked lazily on each attempt.
fn claim_is_stale(c: &Claim, now: u64) -> bool {
    if now.saturating_sub(c.ts) > c.ttl {
        return true;
    }
    match git_head_sha(&c.worktree) {
        Ok(h) => h != c.head_sha,
        Err(_) => true, // worktree vanished → stale
    }
}

/// Place an advisory claim on `symbol` for `worktree`. Returns `claimed: false`
/// with the current holder when another (live) worktree already holds it; a
/// stale claim (TTL expired or claimant committed) is silently taken over, and a
/// worktree re-claiming its own symbol always succeeds (refreshing the claim).
pub fn claim_symbol(
    worktree: &Path,
    symbol: &str,
    ttl_secs: u64,
    note: Option<String>,
) -> Result<ClaimOutcome> {
    let now = now_secs();
    let head = git_head_sha(worktree).unwrap_or_default();
    let mut store = claims().lock().unwrap();

    if let Some(existing) = store.get(symbol) {
        let same_worktree = canonical(&existing.worktree) == canonical(worktree);
        if !same_worktree && !claim_is_stale(existing, now) {
            return Ok(ClaimOutcome {
                claimed: false,
                existing: Some(ExistingClaim {
                    worktree: existing.worktree.display().to_string(),
                    age_seconds: now.saturating_sub(existing.ts),
                    note: existing.note.clone(),
                }),
            });
        }
    }

    store.insert(
        symbol.to_string(),
        Claim {
            worktree: worktree.to_path_buf(),
            head_sha: head,
            ts: now,
            ttl: ttl_secs,
            note,
        },
    );
    Ok(ClaimOutcome {
        claimed: true,
        existing: None,
    })
}

/// Render per-worktree conflict pairs as a text summary (for the MCP tool).
pub fn format_pairs(pairs: &[PairConflicts]) -> String {
    let total: usize = pairs.iter().map(|p| p.conflicts.len()).sum();
    if total == 0 {
        return "No semantic conflicts with other worktrees.".to_string();
    }
    let mut s = format!(
        "{total} semantic conflict(s) across {} comparison(s):\n",
        pairs.len()
    );
    for p in pairs {
        if p.conflicts.is_empty() {
            continue;
        }
        s.push_str(&format!("vs {} (base {}):\n", p.other, short_sha(&p.base)));
        for c in &p.conflicts {
            s.push_str(&format!(
                "  [{:?}] {} — {}\n",
                c.severity, c.symbol, c.reason
            ));
        }
    }
    s
}

fn resolve_ref(repo: &Path, refname: &str) -> Result<String> {
    let out = git_cmd(repo).args(["rev-parse", refname]).output()?;
    if !out.status.success() {
        anyhow::bail!("git rev-parse {refname} failed in {}", repo.display());
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

/// A temporary detached worktree, removed on drop.
struct TempWorktree {
    repo: PathBuf,
    path: PathBuf,
}

impl TempWorktree {
    fn add(repo: &Path, refname: &str) -> Result<Self> {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let safe: String = refname
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '_' })
            .collect();
        let path = std::env::temp_dir().join(format!(
            "gng-conductor-{}-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            n,
            safe
        ));
        let out = git_cmd(repo)
            .args(["worktree", "add", "--detach", "-q"])
            .arg(&path)
            .arg(refname)
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "git worktree add {refname} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(Self {
            repo: repo.to_path_buf(),
            path,
        })
    }
}

impl Drop for TempWorktree {
    fn drop(&mut self) {
        let _ = git_cmd(&self.repo)
            .args(["worktree", "remove", "--force"])
            .arg(&self.path)
            .output();
    }
}

/// Process-wide cache: overlay path → (tree signature, node count at that sig).
/// In-memory by design — the consumer is the long-lived coordinator daemon (T6);
/// a one-shot `--ci` run gets no benefit and pays nothing.
fn cache() -> &'static Mutex<HashMap<PathBuf, (String, usize)>> {
    static C: OnceLock<Mutex<HashMap<PathBuf, (String, usize)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Cacheable signature of an overlay's tree: the HEAD sha of a CLEAN git tree.
/// Returns `None` when the tree is dirty or not a git repo — those always
/// re-index (we can't trust a stale graph against uncommitted edits). The
/// `.gng` graph/config artifacts that indexing itself writes are ignored so a
/// freshly-indexed clean tree still counts as clean.
fn tree_signature(path: &Path) -> Option<String> {
    let head = git_head_sha(path).ok()?;
    let out = git_cmd(path)
        .args(["status", "--porcelain"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let porcelain = String::from_utf8_lossy(&out.stdout);
    let dirty = porcelain.lines().any(|line| {
        // porcelain format: two status chars, a space, then the path.
        let p = line.get(3..).unwrap_or("").trim();
        !p.is_empty() && !p.starts_with(".gng")
    });
    if dirty {
        return None;
    }
    Some(head)
}

/// Resolve the HEAD commit sha for a worktree/repo path.
fn git_head_sha(path: &Path) -> Result<String> {
    let out = git_cmd(path).args(["rev-parse", "HEAD"]).output()?;
    if !out.status.success() {
        anyhow::bail!("git rev-parse HEAD failed in {}", path.display());
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Routes every cozo overlay this test process opens (via
    /// `backend::resolve_cozo_path`) at a private per-process tempdir instead
    /// of the real, machine-wide `~/.cache/gng/projects`. Without this, every
    /// heavy conductor test writes into the SAME shared, ever-growing,
    /// disk-pressured cache directory as every other concurrent test (and any
    /// other `gng` process on the box) — a genuine source of the "disk I/O
    /// error" / wrong-signature flakiness under the full parallel suite.
    ///
    /// One-time init via `OnceLock`: the first caller (any thread) sets the
    /// env var once; `get_or_init` synchronizes that so no two threads race
    /// on the write, and the value is never mutated again afterward, so later
    /// concurrent reads from `resolve_cozo_path` are race-free too.
    fn test_cache_root() {
        static ROOT: OnceLock<PathBuf> = OnceLock::new();
        ROOT.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("gng-test-cache-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            // SAFETY: only ever written once, from inside `get_or_init`'s
            // internal synchronization — no concurrent writer can race this.
            unsafe {
                std::env::set_var("GNG_CACHE_ROOT", &dir);
            }
            dir
        });
    }

    /// Retry a transient overlay open. Under the full parallel suite the machine
    /// can briefly hit fd exhaustion (sqlite/cozo "unable to open database file")
    /// or spawn EAGAIN; these clear as other tests release resources. Mirrors the
    /// `git_output_retry` idiom already used here.
    async fn open_overlay_retry(ov: &Overlay) -> OverlayGraph {
        let mut last = String::new();
        for attempt in 0..15u64 {
            match open_overlay(ov).await {
                Ok(g) => return g,
                Err(e) => {
                    last = e.to_string();
                    tokio::time::sleep(std::time::Duration::from_millis(100 * (attempt + 1))).await;
                }
            }
        }
        panic!("open_overlay failed after 15 retries: {last}");
    }

    /// Build an overlay pointing at `dir` (no git needed — `open_overlay` only
    /// reads `overlay.path`).
    fn overlay_at(id: &str, dir: &Path) -> Overlay {
        Overlay {
            id: id.to_string(),
            kind: OverlayKind::Worktree,
            path: dir.to_path_buf(),
            sha: "test".to_string(),
        }
    }

    fn seed_repo(dir: &Path) {
        std::fs::write(
            dir.join("sample.rs"),
            "pub fn alpha() {}\npub fn beta() { alpha(); }\n",
        )
        .unwrap();
    }

    /// T1 gate: open two independent overlays; both must index to > 0 nodes.
    /// `quick_index` uses parallel parsers (`block_in_place`), so this needs the
    /// multi-threaded runtime, not the default current-thread test runtime.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_overlay_two_overlays_both_index_nonzero() {
        test_cache_root();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        seed_repo(a.path());
        seed_repo(b.path());

        let ga = open_overlay_retry(&overlay_at("a", a.path())).await;
        let gb = open_overlay_retry(&overlay_at("b", b.path())).await;

        assert!(ga.node_count > 0, "overlay a indexed 0 nodes");
        assert!(gb.node_count > 0, "overlay b indexed 0 nodes");
    }

    /// Make `dir` a git repo with one commit, so its tree is cacheable.
    fn git_output_retry(cmd: &mut std::process::Command) -> std::io::Result<std::process::Output> {
        // git can fail to *spawn* (EAGAIN/ENFILE) when the parallel test suite
        // saturates the machine. Retry spawn-level I/O errors only; a non-zero
        // git exit is returned as-is.
        let mut last: Option<std::io::Error> = None;
        for attempt in 0..8u64 {
            match cmd.output() {
                Ok(out) => return Ok(out),
                Err(e) => {
                    last = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(20 * (attempt + 1)));
                }
            }
        }
        Err(last.unwrap_or_else(|| std::io::Error::other("git failed to spawn")))
    }

    fn git_init_commit(dir: &Path) {
        let run = |args: &[&str]| {
            let ok = git_output_retry(git_cmd(dir).args(args))
                .expect("git failed to spawn")
                .status
                .success();
            assert!(ok, "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["add", "-A"]);
        run(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"]);
    }

    /// Regression: a repo whose default branch is `master` must NOT resolve to the
    /// hardcoded `main` — that's what made `gng squad merge` die with
    /// `git worktree add main failed: fatal: invalid reference: main`.
    #[test]
    fn default_base_branch_resolves_master_not_main() {
        let dir = tempfile::tempdir().unwrap();
        seed_repo(dir.path());
        git_init_commit(dir.path());
        // Force the branch name so this is deterministic regardless of the test
        // runner's git `init.defaultBranch`.
        git_run(dir.path(), &["branch", "-M", "master"]);
        assert_eq!(default_base_branch(dir.path()), "master");
    }

    /// When the repo genuinely uses `main`, we resolve `main`.
    #[test]
    fn default_base_branch_prefers_main_when_present() {
        let dir = tempfile::tempdir().unwrap();
        seed_repo(dir.path());
        git_init_commit(dir.path());
        git_run(dir.path(), &["branch", "-M", "main"]);
        assert_eq!(default_base_branch(dir.path()), "main");
    }

    /// Neither `main` nor `master` nor a remote → fall back to the current branch
    /// rather than emitting a ref that doesn't exist.
    #[test]
    fn default_base_branch_falls_back_to_current_branch() {
        let dir = tempfile::tempdir().unwrap();
        seed_repo(dir.path());
        git_init_commit(dir.path());
        git_run(dir.path(), &["branch", "-M", "trunk"]);
        assert_eq!(default_base_branch(dir.path()), "trunk");
    }

    /// T2 gate: a second open of an unchanged overlay hits cache (zero indexing).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_overlay_caches_unchanged_overlay() {
        test_cache_root();
        let dir = tempfile::tempdir().unwrap();
        seed_repo(dir.path());
        git_init_commit(dir.path());
        let ov = overlay_at("c", dir.path());

        let first = open_overlay_retry(&ov).await;
        assert!(!first.cache_hit, "first open must index");
        assert!(first.node_count > 0, "first open indexed 0 nodes");

        let second = open_overlay_retry(&ov).await;
        assert!(
            second.cache_hit,
            "second open of unchanged tree must hit cache (no re-index)"
        );
        assert_eq!(
            second.node_count, first.node_count,
            "cached node_count must match"
        );
    }

    /// Stage everything and commit (a second+ commit; repo already inited).
    fn git_commit_all(dir: &Path, msg: &str) {
        let run = |args: &[&str]| git_cmd(dir).args(args).output().unwrap().status.success();
        assert!(run(&["add", "-A"]));
        assert!(run(&[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            msg
        ]));
    }

    /// T3 gate: a signature change between two refs appears in the contract delta.
    #[test]
    fn contract_delta_flags_signature_change() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("lib.rs");
        std::fs::write(&f, "pub fn verify(token: String) -> bool { true }\n").unwrap();
        git_init_commit(dir.path());

        // Change the signature (add a parameter) and commit.
        std::fs::write(
            &f,
            "pub fn verify(token: String, scope: String) -> bool { true }\n",
        )
        .unwrap();
        git_commit_all(dir.path(), "change verify signature");

        let delta = contract_delta(dir.path(), "HEAD~1", "HEAD").expect("contract_delta");
        assert!(
            delta.iter().any(|b| b.name == "verify"),
            "expected 'verify' in contract delta, got {:?}",
            delta.iter().map(|b| b.name.clone()).collect::<Vec<_>>()
        );
    }

    /// Run a git command in `dir`, asserting success.
    fn git_run(dir: &Path, args: &[&str]) {
        let ok = git_output_retry(git_cmd(dir).args(args))
            .expect("git failed to spawn")
            .status
            .success();
        assert!(ok, "git {args:?} failed in {}", dir.display());
    }

    /// One repo, two worktrees: `branchA` changes `verify`'s signature; `branchB`
    /// adds `caller.rs`. With `with_caller`, that file calls `verify` (→ a clean
    /// git merge that breaks the build); otherwise it adds an unrelated fn.
    fn flagship(with_caller: bool) -> (tempfile::TempDir, Overlay, Overlay) {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(
            repo.join("lib.rs"),
            "pub fn verify(token: String) -> bool {\n    !token.is_empty()\n}\n",
        )
        .unwrap();
        git_init_commit(&repo);
        git_run(&repo, &["branch", "branchA"]);
        git_run(&repo, &["branch", "branchB"]);

        let wt_a = root.path().join("wtA");
        let wt_b = root.path().join("wtB");
        git_run(
            &repo,
            &["worktree", "add", "-q", wt_a.to_str().unwrap(), "branchA"],
        );
        git_run(
            &repo,
            &["worktree", "add", "-q", wt_b.to_str().unwrap(), "branchB"],
        );

        // branchA: change verify's signature (touches lib.rs only).
        std::fs::write(
            wt_a.join("lib.rs"),
            "pub fn verify(token: String, scope: String) -> bool {\n    !token.is_empty() && !scope.is_empty()\n}\n",
        )
        .unwrap();
        git_commit_all(&wt_a, "A: change verify signature");

        // branchB: keep verify's original signature and add a caller in the same
        // file (intra-file CALLS edge resolves deterministically — the cross-file
        // path is covered by the live binary smoke, which is timing-sensitive and
        // unreliable under the full suite's parallel oversubscription).
        let b_src = if with_caller {
            "pub fn verify(token: String) -> bool {\n    !token.is_empty()\n}\npub fn use_it() -> bool {\n    verify(String::new())\n}\n"
        } else {
            "pub fn verify(token: String) -> bool {\n    !token.is_empty()\n}\npub fn unrelated() -> bool {\n    true\n}\n"
        };
        std::fs::write(wt_b.join("lib.rs"), b_src).unwrap();
        git_commit_all(&wt_b, "B: add caller in same file");

        let ov_a = Overlay::worktree("branchA", &wt_a).unwrap();
        let ov_b = Overlay::worktree("branchB", &wt_b).unwrap();
        (root, ov_a, ov_b)
    }

    /// T4 flagship gate: A changes a signature, B has a caller of the old form →
    /// Conductor flags a BrokenCaller conflict. (Cross-file variant — the literal
    /// "clean git merge, broken build" demo — is exercised by the binary smoke.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflicts_flags_clean_merge_but_breaks() {
        test_cache_root();
        let (_root, ov_a, ov_b) = flagship(true);
        let ga = open_overlay(&ov_a).await.expect("open A");
        let gb = open_overlay(&ov_b).await.expect("open B");

        let found = conflicts(&ga, &gb).await.expect("conflicts");
        assert!(
            found
                .iter()
                .any(|c| c.symbol == "verify" && c.kind == ConflictKind::BrokenCaller),
            "expected a BrokenCaller conflict on `verify`, got {found:?}"
        );
    }

    /// T4 negative gate: independent edits (B touches an unrelated fn) → no conflict.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflicts_none_for_independent_edits() {
        test_cache_root();
        let (_root, ov_a, ov_b) = flagship(false);
        let ga = open_overlay(&ov_a).await.expect("open A");
        let gb = open_overlay(&ov_b).await.expect("open B");

        let found = conflicts(&ga, &gb).await.expect("conflicts");
        assert!(found.is_empty(), "expected no conflicts, got {found:?}");
    }

    /// Build a single repo with `branchA` (verify signature changed) and `branchB`
    /// (adds a file — calling verify if `with_caller`). `run_ci` makes its own
    /// worktrees, so no worktrees are created here.
    fn build_ci_repo(with_caller: bool) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(
            repo.join("lib.rs"),
            "pub fn verify(token: String) -> bool {\n    !token.is_empty()\n}\n",
        )
        .unwrap();
        git_init_commit(&repo);
        git_run(&repo, &["branch", "branchA"]);
        git_run(&repo, &["branch", "branchB"]);

        git_run(&repo, &["checkout", "-q", "branchA"]);
        std::fs::write(
            repo.join("lib.rs"),
            "pub fn verify(token: String, scope: String) -> bool {\n    !token.is_empty() && !scope.is_empty()\n}\n",
        )
        .unwrap();
        git_commit_all(&repo, "A: change verify signature");

        git_run(&repo, &["checkout", "-q", "branchB"]);
        // Caller in the same file as verify → intra-file edge, resolved
        // deterministically regardless of suite parallelism (see flagship note).
        let b_src = if with_caller {
            "pub fn verify(token: String) -> bool {\n    !token.is_empty()\n}\npub fn use_it() -> bool {\n    verify(String::new())\n}\n"
        } else {
            "pub fn verify(token: String) -> bool {\n    !token.is_empty()\n}\npub fn unrelated() -> bool {\n    true\n}\n"
        };
        std::fs::write(repo.join("lib.rs"), b_src).unwrap();
        git_commit_all(&repo, "B: add caller in same file");

        root
    }

    /// T5 gate: `run_ci` flags the flagship conflict and the gate trips (exit 1);
    /// independent edits produce no conflict and exit 0.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_ci_gate_trips_on_conflict_and_passes_when_clean() {
        test_cache_root();
        let conflicting = build_ci_repo(true);
        let repo = conflicting.path().join("repo");
        let report = run_ci(&repo, "branchA", "branchB").await.expect("run_ci");
        assert!(
            report.conflicts.iter().any(|c| c.symbol == "verify"),
            "expected a conflict on `verify`, got {report:?}"
        );
        assert_eq!(
            ci_exit_code(&report, DEFAULT_FAIL_ON),
            1,
            "gate should trip on the flagship conflict"
        );

        let clean = build_ci_repo(false);
        let repo = clean.path().join("repo");
        let report = run_ci(&repo, "branchA", "branchB").await.expect("run_ci");
        assert!(
            report.conflicts.is_empty(),
            "expected no conflicts, got {report:?}"
        );
        assert_eq!(
            ci_exit_code(&report, DEFAULT_FAIL_ON),
            0,
            "gate should pass"
        );
    }

    /// T7 gate: comparing current HEAD against an explicit conflicting ref flags it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worktree_conflicts_explicit_target() {
        test_cache_root();
        let holder = build_ci_repo(true); // HEAD ends on branchB (has the caller)
        let repo = holder.path().join("repo");
        let pairs = worktree_conflicts(&repo, &["branchA".to_string()])
            .await
            .expect("worktree_conflicts");
        assert!(
            pairs
                .iter()
                .any(|p| p.conflicts.iter().any(|c| c.symbol == "verify")),
            "expected a verify conflict vs branchA, got {pairs:?}"
        );
    }

    /// T7: auto-discovery lists the repo's *other* worktrees (not itself).
    #[test]
    fn other_worktrees_lists_added_worktrees() {
        let (root, _a, _b) = flagship(true); // creates wtA(branchA) + wtB(branchB)
        let repo = root.path().join("repo");
        let others = other_worktrees(&repo).expect("other_worktrees");
        assert!(others.iter().any(|w| w == "branchA"), "got {others:?}");
        assert!(others.iter().any(|w| w == "branchB"), "got {others:?}");
    }

    /// A minimal git repo with one commit (so HEAD resolves).
    fn init_repo(dir: &Path) {
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        git_init_commit(dir);
    }

    /// T8 gate: a live claim blocks a second worktree.
    #[test]
    fn claim_symbol_blocks_second_worktree() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        init_repo(a.path());
        init_repo(b.path());
        let sym = "claim_basic_alpha";

        let r1 = claim_symbol(a.path(), sym, 1800, Some("A working".into())).unwrap();
        assert!(r1.claimed, "first claim should succeed");

        let r2 = claim_symbol(b.path(), sym, 1800, None).unwrap();
        assert!(!r2.claimed, "second worktree must be blocked");
        assert!(r2.existing.is_some(), "blocked claim must name the holder");
    }

    /// T8 gate: the claim auto-clears once the claimant commits (HEAD advances).
    #[test]
    fn claim_symbol_clears_when_head_advances() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        init_repo(a.path());
        init_repo(b.path());
        let sym = "claim_stale_beta";

        assert!(claim_symbol(a.path(), sym, 1800, None).unwrap().claimed);

        // A commits → its HEAD advances past the claimed sha → claim goes stale.
        std::fs::write(a.path().join("f2.txt"), "y").unwrap();
        git_commit_all(a.path(), "advance HEAD");

        let r = claim_symbol(b.path(), sym, 1800, None).unwrap();
        assert!(
            r.claimed,
            "claim should clear after the claimant's HEAD advances"
        );
    }

    /// T10: comparing an overlay against itself yields no conflicts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflicts_self_vs_self_is_empty() {
        test_cache_root();
        let dir = tempfile::tempdir().unwrap();
        seed_repo(dir.path());
        git_init_commit(dir.path());
        let g = open_overlay(&Overlay::worktree("self", dir.path()).unwrap())
            .await
            .unwrap();
        let found = conflicts(&g, &g).await.unwrap();
        assert!(
            found.is_empty(),
            "self-vs-self must be empty, got {found:?}"
        );
    }

    /// T10: unrelated histories (no merge-base) degrade gracefully — no error, no
    /// false positives — even when the symbols would otherwise look conflicting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflicts_unrelated_histories_is_empty() {
        test_cache_root();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::write(
            a.path().join("lib.rs"),
            "pub fn verify(t: String, s: String) -> bool {\n    !t.is_empty() && !s.is_empty()\n}\n",
        )
        .unwrap();
        git_init_commit(a.path());
        std::fs::write(
            b.path().join("lib.rs"),
            "pub fn verify(t: String) -> bool {\n    !t.is_empty()\n}\npub fn use_it() -> bool {\n    verify(String::new())\n}\n",
        )
        .unwrap();
        git_init_commit(b.path());

        let ga = open_overlay(&Overlay::worktree("a", a.path()).unwrap())
            .await
            .unwrap();
        let gb = open_overlay(&Overlay::worktree("b", b.path()).unwrap())
            .await
            .unwrap();
        let found = conflicts(&ga, &gb).await.unwrap();
        assert!(
            found.is_empty(),
            "unrelated histories must degrade to empty, got {found:?}"
        );
    }

    /// T9 precision: when both sides make the *same* signature change (and B adds
    /// a caller of the new form), the graph signatures agree → no conflict.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflicts_suppressed_when_both_sides_agree() {
        test_cache_root();
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(
            repo.join("lib.rs"),
            "pub fn verify(token: String) -> bool {\n    !token.is_empty()\n}\n",
        )
        .unwrap();
        git_init_commit(&repo);
        git_run(&repo, &["branch", "branchA"]);
        git_run(&repo, &["branch", "branchB"]);

        let new_sig = "pub fn verify(token: String, scope: String) -> bool {\n    !token.is_empty() && !scope.is_empty()\n}\n";
        git_run(&repo, &["checkout", "-q", "branchA"]);
        std::fs::write(repo.join("lib.rs"), new_sig).unwrap();
        git_commit_all(&repo, "A: new sig");

        git_run(&repo, &["checkout", "-q", "branchB"]);
        std::fs::write(repo.join("lib.rs"), new_sig).unwrap(); // SAME change
        std::fs::write(
            repo.join("caller.rs"),
            "pub fn use_it() -> bool {\n    verify(String::new(), String::new())\n}\n",
        )
        .unwrap();
        git_commit_all(&repo, "B: same sig + caller");

        let report = run_ci(&repo, "branchA", "branchB").await.expect("run_ci");
        assert!(
            report.conflicts.is_empty(),
            "consistent edits on both sides must not conflict, got {report:?}"
        );
    }

    /// T6 gate: the daemon answers ping and conflict queries over its unix socket.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_serves_conflicts_over_socket() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        test_cache_root();

        let holder = build_ci_repo(true);
        let repo = holder.path().join("repo");
        let socket = holder.path().join("cond.sock");

        // Under the full parallel suite the machine can be saturated: the spawned
        // `serve` task may be starved or fail to bind (EMFILE). Respawn the server
        // up to 3 times, each with a generous (~5s) connect window, cleaning any
        // stale socket between attempts.
        let mut stream = None;
        let mut handle = None;
        'connect: for _serve_attempt in 0..3u32 {
            let (r, s) = (repo.clone(), socket.clone());
            let h = tokio::spawn(async move {
                let _ = serve(r, s).await;
            });
            for _ in 0..200 {
                if let Ok(st) = tokio::net::UnixStream::connect(&socket).await {
                    stream = Some(st);
                    handle = Some(h);
                    break 'connect;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            h.abort();
            let _ = std::fs::remove_file(&socket);
        }
        let stream = stream.expect("could not connect to daemon socket after 3 serve attempts");
        let handle = handle.unwrap();
        let (read, mut write) = stream.into_split();
        write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"conductor/ping\"}\n")
            .await
            .unwrap();
        write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"conductor/conflicts\",\"params\":{\"base\":\"branchA\",\"head\":\"branchB\"}}\n")
            .await
            .unwrap();
        write.flush().await.unwrap();

        let mut lines = BufReader::new(read).lines();
        let ping = lines.next_line().await.unwrap().unwrap();
        assert!(ping.contains("\"ok\":true"), "bad ping response: {ping}");
        let conflicts = lines.next_line().await.unwrap().unwrap();
        assert!(
            conflicts.contains("verify"),
            "expected verify conflict over socket, got {conflicts}"
        );

        handle.abort();
    }
}
