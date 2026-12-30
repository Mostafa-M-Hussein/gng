//! Backend dispatch: unifies FalkorDB and CozoDB under a single `Store` enum.
//!
//! Watcher, MCP server, and CLI all call into `Store` — the enum routes each
//! method to the appropriate backend implementation. This avoids parallel
//! codepaths while keeping both backends available.
//!
//! ## Backend selection
//!
//! Controlled by `ProjectConfig.backend` (stored in `.code-graph.json`):
//! - `"cozo"` (default for new projects) — embedded, zero-install
//! - `"falkor"` — Redis module, requires Docker/native Redis
//!
//! Users can opt into FalkorDB via `gng init --backend falkor` if they want
//! the web UI, multi-client support, or are migrating an existing project.

use crate::cozo_store::CozoStore;
use crate::graph::GraphChanges;
use crate::store::{
    GraphStats, GraphStore, ImpactAnalysis, InsightNode, KnowledgeNode, RouteTrace, SmeltTriple,
    SymbolReference, TypeUsage,
};

#[allow(unused_imports)]
use crate::store::{AffectedNode, TraceNode};
use anyhow::Result;
use std::path::Path;
use std::sync::Arc;

/// Unified store that dispatches to the underlying graph backend.
pub enum Store {
    Falkor(GraphStore),
    Cozo(CozoStore),
}

/// A synthesized narrative biography for a single code entity.
///
/// One row per `(entity_id, level)` — see the `biography` Cozo relation.
/// `bio_hash` is a digest of the synthesis input facts; the synthesis
/// pipeline skips an entity when the recomputed hash matches the stored
/// value. `bio_vector` is the embedding of `bio_text` and is empty until a
/// later phase populates it.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Biography {
    pub entity_id: String,
    pub level: String,
    pub bio_text: String,
    pub bio_vector: Vec<f32>,
    pub bio_hash: String,
    pub bio_model: String,
    pub bio_updated_at: String,
}

#[allow(dead_code)]
impl Store {
    /// Clone the handle for the cozo backend, which shares one open database
    /// (cozo's `DbInstance` is `Arc`-backed). Returns `None` for Falkor, whose
    /// client/server model has no local-file open contention, so callers open a
    /// fresh connection instead. Lets the daemon open cozo once and share it
    /// across the query path, startup indexer, and watcher.
    pub fn try_clone_cozo(&self) -> Option<Store> {
        match self {
            Store::Cozo(cs) => Some(Store::Cozo(cs.clone())),
            Store::Falkor(_) => None,
        }
    }

    pub fn is_cozo(&self) -> bool {
        matches!(self, Store::Cozo(_))
    }

    /// Borrow the underlying Cozo store, if this is the Cozo backend.
    /// Used by the pattern-reasoning layer (Datalog engine is Cozo-only).
    pub fn cozo(&self) -> Option<&CozoStore> {
        match self {
            Store::Cozo(s) => Some(s),
            _ => None,
        }
    }

    pub fn is_falkor(&self) -> bool {
        matches!(self, Store::Falkor(_))
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            Store::Falkor(_) => "falkor",
            Store::Cozo(_) => "cozo",
        }
    }

    // =========================================================================
    // INDEXING
    // =========================================================================

    pub async fn apply_changes(&self, changes: &GraphChanges) -> Result<()> {
        match self {
            Store::Falkor(s) => s.apply_changes(changes).await,
            Store::Cozo(s) => s.apply_changes(changes),
        }
    }

    /// Watch-mode hot path: only writes the diff against current state.
    /// Falkor backend doesn't implement diff yet, so it falls back to
    /// the full delete-and-reinsert path.
    pub async fn apply_changes_diff(&self, changes: &GraphChanges) -> Result<()> {
        match self {
            Store::Falkor(s) => s.apply_changes(changes).await,
            Store::Cozo(s) => s.apply_changes_diff(changes),
        }
    }

    pub async fn apply_changes_insert_only(&self, changes: &GraphChanges) -> Result<()> {
        match self {
            Store::Falkor(s) => s.apply_changes_insert_only(changes).await,
            Store::Cozo(s) => s.apply_changes_insert_only(changes),
        }
    }

    pub async fn sweep_orphan_edges(&self) -> Result<()> {
        match self {
            Store::Falkor(_) => Ok(()), // DETACH DELETE already cascades
            Store::Cozo(s) => s.sweep_orphan_edges(),
        }
    }

    pub async fn delete_file_data(&self, file_path: &str) -> Result<()> {
        match self {
            Store::Falkor(s) => s.delete_file_data(file_path).await,
            Store::Cozo(s) => s.delete_file_data(file_path),
        }
    }

    pub async fn file_has_nodes(&self, file_path: &str) -> Result<bool> {
        match self {
            Store::Falkor(s) => s.file_has_nodes(file_path).await,
            Store::Cozo(s) => s.file_has_nodes(file_path),
        }
    }

    pub async fn get_indexed_files(&self) -> Result<Vec<String>> {
        match self {
            Store::Falkor(s) => s.get_indexed_files().await,
            Store::Cozo(s) => s.get_indexed_files(),
        }
    }

    pub fn get_pending_calls(&self) -> Arc<std::sync::Mutex<Vec<(String, String, usize)>>> {
        match self {
            Store::Falkor(s) => s.get_pending_calls(),
            Store::Cozo(s) => s.get_pending_calls(),
        }
    }

    pub async fn resolve_pending_calls(&self) -> Result<usize> {
        match self {
            Store::Falkor(s) => s.resolve_pending_calls().await,
            Store::Cozo(s) => s.resolve_pending_calls(),
        }
    }

    pub fn get_pending_inheritance(&self) -> Arc<std::sync::Mutex<Vec<(String, String, String)>>> {
        match self {
            Store::Falkor(s) => s.get_pending_inheritance(),
            Store::Cozo(s) => s.get_pending_inheritance(),
        }
    }

    pub async fn resolve_pending_inheritance(&self) -> Result<usize> {
        match self {
            Store::Falkor(s) => s.resolve_pending_inheritance().await,
            Store::Cozo(s) => s.resolve_pending_inheritance(),
        }
    }

    pub async fn get_stats(&self) -> Result<GraphStats> {
        match self {
            Store::Falkor(s) => s.get_stats().await,
            Store::Cozo(s) => s.get_stats(),
        }
    }

    // =========================================================================
    // QUERIES
    // =========================================================================

    pub async fn get_callers(&self, name: &str) -> Result<Vec<String>> {
        match self {
            Store::Falkor(s) => s.get_callers(name).await,
            Store::Cozo(s) => s.get_callers(name),
        }
    }

    /// Returns `(caller_name, caller_file, caller_definition_line, call_site_line)`.
    /// The 4th element is the 1-indexed line where the call expression appears
    /// in the caller's body (Cozo backend only — Falkor returns 0 until that
    /// backend is taught to persist call_line).
    pub async fn get_callers_with_locations(
        &self,
        name: &str,
    ) -> Result<Vec<(String, String, i64, i64)>> {
        match self {
            Store::Falkor(s) => s.get_callers_with_locations(name).await,
            Store::Cozo(s) => s.get_callers_with_locations(name),
        }
    }

    pub async fn get_callees(&self, name: &str) -> Result<Vec<String>> {
        match self {
            Store::Falkor(s) => s.get_callees(name).await,
            Store::Cozo(s) => s.get_callees(name),
        }
    }

    /// (file_path, import_text) pairs whose import statement matches `needle`.
    /// Replaces the previous grep-based `code_imports` with a graph traversal.
    /// Cozo backend only — Falkor returns an empty Vec (handler then falls
    /// back to ripgrep behavior).
    pub async fn get_files_importing(&self, needle: &str) -> Result<Vec<(String, String)>> {
        match self {
            Store::Falkor(_) => Ok(Vec::new()),
            Store::Cozo(s) => s.get_files_importing(needle),
        }
    }

    /// Returns `(callee_name, callee_file, callee_definition_line, call_site_line)`.
    /// See `get_callers_with_locations` for the call_site_line semantics.
    pub async fn get_callees_with_locations(
        &self,
        name: &str,
    ) -> Result<Vec<(String, String, i64, i64)>> {
        match self {
            Store::Falkor(s) => s.get_callees_with_locations(name).await,
            Store::Cozo(s) => s.get_callees_with_locations(name),
        }
    }

    pub async fn get_cross_file_call_edges(&self) -> Result<Vec<(String, String)>> {
        match self {
            Store::Falkor(s) => s.get_cross_file_call_edges().await,
            Store::Cozo(s) => s.get_cross_file_call_edges(),
        }
    }

    pub async fn get_file_elements(&self, file_path: &str) -> Result<Vec<String>> {
        match self {
            Store::Falkor(s) => s.get_file_elements(file_path).await,
            Store::Cozo(s) => s.get_file_elements(file_path),
        }
    }

    pub async fn query_all_nodes(&self) -> Result<Vec<(String, String, String, String, i64, i64)>> {
        match self {
            Store::Falkor(s) => s.query_all_nodes().await,
            Store::Cozo(s) => s.query_all_nodes(),
        }
    }

    // Narrow node queries: see `CozoStore`. FalkorDB runs as its own server, so
    // there the filtering happens here.

    pub async fn query_nodes_name_contains(
        &self,
        needle: &str,
    ) -> Result<Vec<(String, String, String, String, i64, i64)>> {
        match self {
            Store::Falkor(s) => {
                let mut nodes = s.query_all_nodes().await?;
                nodes.retain(|n| n.1.contains(needle));
                Ok(nodes)
            }
            Store::Cozo(s) => s.query_nodes_name_contains(needle),
        }
    }

    pub async fn query_nodes_name_contains_ignore_case(
        &self,
        needle: &str,
    ) -> Result<Vec<(String, String, String, String, i64, i64)>> {
        match self {
            Store::Falkor(s) => {
                let needle = needle.to_lowercase();
                let mut nodes = s.query_all_nodes().await?;
                nodes.retain(|n| n.1.to_lowercase().contains(&needle));
                Ok(nodes)
            }
            Store::Cozo(s) => s.query_nodes_name_contains_ignore_case(needle),
        }
    }

    pub async fn query_nodes_path_contains(
        &self,
        needle: &str,
    ) -> Result<Vec<(String, String, String, String, i64, i64)>> {
        match self {
            Store::Falkor(s) => {
                let mut nodes = s.query_all_nodes().await?;
                nodes.retain(|n| n.3.contains(needle));
                Ok(nodes)
            }
            Store::Cozo(s) => s.query_nodes_path_contains(needle),
        }
    }

    /// Paths of up to `limit` indexed files.
    pub async fn query_file_paths(&self, limit: usize) -> Result<Vec<String>> {
        match self {
            Store::Falkor(s) => Ok(s
                .query_all_nodes()
                .await?
                .into_iter()
                .filter(|n| n.2 == "FILE" && !n.3.is_empty())
                .map(|n| n.3)
                .take(limit)
                .collect()),
            Store::Cozo(s) => s.query_file_paths(limit),
        }
    }

    pub async fn count_nodes_by_type(&self) -> Result<std::collections::HashMap<String, usize>> {
        match self {
            Store::Falkor(s) => {
                let mut counts = std::collections::HashMap::new();
                for node in s.query_all_nodes().await? {
                    *counts.entry(node.2).or_insert(0) += 1;
                }
                Ok(counts)
            }
            Store::Cozo(s) => s.count_nodes_by_type(),
        }
    }

    pub async fn query_all_edges(&self) -> Result<Vec<(String, String, String, i64)>> {
        match self {
            Store::Falkor(s) => s.query_all_edges().await,
            Store::Cozo(s) => s.query_all_edges(),
        }
    }

    pub async fn query_fn_nodes(&self) -> Result<Vec<(String, String, String, i64, i64)>> {
        match self {
            Store::Falkor(s) => s.query_fn_nodes().await,
            Store::Cozo(s) => s.query_fn_nodes(),
        }
    }

    /// (source_id, target_id, call_site_line). Used to build the in-memory
    /// call_graph_cache that backs code_callers / code_callees.
    pub async fn query_calls_edges(&self) -> Result<Vec<(String, String, i64)>> {
        match self {
            Store::Falkor(s) => s.query_calls_edges().await,
            Store::Cozo(s) => s.query_calls_edges(),
        }
    }

    // =========================================================================
    // KNOWLEDGE
    // =========================================================================

    pub async fn knowledge_save(
        &self,
        subject: &str,
        note: &str,
        links: &[String],
        tags: &[String],
    ) -> Result<usize> {
        match self {
            Store::Falkor(s) => s.knowledge_save(subject, note, links, tags).await,
            Store::Cozo(s) => s.knowledge_save(subject, note, links, tags),
        }
    }

    pub async fn knowledge_read(&self, subject: &str) -> Result<Option<KnowledgeNode>> {
        match self {
            Store::Falkor(s) => s.knowledge_read(subject).await,
            Store::Cozo(s) => s.knowledge_read(subject),
        }
    }

    pub async fn knowledge_search(&self, query: &str) -> Result<Vec<KnowledgeNode>> {
        match self {
            Store::Falkor(s) => s.knowledge_search(query).await,
            Store::Cozo(s) => s.knowledge_search(query),
        }
    }

    pub async fn knowledge_list(&self) -> Result<Vec<KnowledgeNode>> {
        match self {
            Store::Falkor(s) => s.knowledge_list().await,
            Store::Cozo(s) => s.knowledge_list(),
        }
    }

    pub async fn knowledge_delete(&self, subject: &str) -> Result<bool> {
        match self {
            Store::Falkor(s) => s.knowledge_delete(subject).await,
            Store::Cozo(s) => s.knowledge_delete(subject),
        }
    }

    pub async fn knowledge_for_symbol(&self, symbol_name: &str) -> Result<Vec<KnowledgeNode>> {
        match self {
            Store::Falkor(s) => s.knowledge_for_symbol(symbol_name).await,
            Store::Cozo(s) => s.knowledge_for_symbol(symbol_name),
        }
    }

    // =========================================================================
    // SMELT INSIGHTS
    // =========================================================================

    pub async fn insight_save(&self, triple: &SmeltTriple, source_hash: &str) -> Result<bool> {
        match self {
            Store::Falkor(s) => s.insight_save(triple, source_hash).await,
            Store::Cozo(s) => s.insight_save(triple, source_hash),
        }
    }

    pub async fn insight_search(
        &self,
        query: &str,
        min_confidence: f64,
    ) -> Result<Vec<InsightNode>> {
        match self {
            Store::Falkor(s) => s.insight_search(query, min_confidence).await,
            Store::Cozo(s) => s.insight_search(query, min_confidence),
        }
    }

    pub async fn insights_for_symbol(&self, symbol_name: &str) -> Result<Vec<InsightNode>> {
        match self {
            Store::Falkor(s) => s.insights_for_symbol(symbol_name).await,
            Store::Cozo(s) => s.insights_for_symbol(symbol_name),
        }
    }

    pub async fn insight_prune(&self, max_age_days: u32, min_confidence: f64) -> Result<usize> {
        match self {
            Store::Falkor(s) => s.insight_prune(max_age_days, min_confidence).await,
            Store::Cozo(s) => s.insight_prune(max_age_days, min_confidence),
        }
    }

    pub async fn insight_stats(&self) -> Result<(usize, usize, usize)> {
        match self {
            Store::Falkor(s) => s.insight_stats().await,
            Store::Cozo(s) => s.insight_stats(),
        }
    }

    // =========================================================================
    // ADVANCED QUERIES — now supported on BOTH backends
    // =========================================================================

    pub async fn find_all_references(&self, name: &str) -> Result<Vec<SymbolReference>> {
        match self {
            Store::Falkor(s) => s.find_all_references(name).await,
            Store::Cozo(s) => s.find_all_references(name),
        }
    }

    pub async fn get_impact_analysis(&self, name: &str, depth: u32) -> Result<ImpactAnalysis> {
        match self {
            Store::Falkor(s) => s.get_impact_analysis(name, depth).await,
            Store::Cozo(s) => s.get_impact_analysis(name, depth),
        }
    }

    pub async fn get_route_trace(&self, route: &str, method: Option<&str>) -> Result<RouteTrace> {
        match self {
            Store::Falkor(s) => s.get_route_trace(route, method).await,
            Store::Cozo(s) => s.get_route_trace(route, method),
        }
    }

    pub async fn get_type_usages(
        &self,
        type_name: &str,
        usage_kind: Option<&str>,
    ) -> Result<Vec<TypeUsage>> {
        match self {
            Store::Falkor(s) => s.get_type_usages(type_name, usage_kind).await,
            Store::Cozo(s) => s.get_type_usages(type_name, usage_kind),
        }
    }

    // =========================================================================
    // DOC LAYER — external document indexing (Cozo only)
    // =========================================================================

    pub async fn doc_insert(
        &self,
        meta: &crate::doc_parser::DocMeta,
        chunks: &[crate::doc_parser::DocChunk],
    ) -> Result<()> {
        match self {
            Store::Falkor(_) => Err(anyhow::anyhow!(
                "doc_index requires Cozo backend. Run: gng init . --backend cozo"
            )),
            Store::Cozo(s) => s.doc_insert(meta, chunks),
        }
    }

    pub async fn doc_list(&self) -> Result<Vec<(String, String, usize)>> {
        match self {
            Store::Falkor(_) => Ok(vec![]),
            Store::Cozo(s) => s.doc_list(),
        }
    }

    pub async fn doc_toc(&self, doc_id: &str) -> Result<Vec<(usize, String)>> {
        match self {
            Store::Falkor(_) => Ok(vec![]),
            Store::Cozo(s) => s.doc_toc(doc_id),
        }
    }

    pub async fn doc_get(&self, doc_id: &str, section: &str) -> Result<Vec<String>> {
        match self {
            Store::Falkor(_) => Ok(vec![]),
            Store::Cozo(s) => s.doc_get(doc_id, section),
        }
    }

    pub async fn doc_query(
        &self,
        doc_id: &str,
        keyword: &str,
    ) -> Result<Vec<(usize, String, String)>> {
        match self {
            Store::Falkor(_) => Ok(vec![]),
            Store::Cozo(s) => s.doc_query(doc_id, keyword),
        }
    }

    /// Export every indexed document in full, for syncing to an external
    /// consumer. See `CozoStore::doc_export_all`.
    #[allow(clippy::type_complexity)]
    pub async fn doc_export_all(
        &self,
    ) -> Result<
        Vec<(
            String,
            String,
            String,
            Vec<(usize, String, String, usize, String)>,
        )>,
    > {
        match self {
            Store::Falkor(_) => Ok(vec![]),
            Store::Cozo(s) => s.doc_export_all(),
        }
    }

    // =========================================================================
    // EMBEDDINGS (Cozo only for v1 — Falkor support coming later)
    // =========================================================================

    pub fn supports_embeddings(&self) -> bool {
        true // both backends now support embeddings
    }

    pub async fn upsert_embedding(
        &self,
        symbol_id: &str,
        model: &str,
        vector: &[f32],
        hash: &str,
    ) -> Result<()> {
        match self {
            Store::Cozo(s) => s.upsert_embedding(symbol_id, model, vector, hash),
            Store::Falkor(s) => s.upsert_embedding(symbol_id, model, vector, hash).await,
        }
    }

    pub async fn get_embedding_hash(&self, symbol_id: &str, model: &str) -> Result<Option<String>> {
        match self {
            Store::Cozo(s) => s.get_embedding_hash(symbol_id, model),
            Store::Falkor(s) => s.get_embedding_hash(symbol_id, model).await,
        }
    }

    pub async fn load_embeddings_for_model(&self, model: &str) -> Result<Vec<(String, Vec<f32>)>> {
        match self {
            Store::Cozo(s) => s.load_embeddings_for_model(model),
            Store::Falkor(s) => s.load_embeddings_for_model(model).await,
        }
    }

    pub async fn embedding_count(&self, model: &str) -> Result<usize> {
        match self {
            Store::Cozo(s) => s.embedding_count(model),
            Store::Falkor(s) => s.embedding_count(model).await,
        }
    }

    pub async fn wipe_embeddings(&self) -> Result<()> {
        match self {
            Store::Cozo(s) => s.wipe_embeddings(),
            Store::Falkor(s) => s.wipe_embeddings().await,
        }
    }

    pub async fn query_symbols_for_embedding(
        &self,
    ) -> Result<Vec<(String, String, String, String, String)>> {
        match self {
            Store::Cozo(s) => s.query_symbols_for_embedding(),
            Store::Falkor(s) => s.query_symbols_for_embedding().await,
        }
    }

    // =========================================================================
    // BIOGRAPHIES
    // =========================================================================

    /// Insert or replace the biography for an entity at a given level.
    pub async fn upsert_biography(
        &self,
        entity_id: &str,
        level: &str,
        bio_text: &str,
        bio_vector: &[f32],
        bio_hash: &str,
        bio_model: &str,
    ) -> Result<()> {
        match self {
            Store::Cozo(s) => {
                s.upsert_biography(entity_id, level, bio_text, bio_vector, bio_hash, bio_model)
            }
            Store::Falkor(s) => {
                s.upsert_biography(entity_id, level, bio_text, bio_vector, bio_hash, bio_model)
                    .await
            }
        }
    }

    /// Fetch the stored biography for an entity at a given level, if any.
    pub async fn get_biography(&self, entity_id: &str, level: &str) -> Result<Option<Biography>> {
        match self {
            Store::Cozo(s) => s.get_biography(entity_id, level),
            Store::Falkor(s) => s.get_biography(entity_id, level).await,
        }
    }

    /// Fetch just the stored `bio_hash` — the cheap gating primitive that lets
    /// the synthesis pipeline skip entities whose input facts are unchanged.
    pub async fn get_biography_hash(&self, entity_id: &str, level: &str) -> Result<Option<String>> {
        match self {
            Store::Cozo(s) => s.get_biography_hash(entity_id, level),
            Store::Falkor(s) => s.get_biography_hash(entity_id, level).await,
        }
    }

    pub async fn get_symbol_meta(
        &self,
        symbol_id: &str,
    ) -> Result<Option<(String, String, String, i64, String)>> {
        match self {
            Store::Cozo(s) => s.get_symbol_meta(symbol_id),
            Store::Falkor(s) => s.get_symbol_meta(symbol_id).await,
        }
    }
}

/// Resolve where the cozo graph for a project should live.
///
/// Default: `~/.cache/gng/projects/<sanitized-name>/graph.cozo`. Storing the
/// graph outside the project tree means git operations on the project
/// (especially `git reset --hard` after a stray `git add .`) can't wipe the
/// indexed graph. On first call we migrate from the legacy
/// `<project>/.gng/graph.cozo` so existing users don't lose state.
pub fn resolve_cozo_path(project_root: &Path) -> std::path::PathBuf {
    // Test-only escape hatch: route the cache root at a private per-process
    // tempdir instead of the real, machine-wide `~/.cache/gng/projects`.
    // Without this, every conductor/ganglion test that opens an overlay
    // writes into the SAME shared, ever-growing, disk-pressured directory as
    // every other concurrent test (and any other `gng` process on the box),
    // which is a genuine source of disk-I/O flakiness under the full
    // parallel suite. See `conductor::tests::test_cache_root`.
    if std::env::var("GNG_CACHE_ROOT").is_ok() {
        return finish_resolve_cozo_path(project_root, default_cache_root());
    }
    // Ephemeral project roots — anything under the system temp dir: PR
    // checkouts under `gng analyze`, `--no-watch` throwaway serves, test
    // fixtures — keep their cache INSIDE that temp dir, so it is reclaimed
    // along with the directory it describes.
    //
    // Sending them to the shared machine-wide cache leaks a graph per
    // invocation that nothing ever collects: the temp project is deleted, but
    // its ~156 MB cache (a preallocated cozo db + its WAL) lives on forever
    // under a hashed name that can no longer be traced back to anything.
    if is_ephemeral_root(project_root) {
        let cache_root = project_root.join(".gng-cache").join("projects");
        return finish_resolve_cozo_path(project_root, cache_root);
    }
    finish_resolve_cozo_path(project_root, default_cache_root())
}

/// The machine-wide cache root: `~/.cache/gng/projects`, or `$GNG_CACHE_ROOT`
/// when set. Shared by path resolution and [`prune_stale_caches`] so the two
/// can never disagree about where caches live.
pub fn default_cache_root() -> std::path::PathBuf {
    use std::path::PathBuf;
    if let Ok(root) = std::env::var("GNG_CACHE_ROOT") {
        return PathBuf::from(root).join("projects");
    }
    dirs::cache_dir()
        .map(|c| c.join("gng").join("projects"))
        .unwrap_or_else(|| {
            // No cache dir resolvable (rare on Linux/Mac/Windows). Fall back
            // to a stable location under $HOME so we still escape the project
            // tree.
            dirs::home_dir()
                .map(|h| h.join(".gng-cache").join("projects"))
                .unwrap_or_else(|| PathBuf::from("/tmp/gng-cache/projects"))
        })
}

/// Is this project root a throwaway directory under the system temp dir?
///
/// Compared on canonicalized paths so a symlinked temp dir (`/tmp` →
/// `/private/tmp` on macOS) still matches.
fn is_ephemeral_root(project_root: &Path) -> bool {
    let tmp = std::env::temp_dir();
    let tmp = tmp.canonicalize().unwrap_or(tmp);
    let root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    root.starts_with(&tmp)
}

/// The base-repo root a squad worktree agent's graph is SEEDED from, taken from
/// `GNG_GRAPH_SCOPE` (written into the worktree's `.mcp.json` by
/// `conductor::squad::write_force_mcp`). `None` for a normal, non-shared server;
/// an empty value is treated as unset.
pub fn shared_graph_root() -> Option<std::path::PathBuf> {
    std::env::var("GNG_GRAPH_SCOPE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
}

/// Seed a squad worktree's own graph from the base repo's already-built graph so
/// the agent starts with the full graph and the incremental indexer only reparses
/// its OWN changed files — "index once" for the squad while each agent keeps a
/// writable graph that reflects its edits. Uses cozo's `backup_db`, a consistent
/// snapshot that is safe even while the base daemon writes. Best-effort and
/// idempotent: returns `Ok(false)` (do a normal index) when the worktree already
/// has a graph or the base has none.
pub fn seed_worktree_graph_from_base(base_root: &Path, worktree_root: &Path) -> Result<bool> {
    let own = resolve_cozo_path(worktree_root);
    if own.exists() {
        return Ok(false); // already have a graph — nothing to seed
    }
    let base = resolve_cozo_path(base_root);
    if !base.exists() {
        return Ok(false); // no base graph to copy from
    }
    if let Some(parent) = own.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Consistent snapshot copy of the base graph (backup_db requires an empty
    // target, which `own` is since it does not exist yet).
    let base_store = CozoStore::new_read_only(&base)?;
    base_store.backup_to(&own)?;
    // Copy the change-detection sidecar (keyed on RELATIVE paths, identical
    // across worktrees) so the incremental index only reparses the agent's diffs.
    let base_state = base.with_file_name("index_state.json");
    let own_state = own.with_file_name("index_state.json");
    if base_state.exists() {
        let _ = std::fs::copy(&base_state, &own_state);
    }
    Ok(true)
}

fn finish_resolve_cozo_path(
    project_root: &Path,
    cache_root: std::path::PathBuf,
) -> std::path::PathBuf {
    // Use the canonicalized basename + a short hash of the full path, so two
    // projects named "astro" living in different places don't collide.
    let canon = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let name = canon
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unnamed");
    let mut sanitized = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    let hash_suffix = {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut h = DefaultHasher::new();
        canon.hash(&mut h);
        format!("{:x}", h.finish())
    };
    let new_dir = cache_root.join(format!("{}-{}", sanitized, &hash_suffix[..8]));
    let new_path = new_dir.join("graph.cozo");

    // One-time migration from the legacy in-tree location. If the new path
    // doesn't exist yet but the legacy graph does, move it so we keep the
    // indexed data.
    let legacy = project_root.join(".gng").join("graph.cozo");
    if !new_path.exists() && legacy.exists() {
        if let Err(e) = std::fs::create_dir_all(&new_dir) {
            eprintln!(
                "warning: could not create cache dir {}: {}",
                new_dir.display(),
                e
            );
        } else if std::fs::rename(&legacy, &new_path).is_err() {
            // Cross-device or other rename failure → copy + remove.
            if let Err(e) = std::fs::copy(&legacy, &new_path) {
                eprintln!("warning: could not migrate graph from legacy path: {}", e);
            } else {
                let _ = std::fs::remove_file(&legacy);
            }
        }
        // Same migration for index_state.json so change-detection stays warm.
        let legacy_state = project_root.join(".gng").join("index_state.json");
        let new_state = new_dir.join("index_state.json");
        if legacy_state.exists() && !new_state.exists() {
            let _ = std::fs::rename(&legacy_state, &new_state);
        }
    } else if !new_path.parent().map(|p| p.exists()).unwrap_or(false) {
        let _ = std::fs::create_dir_all(&new_dir);
    }

    // Record which project this cache was built for. The directory name is a
    // one-way hash of the path, so without this marker a cache left behind by
    // a deleted project can never be attributed to anything — which is why
    // stale caches used to accumulate indefinitely.
    write_origin_marker(&new_dir, &canon);

    new_path
}

/// Name of the file inside a cache directory recording its project root.
pub const ORIGIN_FILE: &str = "origin";

/// Write the origin marker if it is not already there. Best-effort: a cache
/// that cannot record its origin still works, it just cannot be pruned
/// automatically.
fn write_origin_marker(dir: &Path, canon_root: &Path) {
    let marker = dir.join(ORIGIN_FILE);
    if marker.exists() {
        return;
    }
    let _ = std::fs::write(&marker, canon_root.to_string_lossy().as_bytes());
}

/// Delete per-project graph caches whose project no longer exists on disk.
///
/// Returns `(dirs_removed, bytes_freed)`.
///
/// Only directories carrying an [`ORIGIN_FILE`] marker are considered. A cache
/// without one predates the marker and cannot be attributed to a project, so
/// it is left alone rather than guessed at — deleting a live project's graph
/// would silently force a full reindex.
pub fn prune_stale_caches(cache_root: &Path) -> Result<(usize, u64)> {
    let mut removed = 0usize;
    let mut freed = 0u64;
    let entries = match std::fs::read_dir(cache_root) {
        Ok(e) => e,
        Err(_) => return Ok((0, 0)), // no cache root yet — nothing to do
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let origin = match std::fs::read_to_string(dir.join(ORIGIN_FILE)) {
            Ok(s) => s,
            Err(_) => continue, // unattributable — leave it
        };
        let origin = origin.trim();
        if origin.is_empty() || Path::new(origin).exists() {
            continue; // project still there
        }
        let size = dir_size_bytes(&dir);
        if std::fs::remove_dir_all(&dir).is_ok() {
            removed += 1;
            freed += size;
        }
    }
    Ok((removed, freed))
}

/// Recursive size of a directory in bytes, ignoring anything unreadable.
fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            match e.metadata() {
                Ok(m) if m.is_file() => total += m.len(),
                Ok(m) if m.is_dir() => total += dir_size_bytes(&e.path()),
                _ => {}
            }
        }
    }
    total
}

/// Open a store based on the configured backend.
///
/// `backend` is one of:
/// - `"cozo"` → opens the per-project cozo graph (default location: see
///   [`resolve_cozo_path`]). Falls back from the legacy `<project>/.gng/graph.cozo`
///   on first call so existing users don't lose data.
/// - `"falkor"` → connects to FalkorDB via the provided `GraphStore` config
pub async fn open_store(
    backend: &str,
    project_root: &Path,
    falkor_config: &crate::config::Config,
) -> Result<Store> {
    match backend {
        "cozo" => {
            let cozo_path = resolve_cozo_path(project_root);
            let store = CozoStore::new(&cozo_path)?;
            Ok(Store::Cozo(store))
        }
        "falkor" => {
            let store = GraphStore::new(falkor_config).await?;
            Ok(Store::Falkor(store))
        }
        other => {
            anyhow::bail!(
                "Unknown backend '{}'. Use 'cozo' (default, embedded) or 'falkor' (Redis module).",
                other
            )
        }
    }
}

/// Open a store for read-only use (export, inspection).
///
/// For the cozo backend this skips the destructive schema migration: a newer
/// binary opening a DB an older daemon populated reads the existing data
/// as-is instead of dropping `code_node`/`code_edge` and returning an empty
/// graph. The falkor backend has no on-disk migration step, so it shares the
/// normal open path.
pub async fn open_store_read_only(
    backend: &str,
    project_root: &Path,
    falkor_config: &crate::config::Config,
) -> Result<Store> {
    match backend {
        "cozo" => {
            let cozo_path = resolve_cozo_path(project_root);
            let store = CozoStore::new_read_only(&cozo_path)?;
            Ok(Store::Cozo(store))
        }
        _ => open_store(backend, project_root, falkor_config).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cozo_store::CozoStore;
    use crate::graph::{EdgeRelation, GraphChanges, GraphEdge, GraphNode};
    use crate::store::SmeltTriple;

    // ── cache lifecycle ────────────────────────────────────────────────
    // A cache is ~156 MB (preallocated cozo db + WAL). Two ways that leaked:
    // throwaway temp roots got a permanent machine-wide cache, and a cache
    // could never be traced back to its project once that project was gone.

    #[test]
    fn ephemeral_roots_keep_their_cache_inside_the_temp_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let path = resolve_cozo_path(tmp.path());
        assert!(
            path.starts_with(tmp.path()),
            "a temp project must cache inside its own temp dir so the cache dies with it, got {}",
            path.display()
        );
    }

    #[test]
    fn resolving_a_path_records_which_project_it_belongs_to() {
        let cache = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let path = finish_resolve_cozo_path(project.path(), cache.path().to_path_buf());
        let origin = std::fs::read_to_string(path.parent().unwrap().join(ORIGIN_FILE))
            .expect("origin marker written");
        assert_eq!(
            std::path::Path::new(origin.trim()),
            project.path().canonicalize().unwrap(),
            "marker must name the project root so prune can check it still exists"
        );
    }

    #[test]
    fn prune_removes_caches_whose_project_is_gone_and_keeps_live_ones() {
        let cache = tempfile::tempdir().unwrap();
        let cache_root = cache.path().to_path_buf();

        // live project — must survive
        let live = tempfile::tempdir().unwrap();
        let live_path = finish_resolve_cozo_path(live.path(), cache_root.clone());
        let live_dir = live_path.parent().unwrap().to_path_buf();

        // project that is then deleted — must be pruned
        let doomed = tempfile::tempdir().unwrap();
        let doomed_path = finish_resolve_cozo_path(doomed.path(), cache_root.clone());
        let doomed_dir = doomed_path.parent().unwrap().to_path_buf();
        std::fs::write(doomed_dir.join("graph.cozo"), vec![0u8; 4096]).unwrap();
        drop(doomed); // the project directory is now gone

        let (removed, freed) = prune_stale_caches(&cache_root).unwrap();

        assert_eq!(removed, 1, "exactly the dead project's cache is removed");
        assert!(freed >= 4096, "freed bytes are reported, got {freed}");
        assert!(!doomed_dir.exists(), "dead project's cache deleted");
        assert!(live_dir.exists(), "live project's cache untouched");
    }

    #[test]
    fn prune_leaves_caches_it_cannot_attribute() {
        // Pre-existing caches have no origin marker. Deleting them would
        // silently force a reindex of a project that is very much alive.
        let cache = tempfile::tempdir().unwrap();
        let orphan = cache.path().join("legacy-deadbeef");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("graph.cozo"), b"x").unwrap();

        let (removed, _) = prune_stale_caches(cache.path()).unwrap();

        assert_eq!(removed, 0, "unattributable cache must be left alone");
        assert!(orphan.exists());
    }

    #[tokio::test]
    async fn backup_to_produces_an_openable_copy_with_same_nodes() {
        // Slice B relies on cozo backup_db to snapshot the base graph into a fresh
        // worktree graph the agent then opens writable. Prove the copy is complete
        // and openable (hermetic: own temp files, no cache dir / env).
        let dir = std::env::temp_dir().join(format!("gng-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("src.cozo");
        let dst_path = dir.join("dst.cozo");

        let src = Store::Cozo(CozoStore::new(&src_path).unwrap());
        let changes = GraphChanges {
            file_path: "src/a.rs".to_string(),
            nodes: vec![make_node("n1", "alpha", "FUNCTION", "src/a.rs")],
            edges: vec![],
        };
        src.apply_changes(&changes).await.unwrap();

        // Snapshot-copy the graph to a fresh path, then open that copy read-only.
        src.cozo().unwrap().backup_to(&dst_path).unwrap();
        let dst = Store::Cozo(CozoStore::new_read_only(&dst_path).unwrap());
        let stats = dst.get_stats().await.unwrap();
        assert_eq!(
            stats.nodes, 1,
            "seeded copy must carry the base graph's nodes"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_cozo_store() -> Store {
        Store::Cozo(CozoStore::new_in_memory().unwrap())
    }

    fn make_node(id: &str, name: &str, kind: &str, file: &str) -> GraphNode {
        GraphNode {
            id: id.to_string(),
            name: name.to_string(),
            kind: kind.to_string(),
            file_path: file.to_string(),
            start_line: 1,
            end_line: 10,
            start_col: 0,
            end_col: 0,
            signature: None,
            return_type: None,
            decorators: vec![],
            framework_role: None,
        }
    }

    #[tokio::test]
    async fn test_store_backend_name() {
        let store = make_cozo_store();
        assert_eq!(store.backend_name(), "cozo");
        assert!(store.is_cozo());
        assert!(!store.is_falkor());
    }

    #[tokio::test]
    async fn test_store_apply_changes_dispatches_to_cozo() {
        let store = make_cozo_store();
        let changes = GraphChanges {
            file_path: "src/a.rs".to_string(),
            nodes: vec![
                make_node("n1", "foo", "FUNCTION", "src/a.rs"),
                make_node("n2", "bar", "FUNCTION", "src/a.rs"),
            ],
            edges: vec![GraphEdge {
                source_id: "n1".to_string(),
                target_id: "n2".to_string(),
                relation: EdgeRelation::Calls,
                target_name: Some("bar".to_string()),
                call_line: 0,
            }],
        };

        store.apply_changes(&changes).await.unwrap();
        let stats = store.get_stats().await.unwrap();
        assert_eq!(stats.nodes, 2);
        assert_eq!(stats.edges, 1);
    }

    #[tokio::test]
    async fn test_store_delete_file_data() {
        let store = make_cozo_store();
        let changes = GraphChanges {
            file_path: "src/a.rs".to_string(),
            nodes: vec![make_node("n1", "foo", "FUNCTION", "src/a.rs")],
            edges: vec![],
        };
        store.apply_changes(&changes).await.unwrap();
        assert!(store.file_has_nodes("src/a.rs").await.unwrap());

        store.delete_file_data("src/a.rs").await.unwrap();
        assert!(!store.file_has_nodes("src/a.rs").await.unwrap());
    }

    #[tokio::test]
    async fn test_store_queries_dispatch() {
        let store = make_cozo_store();
        let changes = GraphChanges {
            file_path: "src/a.rs".to_string(),
            nodes: vec![
                make_node("a", "caller", "FUNCTION", "src/a.rs"),
                make_node("b", "callee", "FUNCTION", "src/a.rs"),
            ],
            edges: vec![GraphEdge {
                source_id: "a".to_string(),
                target_id: "b".to_string(),
                relation: EdgeRelation::Calls,
                target_name: Some("callee".to_string()),
                call_line: 0,
            }],
        };
        store.apply_changes(&changes).await.unwrap();

        // get_callers
        let callers = store.get_callers("callee").await.unwrap();
        assert_eq!(callers, vec!["caller".to_string()]);

        // get_callees
        let callees = store.get_callees("caller").await.unwrap();
        assert_eq!(callees, vec!["callee".to_string()]);

        // get_indexed_files
        let files = store.get_indexed_files().await.unwrap();
        assert_eq!(files, vec!["src/a.rs".to_string()]);

        // get_file_elements
        let elements = store.get_file_elements("src/a.rs").await.unwrap();
        assert_eq!(elements.len(), 2);

        // query_all_nodes/edges
        assert_eq!(store.query_all_nodes().await.unwrap().len(), 2);
        assert_eq!(store.query_all_edges().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_store_knowledge_dispatch() {
        let store = make_cozo_store();
        let count = store
            .knowledge_save("test topic", "test note", &[], &["tag1".to_string()])
            .await
            .unwrap();
        assert_eq!(count, 1);

        let entry = store.knowledge_read("test topic").await.unwrap().unwrap();
        assert_eq!(entry.subject, "test topic");

        let matches = store.knowledge_search("test").await.unwrap();
        assert_eq!(matches.len(), 1);

        let listed = store.knowledge_list().await.unwrap();
        assert_eq!(listed.len(), 1);

        assert!(store.knowledge_delete("test topic").await.unwrap());
        assert!(store.knowledge_read("test topic").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_store_insight_dispatch() {
        let store = make_cozo_store();
        let triple = SmeltTriple {
            subject: "foo".to_string(),
            predicate: "calls".to_string(),
            object: "bar".to_string(),
            confidence: 0.9,
        };

        assert!(store.insight_save(&triple, "hash1").await.unwrap());
        let (t1, _t2, _linked) = store.insight_stats().await.unwrap();
        assert_eq!(t1, 1);

        let found = store.insight_search("foo", 0.5).await.unwrap();
        assert_eq!(found.len(), 1);
    }

    #[tokio::test]
    async fn test_store_advanced_queries_dispatch_to_cozo() {
        let store = make_cozo_store();

        // Set up a chain for impact analysis
        let changes = GraphChanges {
            file_path: "src/a.rs".to_string(),
            nodes: vec![
                make_node("l", "leaf", "FUNCTION", "src/a.rs"),
                make_node("m", "mid", "FUNCTION", "src/a.rs"),
                make_node("r", "root", "FUNCTION", "src/a.rs"),
            ],
            edges: vec![
                GraphEdge {
                    source_id: "r".to_string(),
                    target_id: "m".to_string(),
                    relation: EdgeRelation::Calls,
                    target_name: None,
                    call_line: 0,
                },
                GraphEdge {
                    source_id: "m".to_string(),
                    target_id: "l".to_string(),
                    relation: EdgeRelation::Calls,
                    target_name: None,
                    call_line: 0,
                },
            ],
        };
        store.apply_changes(&changes).await.unwrap();

        // Impact analysis via dispatch
        let analysis = store.get_impact_analysis("leaf", 2).await.unwrap();
        assert_eq!(analysis.target_name, "leaf");
        assert_eq!(analysis.affected.len(), 2, "mid + root should be affected");

        // find_all_references via dispatch (uses CALLS edges)
        let refs = store.find_all_references("leaf").await.unwrap();
        assert_eq!(refs.len(), 1, "only mid directly references leaf");
        assert_eq!(refs[0].name, "mid");
    }

    /// Simulates 3 parallel Claude sub-agents hitting the same Store concurrently.
    /// Validates that concurrent reads + writes through Arc<RwLock<Store>> don't
    /// deadlock, corrupt data, or race. 12 tasks = 4× the real-world "3 agents"
    /// case for extra safety margin.
    #[tokio::test]
    async fn test_store_concurrent_agents_simulation() {
        use std::sync::Arc;
        use tokio::sync::RwLock;

        let store = Arc::new(RwLock::new(make_cozo_store()));

        // Seed the graph with a small chain for traversal queries
        {
            let s = store.read().await;
            let changes = GraphChanges {
                file_path: "src/a.rs".to_string(),
                nodes: vec![
                    make_node("root", "root_fn", "FUNCTION", "src/a.rs"),
                    make_node("mid", "mid_fn", "FUNCTION", "src/b.rs"),
                    make_node("leaf", "leaf_fn", "FUNCTION", "src/c.rs"),
                ],
                edges: vec![
                    GraphEdge {
                        source_id: "root".to_string(),
                        target_id: "mid".to_string(),
                        relation: EdgeRelation::Calls,
                        target_name: None,
                        call_line: 0,
                    },
                    GraphEdge {
                        source_id: "mid".to_string(),
                        target_id: "leaf".to_string(),
                        relation: EdgeRelation::Calls,
                        target_name: None,
                        call_line: 0,
                    },
                ],
            };
            s.apply_changes(&changes).await.unwrap();
        }

        // Spawn 12 concurrent tasks with a mix of query + write operations.
        // Any deadlock would cause this test to hang and eventually time out.
        let mut handles = Vec::new();

        for i in 0..4 {
            // Pure readers
            let s = Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                let guard = s.read().await;
                let stats = guard.get_stats().await.unwrap();
                assert!(stats.nodes >= 3, "reader {} saw {} nodes", i, stats.nodes);
                let callers = guard.get_callers("leaf_fn").await.unwrap();
                assert_eq!(callers.len(), 1);
                let analysis = guard.get_impact_analysis("leaf_fn", 2).await.unwrap();
                assert_eq!(analysis.affected.len(), 2);
            }));
        }

        for i in 0..4 {
            // Knowledge writers (CozoStore writes use an internal lock)
            let s = Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                let guard = s.read().await;
                let subject = format!("concurrent topic {}", i);
                let count = guard
                    .knowledge_save(&subject, "note", &[], &[])
                    .await
                    .unwrap();
                assert!(count >= 1);
                let entry = guard.knowledge_read(&subject).await.unwrap();
                assert!(entry.is_some());
            }));
        }

        for i in 0..4 {
            // Insight writers (Smelt path)
            let s = Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                let guard = s.read().await;
                let triple = SmeltTriple {
                    subject: format!("subj_{}", i),
                    predicate: "calls".to_string(),
                    object: format!("obj_{}", i),
                    confidence: 0.9,
                };
                let hash = format!("hash_{}", i);
                let saved = guard.insight_save(&triple, &hash).await.unwrap();
                assert!(saved);
            }));
        }

        // Await each task with a per-task timeout so a deadlock would surface
        // as a test failure, not a hang.
        let per_task_timeout = tokio::time::Duration::from_secs(30);
        for (i, handle) in handles.into_iter().enumerate() {
            match tokio::time::timeout(per_task_timeout, handle).await {
                Ok(Ok(())) => {} // task completed cleanly
                Ok(Err(e)) => panic!("task {} panicked: {}", i, e),
                Err(_) => panic!("task {} did not complete within 30s — possible deadlock", i),
            }
        }

        // Final consistency check: all writes landed
        let guard = store.read().await;
        let k_count = guard.knowledge_list().await.unwrap().len();
        assert_eq!(k_count, 4, "all 4 knowledge entries should have persisted");

        let (t1, _t2, _) = guard.insight_stats().await.unwrap();
        assert_eq!(t1, 4, "all 4 tier-1 insights should have persisted");
    }

    #[tokio::test]
    async fn test_store_open_unknown_backend_errors() {
        let cfg = crate::config::Config {
            watch_path: std::path::PathBuf::from("/tmp"),
            redis_host: "localhost".to_string(),
            redis_port: 6381,
            graph_name: "test".to_string(),
            flush_interval_ms: 100,
            exclude_patterns: vec![],
        };
        let result = open_store("sqlite", &std::path::PathBuf::from("/tmp"), &cfg).await;
        assert!(
            result.is_err(),
            "sqlite should be rejected as unknown backend"
        );
        let err_msg = match result {
            Ok(_) => panic!("expected error"),
            Err(e) => e.to_string(),
        };
        assert!(err_msg.contains("Unknown backend"));
    }
}
