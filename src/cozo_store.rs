//! CozoDB-backed graph store — embedded alternative to FalkorDB
//!
//! Implements the full GraphStore API using CozoDB with SQLite backend.
//! Each project gets its own `.gng/graph.cozo` file — no server required.
//!
//! Coverage (full parity with FalkorDB for MCP tools):
//! - Indexing: apply_changes, delete_file_data, file_has_nodes, get_indexed_files,
//!   bulk_insert_nodes, bulk_insert_edges, resolve_pending_calls
//! - Queries: get_callers, get_callees, query_all_nodes, query_all_edges,
//!   get_stats, get_file_elements
//! - Knowledge: knowledge_save/read/search/list/delete/for_symbol
//! - Insights: insight_save/search/for_symbol/prune/stats
//! - Advanced: find_all_references, get_type_usages, get_impact_analysis,
//!   get_route_trace (Datalog BFS for multi-hop traversals)
//!
//! Schema migration: bumping SCHEMA_VERSION triggers auto-drop of stale
//! code_node/code_edge relations on open; knowledge/insight data survives.

#![allow(dead_code)]

use crate::graph::{EdgeRelation, GraphChanges, GraphEdge, GraphNode};
use crate::store::{
    AffectedNode, GraphStats, ImpactAnalysis, InsightNode, KnowledgeNode, RouteTrace, SmeltTriple,
    SymbolReference, TraceNode, TypeUsage, impact_confidence,
};
use anyhow::{Result, anyhow};
use cozo_ce::{DataValue, DbInstance, NamedRows, ScriptMutability};
use std::collections::BTreeMap;
use std::path::Path;

/// Current schema version. Bumped whenever we add/remove columns on any relation.
/// On open, if the stored version is older, CozoStore drops and recreates schema
/// (data is lost — users are expected to re-run the watcher to re-index).
///
/// Version history:
/// - 1 (Phase 1-2): initial schema without framework_role/start_col/end_col
/// - 2 (Phase 3): added framework_role, start_col, end_col to code_node
/// - 3 (Phase 4): falkor/cozo parity
/// - 4: call-graph builder fixes (same-name node disambiguation, closure/
///   decorator linkage) — bump forces a clean rebuild so upgraded binaries do
///   not keep stale nodes/edges built by older graph logic.
pub const SCHEMA_VERSION: i64 = 6;

pub struct CozoStore {
    db: DbInstance,
    /// Queue of (caller_id, method_name) pairs for cross-file call resolution
    pending_calls: std::sync::Arc<std::sync::Mutex<Vec<(String, String, usize)>>>,
    /// Queue of (source_id, target_name_lowercase, relation_str) triples for
    /// EXTENDS/IMPLEMENTS edges whose target was emitted as a synthetic id
    /// (`class_<name>` / `interface_<name>` / `trait_<name>`) by the graph
    /// builder.  A post-index pass rewrites them to real node ids once all
    /// files have been indexed.
    pending_inheritance: std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>,
}

impl Clone for CozoStore {
    /// Cloning shares the SAME open database (cozo's `DbInstance` is an
    /// `Arc`-backed handle with internal locking) but gives each clone fresh
    /// pending-resolution scratch. Lets the daemon open the graph ONCE and
    /// share it across the query path, startup indexer, and watcher instead of
    /// opening the sqlite file three times and racing itself into a SQLITE_BUSY
    /// panic on open.
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            pending_calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            pending_inheritance: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }
}

/// cozo opens its own connections and never sets a busy timeout on them, so a
/// lock held for even a moment reaches one of its `.unwrap()`s. Register a hook
/// that gives every SQLite connection opened in this process a timeout.
fn install_busy_timeout() {
    use sqlite::ffi;
    use std::os::raw::{c_char, c_int, c_void};

    unsafe extern "C" fn set_timeout(
        db: *mut ffi::sqlite3,
        _err: *mut *mut c_char,
        _api: *const c_void,
    ) -> c_int {
        unsafe { ffi::sqlite3_busy_timeout(db, 30_000) }
    }

    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        type Hook =
            unsafe extern "C" fn(*mut ffi::sqlite3, *mut *mut c_char, *const c_void) -> c_int;
        // SQLite declares the entry point as `void(*)(void)` and calls it with
        // the three arguments above.
        unsafe {
            ffi::sqlite3_auto_extension(Some(std::mem::transmute::<Hook, unsafe extern "C" fn()>(
                set_timeout,
            )));
        }
    });
}

/// Open cozo's sqlite database with concurrent opens serialized across all gng
/// processes. cozo `.unwrap()`s a SQLITE_BUSY at open into a panic that
/// `catch_unwind` cannot catch (release builds are `panic = "abort"`), so we
/// must PREVENT the contended open rather than recover from it.
fn open_db_serialized(db_path: &Path, path_str: &str) -> Result<DbInstance> {
    // Short advisory lock, held only for the open, so no two processes call
    // `DbInstance::new` on this file at the same instant.
    install_busy_timeout();
    let _open_lock = acquire_open_lock(db_path);

    // WAL is persistent; busy_timeout is per-connection and does NOT carry to
    // cozo's own connection, so we also use this throwaway connection to wait
    // for any in-flight writer to release before cozo opens.
    match sqlite::open(db_path) {
        Ok(conn) => {
            let _ = conn.execute("PRAGMA journal_mode=WAL");
            let _ = conn.execute("PRAGMA busy_timeout=30000");
            let _ = conn.execute("BEGIN IMMEDIATE");
            let _ = conn.execute("COMMIT");
        }
        Err(e) => eprintln!("[cozo] sqlite::open for WAL init failed: {e}"),
    }

    DbInstance::new("sqlite", path_str, Default::default())
        .map_err(|e| anyhow!("Failed to open cozo db: {}", e))
}

/// Blocking exclusive advisory lock on `<db>.openlock`, returned as a guard
/// whose drop (fd close) releases it. `None` on non-unix or if the lock file
/// can't be created (the open then proceeds unserialized rather than failing).
#[cfg(unix)]
fn acquire_open_lock(db_path: &Path) -> Option<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let lock_path = db_path.with_extension("openlock");
    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&lock_path)
        .ok()?;
    // Blocking LOCK_EX: wait our turn, then hold until the handle drops.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    Some(file)
}

#[cfg(not(unix))]
fn acquire_open_lock(_db_path: &Path) -> Option<std::fs::File> {
    None
}

/// Captures the fields that, when stable across reindexes, mean a node didn't
/// change. We deliberately exclude name (already in the id), file_path (per-file
/// scoped query), and return_type/framework_role/start_col/end_col (cosmetic —
/// if the body is unchanged, the signature line is too).
#[derive(Debug, Clone, PartialEq, Eq)]
struct NodeFingerprint {
    kind: String,
    signature: String,
    start_line: usize,
    end_line: usize,
}

impl NodeFingerprint {
    fn from_node(n: &GraphNode) -> Self {
        // Match what query_file_node_fingerprints reads back from cozo:
        // null signature becomes "" in storage.
        Self {
            kind: n.kind.clone(),
            signature: n.signature.clone().unwrap_or_default(),
            start_line: n.start_line,
            end_line: n.end_line,
        }
    }
}

impl CozoStore {
    /// Open or create a CozoDB at the given path (SQLite backend).
    /// Creates the schema on first use.
    pub fn new(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let path_str = db_path
            .to_str()
            .ok_or_else(|| anyhow!("Invalid cozo db path"))?;

        let db = open_db_serialized(db_path, path_str)?;

        let store = Self {
            db,
            pending_calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            pending_inheritance: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        // Writable open: run the full schema init, which migrates (drops +
        // recreates code relations) when the on-disk schema is stale.
        store.init_schema()?;
        Ok(store)
    }

    /// Cheap check: are the core relations already present? A read of
    /// `code_node` succeeds (even on an empty graph) once the schema exists and
    /// errors on a never-initialized file — letting read-only opens skip the
    /// idempotent `:create` pass so they take no write lock.
    fn schema_present(&self) -> bool {
        self.db
            .run_script(
                "?[id] := *code_node{id}\n:limit 1",
                std::collections::BTreeMap::new(),
                ScriptMutability::Immutable,
            )
            .is_ok()
    }

    /// Open an EXISTING CozoDB **without** the destructive schema migration.
    ///
    /// Read-only callers (e.g. `gng export`) must never drop `code_node` /
    /// `code_edge`: when a newer binary (higher `SCHEMA_VERSION`) opens a DB
    /// that an older daemon populated, the migration in `init_schema_inner`
    /// would wipe the shared on-disk graph out from under the daemon and
    /// export an empty result. This constructor ensures relations exist
    /// idempotently but reads a stale schema as-is and leaves the version
    /// stamp untouched. The columns read by exports/queries
    /// (`id,name,node_type,file_path,start_line,end_line`,
    /// `source,target,relation,call_line`) exist in every schema version, so
    /// reading an older layout is safe.
    pub fn new_read_only(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let path_str = db_path
            .to_str()
            .ok_or_else(|| anyhow!("Invalid cozo db path"))?;

        let db = open_db_serialized(db_path, path_str)?;

        let store = Self {
            db,
            pending_calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            pending_inheritance: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        if !store.schema_present() {
            store.init_schema_inner(false)?;
        }
        Ok(store)
    }

    /// Write a consistent snapshot of this graph to `out` as a standalone cozo
    /// sqlite database (cozo's `backup_db`). `out` must not already hold data.
    /// Safe even while another process writes the source. Used to seed a squad
    /// worktree's graph from the base repo (see backend::seed_worktree_graph_from_base).
    pub fn backup_to(&self, out: &Path) -> Result<()> {
        self.db
            .backup_db(out)
            .map_err(|e| anyhow!("cozo backup_db to {} failed: {}", out.display(), e))
    }

    /// Create relations for code nodes, edges, knowledge, and insights.
    /// Detects existing-but-stale schema via `cg_meta` and auto-migrates by
    /// dropping and recreating. Data loss is intentional — users re-index.
    fn init_schema(&self) -> Result<()> {
        self.init_schema_inner(true)?;
        // Per-file lookups run for every indexed file; without this each one scans
        // all nodes. Fails harmlessly when the index already exists.
        let _ = self.run_mutable("::index create code_node:by_file {file_path}");
        Ok(())
    }

    /// Schema setup. When `migrate` is true (writable/indexing opens) a stale
    /// on-disk schema is migrated by dropping and recreating the code
    /// relations (data loss is intentional — the watcher re-indexes) and the
    /// version stamp is refreshed. When `migrate` is false (read-only opens
    /// such as `gng export`) the destructive drop and the version stamp are
    /// both skipped, so a newer binary never wipes a DB an older daemon owns.
    fn init_schema_inner(&self, migrate: bool) -> Result<()> {
        // 1. Ensure cg_meta exists (holds the schema_version)
        let _ = self.run_mutable(
            "{:create cg_meta {
                key: String =>
                value: Int default 0,
                str_value: String default '',
            }}",
        );

        // 2. Read current schema version
        let current_version = self
            .run_query("?[value] := *cg_meta{key, value}, key = 'schema_version'")
            .ok()
            .and_then(|r| r.rows.into_iter().next())
            .and_then(|row| row.into_iter().next())
            .and_then(Self::as_int)
            .unwrap_or(0);

        // If version is stale (or missing + code_node already exists from an older install),
        // drop the code relations so they get recreated with the current schema.
        //
        // We intentionally preserve `knowledge` and `insight` tables — those are user data,
        // not code data, and re-indexing won't regenerate them.
        if migrate && current_version < SCHEMA_VERSION {
            // Check if any code_node relation already exists (Phase 1/2 DB w/o version stamp)
            let has_old_code_data = self.run_query("?[count(id)] := *code_node{id}").is_ok();

            if has_old_code_data {
                eprintln!(
                    "CozoStore: schema version {} → {}, re-indexing required",
                    current_version, SCHEMA_VERSION
                );
                let _ = self.run_mutable("::index drop code_node:by_file");
                for rel in &["code_node", "code_edge"] {
                    let _ = self.run_mutable(&format!("::remove {}", rel));
                }
            }
        }

        // 3. Create all relations (idempotent — :create fails silently if exists)
        let _ = self.run_mutable(
            "{:create code_node {
                id: String =>
                name: String,
                node_type: String,
                file_path: String,
                start_line: Int default 0,
                end_line: Int default 0,
                start_col: Int default 0,
                end_col: Int default 0,
                signature: String default '',
                return_type: String default '',
                framework_role: String default '',
            }}",
        );

        let _ = self.run_mutable(
            "{:create code_edge {
                source: String,
                target: String,
                relation: String,
                =>
                target_name: String default '',
                call_line: Int default 0,
                tier: String default 'certain',
                confidence: Float default 1.0,
                extractor: String default '',
            }}",
        );

        // Knowledge layer
        let _ = self.run_mutable(
            "{:create knowledge {
                subject: String =>
                note: String,
                tags: String default '',
                linked_names: String default '',
                created_at: String default '',
                updated_at: String default '',
            }}",
        );

        // Smelt insights
        let _ = self.run_mutable(
            "{:create insight {
                id: String =>
                subject: String,
                predicate: String,
                object: String,
                confidence: Float default 0.0,
                tier: Int default 2,
                recall_count: Int default 0,
                source_hash: String default '',
                created_at: String default '',
            }}",
        );

        // Insight -> code node links (separate relation since cozo is relational)
        let _ = self.run_mutable(
            "{:create insight_link {
                insight_id: String,
                node_name: String,
            }}",
        );

        // Document chunks: indexed external docs (markdown, csv, txt, etc.)
        let _ = self.run_mutable(
            "{:create doc_chunk {
                id: String =>
                doc_id: String,
                source_file: String,
                chunk_index: Int default 0,
                heading: String default '',
                text: String,
                token_count: Int default 0,
                chunk_type: String default 'section',
            }}",
        );

        let _ = self.run_mutable(
            "{:create doc_meta {
                doc_id: String =>
                source_file: String,
                title: String default '',
                chunk_count: Int default 0,
                indexed_at: String default '',
            }}",
        );

        // Symbol embeddings for semantic search. One row per symbol. Vectors
        // stored as raw little-endian f32 bytes (compact, fast to decode).
        // `hash` is blake3 of the fingerprint — lets us skip re-embedding when
        // the symbol's fingerprint hasn't changed. A v2 iteration can swap in
        // an HNSW index; for now cosine is computed in Rust over all rows of
        // the same model/dim.
        let emb_result = self.run_mutable(
            "{:create embedding {
                symbol_id: String =>
                model: String,
                dim: Int,
                hash: String,
                vector: Bytes,
                updated_at: String,
            }}",
        );
        if let Err(e) = &emb_result {
            let msg = e.to_string();
            if !msg.contains("already exists") && !msg.contains("Stored relation") {
                tracing::warn!("embedding relation create failed: {}", e);
            }
        }

        // Memory embeddings — sibling to the symbol `embedding` relation but
        // keyed by memory id so cross-namespace collisions are impossible.
        // Same little-endian f32 bytes layout. Created additively in v0.1 of
        // Graph Memory; absence of rows is benign.
        let mem_emb_result = self.run_mutable(
            "{:create memory_embedding {
                id: String =>
                model: String,
                dim: Int,
                vector: Bytes,
                created_at: String default '',
            }}",
        );
        if let Err(e) = &mem_emb_result {
            let msg = e.to_string();
            if !msg.contains("already exists") && !msg.contains("Stored relation") {
                tracing::warn!("memory_embedding relation create failed: {}", e);
            }
        }

        // Entity biographies — sibling relation keyed by (entity_id, level).
        // One short LLM-written narrative per code entity at function / file /
        // module granularity. `bio_hash` is a digest of the synthesis input
        // facts — lets us skip re-synthesis when nothing the biography
        // depends on has changed (same role `embedding.hash` plays). The
        // `bio_vector` column holds the embedding of the narrative and stays
        // empty until a later phase populates it. Created additively;
        // absence of rows is benign.
        let bio_result = self.run_mutable(
            "{:create biography {
                entity_id: String,
                level: String =>
                bio_text: String,
                bio_vector: Bytes,
                bio_hash: String,
                bio_model: String,
                bio_updated_at: String,
            }}",
        );
        if let Err(e) = &bio_result {
            let msg = e.to_string();
            if !msg.contains("already exists") && !msg.contains("Stored relation") {
                tracing::warn!("biography relation create failed: {}", e);
            }
        }

        // 4. Stamp the current schema version — only on a writable open.
        // Read-only opens must not claim a stale DB has been migrated.
        // Pattern Reasoning Layer (Layer 7) — derived relations, isolated from
        // the core graph (code_node/code_edge). Idempotent :create, safe to
        // re-run; schema_version gates migration. See src/pattern_reasoning/.
        for schema in [
            "{:create cg_signal {
                node_id: String,
                signal: String =>
                value: String,
                confidence: Float default 0.0,
                extractor: String default '',
            }}",
            "{:create cg_pattern_def {
                pattern: String,
                lang: String =>
                category: String,
                roles: String default '',
                signature_json: String default '',
            }}",
            "{:create cg_pattern_instance {
                id: String =>
                pattern: String,
                anchor_node: String,
                confidence: Float default 0.0,
                evidence_json: String default '',
                span: String default '',
                source: String default '',
            }}",
            "{:create cg_pattern_edge {
                src: String,
                dst: String,
                role: String =>
                source: String default '',
                confidence: Float default 0.0,
            }}",
        ] {
            if let Err(e) = self.run_mutable(schema) {
                let msg = e.to_string();
                if !msg.contains("already exists") && !msg.contains("Stored relation") {
                    tracing::warn!("pattern relation create failed: {}", e);
                }
            }
        }

        if migrate {
            let _ = self.run_mutable(&format!(
                "{{?[key, value, str_value] <- [['schema_version', {}, '']] \
                 :put cg_meta {{key => value, str_value}}}}",
                SCHEMA_VERSION
            ));
        }

        Ok(())
    }

    /// Fully wipe all code data (used by schema migration or `gng forget` on cozo projects).
    /// Does NOT delete knowledge/insights — those survive re-indexing.
    /// Remove all `code_edge`s whose `target_name` equals `name` — used to clear
    /// a derived layer's edges before re-deriving them. Best-effort; returns the
    /// number of rows the delete bound.
    pub fn remove_edges_with_target_name(&self, name: &str) -> usize {
        let safe = name.replace('"', "");
        match self.run_mutable(&format!(
            "{{?[source, target, relation] := *code_edge{{source, target, relation, target_name}}, \
             target_name = \"{safe}\" :rm code_edge {{source, target, relation}}}}"
        )) {
            Ok(r) => r.rows.len(),
            Err(_) => 0,
        }
    }

    pub fn wipe_code_data(&self) -> Result<()> {
        let _ = self.run_mutable("{?[id] := *code_node{id} :rm code_node {id}}");
        let _ = self.run_mutable(
            "{?[source, target, relation] := *code_edge{source, target, relation} \
             :rm code_edge {source, target, relation}}",
        );
        Ok(())
    }

    /// Char-boundary-safe `[s, e)` diagnostic window around raw byte offset
    /// `p`. Cozo reports byte offsets that can land inside a multi-byte
    /// codepoint (box-drawing chars, emoji) when a `:put` script embeds
    /// doc/memory content, so every endpoint is floored to a char boundary —
    /// `script[s..e]` can never panic. See the `GL_DEBUG_COZO` branch below.
    fn debug_byte_window(script: &str, p: usize) -> (usize, usize) {
        let p = p.min(script.len());
        let s = crate::mcp::floor_char_boundary(script, p.saturating_sub(120));
        let e = crate::mcp::floor_char_boundary(script, (p + 60).min(script.len()));
        (s, e)
    }

    pub(crate) fn run_mutable(&self, script: &str) -> Result<NamedRows> {
        let result = self.run_script_retrying(script, BTreeMap::new(), ScriptMutability::Mutable);
        if let Err(ref err) = result
            && std::env::var("GL_DEBUG_COZO").is_ok()
        {
            eprintln!("== Cozo error: {}", err);
            if let Some(pos) = err.to_string().find("at ")
                && let Some(end) = err.to_string()[pos + 3..].find('.')
            {
                let around = &err.to_string()[pos + 3..pos + 3 + end];
                if let Some(p) = around
                    .split("..")
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                {
                    // `p` is a byte offset parsed out of Cozo's error
                    // text; the window around it can land mid-codepoint
                    // when the script embeds multi-byte content (box-
                    // drawing chars in doc/memory text, emoji, etc.).
                    // `debug_byte_window` snaps the endpoints to char
                    // boundaries and the hex dump reads raw bytes, so
                    // this diagnostic branch can never itself panic.
                    let p = p.min(script.len());
                    let (s, e) = Self::debug_byte_window(script, p);
                    eprintln!("== Bytes [{}..{}] raw: {:?}", s, e, &script[s..e]);
                    eprintln!("== Hex around fail point (last 16 bytes before {}):", p);
                    let start = p.saturating_sub(16);
                    for b in &script.as_bytes()[start..p] {
                        eprint!("{:02x} ", b);
                    }
                    eprintln!();
                }
            }
        }
        result
    }

    pub(crate) fn run_query(&self, script: &str) -> Result<NamedRows> {
        self.run_script_retrying(script, BTreeMap::new(), ScriptMutability::Immutable)
    }

    /// Run a Cozo script, transparently retrying on a transient SQLite
    /// "database is locked" (SQLITE_BUSY). Cozo's sqlite backend is
    /// single-writer: when several gng processes (e.g. multiple concurrent
    /// Claude Code sessions) touch the same graph, the loser of a write race
    /// gets a BUSY error. We wait and retry with capped exponential backoff
    /// (up to ~30s) instead of surfacing it — a working session must never
    /// crash because another briefly held the write lock. The `busy_timeout`
    /// PRAGMA set during WAL init does NOT cover this: busy_timeout is
    /// per-connection and Cozo owns its own connections, so this
    /// application-level retry is the real guard.
    fn run_script_retrying(
        &self,
        script: &str,
        params: BTreeMap<String, DataValue>,
        mutability: ScriptMutability,
    ) -> Result<NamedRows> {
        let mut delay = std::time::Duration::from_millis(25);
        let max_delay = std::time::Duration::from_secs(3);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match self.db.run_script(script, params.clone(), mutability) {
                Ok(rows) => return Ok(rows),
                Err(e) => {
                    let msg = e.to_string();
                    let transient_lock = msg.contains("database is locked")
                        || msg.contains("database table is locked")
                        || msg.contains("SQLITE_BUSY");
                    if transient_lock && std::time::Instant::now() < deadline {
                        std::thread::sleep(delay);
                        delay = (delay * 2).min(max_delay);
                        continue;
                    }
                    return Err(anyhow!("Cozo error: {}", e));
                }
            }
        }
    }

    /// Escape a string for inclusion in a Datalog literal. Uses JSON-style
    /// escaping (handles newlines, tabs, control chars) — the previous
    /// `\\`+`"` only pair was insufficient and let multi-line content smuggle
    /// raw newlines into the script, which Cozo's parser rejects.
    pub(crate) fn esc(s: &str) -> std::borrow::Cow<'_, str> {
        Self::text_esc(s)
    }

    /// Escape free-form text for Cozo string literals. cozo-ce 0.7.13's parser
    /// rejects `\"` as a quoted-string escape (despite the grammar listing it),
    /// so we encode `"` as `"` instead. Newlines/tabs/control chars are
    /// flattened to spaces because multi-line content (chained method calls,
    /// docstrings) was the original failure trigger and one-line storage is
    /// fine for indexing purposes.
    ///
    /// Fast path: strings that are clean ASCII (no control chars, no `"` or `\`)
    /// borrow the input directly — zero allocation for the common case of
    /// identifiers, type names, and short signatures.
    fn text_esc(s: &str) -> std::borrow::Cow<'_, str> {
        // Fast path: printable ASCII with no JSON special chars — borrow as-is.
        let needs_escape = s
            .bytes()
            .any(|b| b < 0x20 || b == b'"' || b == b'\\' || b >= 0x80);
        if !needs_escape {
            return std::borrow::Cow::Borrowed(s);
        }
        // Slow path: flatten control chars, then JSON-escape.
        let flat: String = s
            .chars()
            .map(|c| match c {
                '\n' | '\r' | '\t' => ' ',
                c if (c as u32) < 0x20 => ' ',
                c => c,
            })
            .collect();
        let j = serde_json::to_string(&flat)
            .unwrap_or_else(|_| format!("\"{}\"", flat.replace('\\', "\\\\").replace('"', "\\\"")));
        // Strip surrounding JSON quotes, then swap `\"` for `"` so cozo-ce parses.
        std::borrow::Cow::Owned(j[1..j.len() - 1].replace("\\\"", "\\u0022"))
    }

    // =========================================================================
    // INDEXING OPERATIONS
    // =========================================================================

    /// Delete all nodes and edges originating from a file, then insert new ones
    pub fn apply_changes(&self, changes: &GraphChanges) -> Result<()> {
        self.delete_file_data(&changes.file_path)?;
        self.bulk_insert_nodes(&changes.nodes)?;
        self.bulk_insert_edges(&changes.edges)?;
        Ok(())
    }

    /// Per-symbol diff path. Reads the current state of this file, computes
    /// the delta against the incoming changes, and only writes the diff.
    ///
    /// Why this is faster than apply_changes:
    /// 1. Skips upserts for nodes whose (signature, kind, lines) didn't change.
    /// 2. Replaces the project-wide orphan-edge sweep (O(total_edges)) with a
    ///    targeted per-source edge delete (O(this_file's_edges)).
    /// 3. Skips re-inserting edges whose source node was unchanged.
    ///
    /// Correctness: stale outbound edges from unchanged nodes stay in place,
    /// which is exactly what we want — if the source signature/lines/kind
    /// match the prior index, its body is also the same (the parser walks
    /// every node by source position, so a body change shifts at least
    /// `end_line`), and its outgoing CALLS/IMPORTS edges are still valid.
    pub fn apply_changes_diff(&self, changes: &GraphChanges) -> Result<()> {
        use std::collections::HashSet;

        // 1. Snapshot current state for this file
        let old = self.query_file_node_fingerprints(&changes.file_path)?;
        if old.is_empty() {
            // Nothing on disk yet — fast path is just the bulk insert.
            self.bulk_insert_nodes(&changes.nodes)?;
            self.bulk_insert_edges(&changes.edges)?;
            return Ok(());
        }

        let mut new_ids: HashSet<&str> = HashSet::with_capacity(changes.nodes.len());
        let mut to_upsert: Vec<GraphNode> = Vec::new();
        for n in &changes.nodes {
            new_ids.insert(n.id.as_str());
            let fp_new = NodeFingerprint::from_node(n);
            match old.get(&n.id) {
                Some(prev) if *prev == fp_new => { /* unchanged — skip node upsert */ }
                _ => to_upsert.push(n.clone()),
            }
        }

        // 2. Compute deletions (old ids no longer present)
        let to_delete: Vec<String> = old
            .keys()
            .filter(|id| !new_ids.contains(id.as_str()))
            .cloned()
            .collect();

        // 3. Delete removed nodes (and their outgoing edges)
        if !to_delete.is_empty() {
            self.bulk_delete_nodes(&to_delete)?;
            self.bulk_delete_edges_by_source(&to_delete)?;
        }

        // 4. Clear outgoing edges for EVERY source in this file — not only the
        //    ones whose node fingerprint changed. A function whose body is
        //    edited without changing its (kind, signature, line-span)
        //    fingerprint — e.g. renaming a callee on a single line, or a
        //    comment-only edit — keeps the same fingerprint, so a
        //    fingerprint-gated refresh would leave its old call edges stale.
        //    We've already re-parsed the whole file, so we can safely refresh
        //    all of its edges. Scope stays per-file: we only touch sources
        //    that belong to this file (old ∪ new), never a project-wide sweep.
        let mut file_sources: Vec<String> = old
            .keys()
            .cloned()
            .chain(new_ids.iter().map(|s| s.to_string()))
            .collect();
        file_sources.sort();
        file_sources.dedup();
        if !file_sources.is_empty() {
            self.bulk_delete_edges_by_source(&file_sources)?;
        }

        // 5. Upsert changed/new nodes
        if !to_upsert.is_empty() {
            self.bulk_insert_nodes(&to_upsert)?;
        }

        // 6. Re-insert all of this file's edges (their sources were just
        //    cleared in step 4, so this fully replaces them).
        if !changes.edges.is_empty() {
            self.bulk_insert_edges(&changes.edges)?;
        }

        Ok(())
    }

    /// Read (id → fingerprint) for every node in this file. The fingerprint
    /// captures (kind, signature, start_line, end_line) — the fields that, when
    /// stable, mean "this symbol didn't change."
    fn query_file_node_fingerprints(
        &self,
        file_path: &str,
    ) -> Result<std::collections::HashMap<String, NodeFingerprint>> {
        use std::collections::HashMap;
        let fp = Self::esc(file_path);
        let script = format!(
            "?[id, node_type, signature, start_line, end_line] := \
                 file_path = \"{}\", *code_node:by_file{{file_path, id}}, \
                 *code_node{{id, node_type, signature, start_line, end_line}}",
            fp
        );
        let rows = self.run_query(&script)?;
        let mut out = HashMap::with_capacity(rows.rows.len());
        for row in rows.rows {
            if row.len() < 5 {
                continue;
            }
            let id = match &row[0] {
                cozo_ce::DataValue::Str(s) => s.to_string(),
                _ => continue,
            };
            let kind = match &row[1] {
                cozo_ce::DataValue::Str(s) => s.to_string(),
                _ => String::new(),
            };
            let signature = match &row[2] {
                cozo_ce::DataValue::Str(s) => s.to_string(),
                _ => String::new(),
            };
            let start_line = Self::as_int(row[3].clone()).unwrap_or(0) as usize;
            let end_line = Self::as_int(row[4].clone()).unwrap_or(0) as usize;
            out.insert(
                id,
                NodeFingerprint {
                    kind,
                    signature,
                    start_line,
                    end_line,
                },
            );
        }
        Ok(out)
    }

    /// Delete the named nodes by id. No-op for empty input.
    fn bulk_delete_nodes(&self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let headers = vec!["id".to_string()];
        let rows: Vec<Vec<DataValue>> = ids
            .iter()
            .map(|id| vec![DataValue::from(id.as_str())])
            .collect();
        let mut data = BTreeMap::new();
        // The "-" prefix means delete in import_relations.
        data.insert("-code_node".to_string(), NamedRows::new(headers, rows));
        self.db
            .import_relations(data)
            .map_err(|e| anyhow!("Cozo import_relations(-code_node) error: {}", e))?;
        Ok(())
    }

    /// Delete every edge whose source is in `sources`. Used to clear stale
    /// edges from re-indexed nodes without the project-wide orphan sweep.
    fn bulk_delete_edges_by_source(&self, sources: &[String]) -> Result<()> {
        if sources.is_empty() {
            return Ok(());
        }
        // First query: which (source, target, relation) keys actually exist
        // for these sources. Then delete by exact key — import_relations needs
        // the full primary key for code_edge.
        use std::fmt::Write;
        let mut script = String::with_capacity(128 + sources.len() * 80);
        script.push_str(
            // `source in [..]` before the relation is a key-prefix lookup; `is_in` after it
            // scans every edge, twice per indexed file.
            "?[source, target, relation] := source in [",
        );
        for (i, s) in sources.iter().enumerate() {
            if i > 0 {
                script.push(',');
            }
            let _ = write!(script, "\"{}\"", Self::esc(s));
        }
        script.push_str("], *code_edge{source, target, relation}");
        let rows = self.run_query(&script)?;
        if rows.rows.is_empty() {
            return Ok(());
        }

        let headers = vec![
            "source".to_string(),
            "target".to_string(),
            "relation".to_string(),
        ];
        let del_rows: Vec<Vec<DataValue>> = rows
            .rows
            .into_iter()
            .filter(|r| r.len() >= 3)
            .map(|r| vec![r[0].clone(), r[1].clone(), r[2].clone()])
            .collect();
        let mut data = BTreeMap::new();
        data.insert("-code_edge".to_string(), NamedRows::new(headers, del_rows));
        self.db
            .import_relations(data)
            .map_err(|e| anyhow!("Cozo import_relations(-code_edge) error: {}", e))?;
        Ok(())
    }

    // Fast path for fresh-from-empty index: skips the per-file orphan-edge
    // anti-join in delete_file_data, which is O(N) over the full edge table
    // and degrades to O(N²) over a full reindex. Caller MUST run a single
    // sweep_orphan_edges() pass after the batch.
    pub fn apply_changes_insert_only(&self, changes: &GraphChanges) -> Result<()> {
        self.bulk_insert_nodes(&changes.nodes)?;
        self.bulk_insert_edges(&changes.edges)?;
        Ok(())
    }

    pub fn sweep_orphan_edges(&self) -> Result<()> {
        let _ = self.run_mutable(
            "{?[source, target, relation] := *code_edge{source, target, relation}, \
                not *code_node{id: source} \
            :rm code_edge {source, target, relation}}",
        );
        Ok(())
    }

    /// Remove all nodes + edges for a specific file path
    pub fn delete_file_data(&self, file_path: &str) -> Result<()> {
        let fp = Self::esc(file_path);

        // Delete nodes from this file; edges cascade via target id matching
        let _ = self.run_mutable(&format!(
            "{{?[id] := file_path = \"{}\", *code_node:by_file{{file_path, id}}\n:rm code_node {{id}}}}",
            fp
        ));

        // Delete edges where source or target was in this file (by id prefix — node ids start with file path hash)
        let _ = self.run_mutable(
            "{?[source, target, relation] := *code_edge{source, target, relation}, \
                not *code_node{id: source} \
            :rm code_edge {source, target, relation}}",
        );

        Ok(())
    }

    /// Bulk insert nodes via batched Datalog script
    /// Flatten control chars to spaces so signatures with embedded newlines
    /// (Go, Python docstrings) stay on one line, matching the prior
    /// script-path behavior. Fast path: borrow clean strings as-is.
    fn data_value_text(s: &str) -> DataValue {
        if s.bytes().any(|b| b < 0x20) {
            let flat: String = s
                .chars()
                .map(|c| if (c as u32) < 0x20 { ' ' } else { c })
                .collect();
            DataValue::from(flat.as_str())
        } else {
            DataValue::from(s)
        }
    }

    pub fn bulk_insert_nodes(&self, nodes: &[GraphNode]) -> Result<()> {
        if nodes.is_empty() {
            return Ok(());
        }

        // Native Cozo ingest: skip the Datalog parser entirely. The previous
        // path formatted a giant `{?[...] <- [...] :put code_node {...}}`
        // string and re-parsed it through Cozo's PEG grammar on every batch.
        // For 60K-node corpora that was the dominant cost. import_relations
        // writes directly into the storage layer.
        let headers: Vec<String> = vec![
            "id".into(),
            "name".into(),
            "node_type".into(),
            "file_path".into(),
            "start_line".into(),
            "end_line".into(),
            "start_col".into(),
            "end_col".into(),
            "signature".into(),
            "return_type".into(),
            "framework_role".into(),
        ];
        let rows: Vec<Vec<DataValue>> = nodes
            .iter()
            .map(|n| {
                vec![
                    DataValue::from(n.id.as_str()),
                    Self::data_value_text(&n.name),
                    DataValue::from(n.kind.as_str()),
                    DataValue::from(n.file_path.as_str()),
                    DataValue::from(n.start_line as i64),
                    DataValue::from(n.end_line as i64),
                    DataValue::from(n.start_col as i64),
                    DataValue::from(n.end_col as i64),
                    Self::data_value_text(n.signature.as_deref().unwrap_or("")),
                    Self::data_value_text(n.return_type.as_deref().unwrap_or("")),
                    Self::data_value_text(n.framework_role.as_deref().unwrap_or("")),
                ]
            })
            .collect();

        let mut data = BTreeMap::new();
        data.insert("code_node".to_string(), NamedRows::new(headers, rows));
        self.db
            .import_relations(data)
            .map_err(|e| anyhow!("Cozo import_relations(code_node) error: {}", e))?;
        Ok(())
    }

    /// Bulk insert edges via batched Datalog script.
    ///
    /// CALLS edges whose target is an unresolved placeholder
    /// (`call_<name>` — produced when the parser couldn't find the callee
    /// in the same file) are also queued in `pending_calls` so a later
    /// `resolve_pending_calls` pass can rewrite them to real cross-file
    /// node IDs. Without this enqueue, `code_callers` for any cross-file
    /// callee returned 0 — see MCP_TODO P1.
    /// Query for the file of each node id.
    fn file_of_ids_script<'a>(ids: impl Iterator<Item = &'a str>) -> String {
        let list: Vec<String> = ids.map(|id| format!("\"{}\"", Self::esc(id))).collect();
        format!(
            "?[id, file_path] := id in [{}], *code_node{{id, file_path}}",
            list.join(",")
        )
    }

    pub fn bulk_insert_edges(&self, edges: &[GraphEdge]) -> Result<()> {
        if edges.is_empty() {
            return Ok(());
        }

        if let Ok(mut pending) = self.pending_calls.lock() {
            for e in edges {
                if !matches!(e.relation, EdgeRelation::Calls) {
                    continue;
                }
                if !e.target_id.starts_with("call_") {
                    continue;
                }
                let raw = e
                    .target_name
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| e.target_id.trim_start_matches("call_").to_string());
                // Strip object prefix from JS member calls: "obj.method" → "method"
                // Also strip Rust-style qualifiers: "Type::method" → "method"
                let method = raw
                    .rsplit("::")
                    .next()
                    .unwrap_or(&raw)
                    .rsplit('.')
                    .next()
                    .unwrap_or(&raw)
                    .to_string();
                pending.push((e.source_id.clone(), method, e.call_line));
            }
        }

        // Queue EXTENDS/IMPLEMENTS edges whose target is a synthetic id produced
        // by the graph builder for cross-file parent references.  The synthetic
        // prefix is `class_`, `interface_`, or `trait_`.  A later
        // `resolve_pending_inheritance` pass will rewrite these to real node ids
        // once all files in the project have been indexed.
        if let Ok(mut inh) = self.pending_inheritance.lock() {
            for e in edges {
                let relation_str = match e.relation {
                    EdgeRelation::Extends => "EXTENDS",
                    EdgeRelation::Implements => "IMPLEMENTS",
                    _ => continue,
                };
                let is_synthetic = e.target_id.starts_with("class_")
                    || e.target_id.starts_with("interface_")
                    || e.target_id.starts_with("trait_");
                if !is_synthetic {
                    continue;
                }
                // The target_name field holds the original (unmodified) parent
                // name as emitted by the graph builder, e.g. "Animal".  Fall
                // back to stripping the prefix from the synthetic id.
                let target_name_lc = e
                    .target_name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_lowercase())
                    .unwrap_or_else(|| {
                        // strip "class_" / "interface_" / "trait_"
                        let id = e.target_id.as_str();
                        for pfx in &["class_", "interface_", "trait_"] {
                            if let Some(rest) = id.strip_prefix(pfx) {
                                return rest.to_string();
                            }
                        }
                        id.to_string()
                    });
                inh.push((
                    e.source_id.clone(),
                    target_name_lc,
                    relation_str.to_string(),
                ));
            }
        }

        // Provenance: to distinguish a same-file (certain) CALLS from a
        // cross-file (guessed) one, look up the file_path of every endpoint in
        // this batch. One bounded `is_in` query (keyed on the batch's own ids,
        // not a full-graph scan) keeps the hot ingest path cheap; endpoints not
        // yet in `code_node` fall back to same-file (`false`) per the default.
        let file_of: std::collections::HashMap<String, String> = {
            use std::fmt::Write;
            let mut ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for e in edges {
                ids.insert(e.source_id.as_str());
                ids.insert(e.target_id.as_str());
            }
            if ids.is_empty() {
                std::collections::HashMap::new()
            } else {
                let script = Self::file_of_ids_script(ids.iter().copied());

                self.run_query(&script)
                    .map(|r| {
                        r.rows
                            .into_iter()
                            .filter_map(|row| {
                                let mut it = row.into_iter();
                                let id = Self::as_str(it.next()?)?;
                                let fp = Self::as_str(it.next()?)?;
                                Some((id, fp))
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            }
        };

        // Native Cozo ingest — same rationale as bulk_insert_nodes.
        let headers: Vec<String> = vec![
            "source".into(),
            "target".into(),
            "relation".into(),
            "target_name".into(),
            "call_line".into(),
            "tier".into(),
            "confidence".into(),
            "extractor".into(),
        ];
        let rows: Vec<Vec<DataValue>> = edges
            .iter()
            // Don't persist unresolved CALLS placeholders (`call_*` target).
            // They're already queued in `pending_calls` for resolution into
            // real edges; the persisted placeholder is inert — every CALLS
            // query (get_callers/get_callees/get_cross_file_call_edges) inner-
            // joins the endpoint to `code_node`, which has no row for a `call_*`
            // id — so it only bloated the edge table + `gng export`.
            .filter(|e| {
                !(matches!(e.relation, EdgeRelation::Calls) && e.target_id.starts_with("call_"))
            })
            .map(|e| {
                let rel_str = match e.relation {
                    EdgeRelation::Calls => "CALLS",
                    EdgeRelation::Contains => "CONTAINS",
                    EdgeRelation::Imports => "IMPORTS",
                    EdgeRelation::Extends => "EXTENDS",
                    EdgeRelation::Implements => "IMPLEMENTS",
                    EdgeRelation::HasMethod => "HAS_METHOD",
                    EdgeRelation::HandlesRoute => "HANDLES_ROUTE",
                    EdgeRelation::Injects => "INJECTS",
                    EdgeRelation::UsesType => "USES_TYPE",
                    EdgeRelation::References => "REFERENCES",
                    EdgeRelation::DefUse => "DEF_USE",
                    EdgeRelation::FlowsTo => "FLOWS_TO",
                    EdgeRelation::ReadsEnvVar => "READS_ENV_VAR",
                    EdgeRelation::ReadsConfig => "READS_CONFIG",
                    EdgeRelation::ReferencesSecret => "REFERENCES_SECRET",
                    EdgeRelation::TrueBranch => "TRUE_BRANCH",
                    EdgeRelation::FalseBranch => "FALSE_BRANCH",
                    EdgeRelation::ThrowsTo => "THROWS_TO",
                    EdgeRelation::ReadsTable => "READS_TABLE",
                    EdgeRelation::WritesTable => "WRITES_TABLE",
                    EdgeRelation::AltersTable => "ALTERS_TABLE",
                    EdgeRelation::OwnedBy => "OWNED_BY",
                    EdgeRelation::GovernedBy => "GOVERNED_BY",
                    EdgeRelation::Taints => "TAINTS",
                    EdgeRelation::AuthoredBy => "AUTHORED_BY",
                };
                // Stamp provenance so a guessed edge never looks certain. An
                // edge is cross-file when both endpoints resolve to a known
                // file and those files differ; unknown endpoints default to
                // same-file (certain).
                let cross_file = match (
                    file_of.get(e.source_id.as_str()),
                    file_of.get(e.target_id.as_str()),
                ) {
                    (Some(sf), Some(tf)) => sf != tf,
                    _ => false,
                };
                let (tier, confidence, extractor) =
                    crate::edge_provenance::provenance_for(rel_str, cross_file);
                vec![
                    DataValue::from(e.source_id.as_str()),
                    DataValue::from(e.target_id.as_str()),
                    DataValue::from(rel_str),
                    Self::data_value_text(e.target_name.as_deref().unwrap_or("")),
                    DataValue::from(e.call_line as i64),
                    DataValue::from(tier),
                    DataValue::from(confidence),
                    Self::data_value_text(extractor),
                ]
            })
            .collect();

        let mut data = BTreeMap::new();
        data.insert("code_edge".to_string(), NamedRows::new(headers, rows));
        self.db
            .import_relations(data)
            .map_err(|e| anyhow!("Cozo import_relations(code_edge) error: {}", e))?;
        Ok(())
    }

    /// Get the shared pending_calls queue for the parser to push caller→method pairs
    pub fn get_pending_calls(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<(String, String, usize)>>> {
        self.pending_calls.clone()
    }

    /// Resolve all queued cross-file CALLS edges. Same heuristic as FalkorDB path:
    /// skip overly common method names, try `Type::method` qualified lookup first,
    /// then fall back to any node with matching name in a different file.
    ///
    /// Complexity: fetches the graph ONCE into in-memory hashmaps (O(m)), then
    /// resolves each pending call via O(1) lookup. Total: O(n + m) instead of
    /// the naive O(n × m) that would re-query cozo per pending call.
    /// Delete persisted CALLS edges whose target is an unresolved `call_*`
    /// placeholder. These never resolve to a real node, are filtered out of
    /// every query (the inner-join to `code_node` drops them), and so only
    /// inflate the edge table and `gng export`. Best-effort: a failure here
    /// (e.g. a transient DB lock) must never break resolution. Returns the
    /// number of placeholder edges removed.
    pub fn prune_unresolved_call_placeholders(&self) -> usize {
        let before = self
            .run_query(
                "?[source, target] := *code_edge{source, target, relation}, \
                   relation = 'CALLS', starts_with(target, 'call_')",
            )
            .map(|r| r.rows.len())
            .unwrap_or(0);
        if before == 0 {
            return 0;
        }
        let _ = self.run_mutable(
            "{?[source, target, relation] := \
                *code_edge{source, target, relation}, \
                relation = 'CALLS', starts_with(target, 'call_') \
              :rm code_edge {source, target, relation}}",
        );
        before
    }

    pub fn resolve_pending_calls(&self) -> Result<usize> {
        use std::collections::HashMap;

        // Prune any inert unresolved CALLS placeholders (`call_*` target) left
        // in the graph by older indexing runs. These are filtered out of every
        // query, so deleting them only slims the edge table + `gng export`.
        // Best-effort and unconditional (runs before the empty-pending early
        // return) so a daemon restart cleans a pre-existing graph even when no
        // files changed. New placeholders are no longer persisted (see
        // bulk_insert_edges), so after one prune this is a no-op.
        self.prune_unresolved_call_placeholders();

        // Two file paths belong to the same call-resolution language family
        // when their extensions map to the same family. Cross-file name-based
        // call resolution must stay within a family so a Rust caller never
        // links to a TypeScript target on a shared method name.
        fn lang_family(path: &str) -> Option<&'static str> {
            match path.rsplit('.').next().unwrap_or("") {
                "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Some("js"),
                "rs" => Some("rs"),
                "py" | "pyi" => Some("py"),
                "go" => Some("go"),
                "java" => Some("java"),
                "rb" => Some("rb"),
                "php" => Some("php"),
                "cs" => Some("cs"),
                "c" | "h" | "cc" | "cpp" | "hpp" | "cxx" | "hxx" => Some("c"),
                "swift" => Some("swift"),
                "kt" | "kts" => Some("kt"),
                _ => None,
            }
        }
        fn same_call_language(a: &str, b: &str) -> bool {
            match (lang_family(a), lang_family(b)) {
                (Some(x), Some(y)) => x == y,
                // Unknown extension on either side: fall back to comparing the
                // raw extensions so we neither over-link nor block legitimate
                // same-extension matches.
                _ => a.rsplit('.').next() == b.rsplit('.').next(),
            }
        }

        let pending: Vec<(String, String, usize)> = {
            let mut queue = self
                .pending_calls
                .lock()
                .map_err(|e| anyhow!("Lock error: {}", e))?;
            std::mem::take(&mut *queue)
        };

        if pending.is_empty() {
            return Ok(0);
        }

        let overly_common: std::collections::HashSet<&str> = [
            // Rust standard traits / methods
            "new",
            "default",
            "from",
            "into",
            "clone",
            "fmt",
            "drop",
            "eq",
            "ne",
            "hash",
            "cmp",
            "partial_cmp",
            "as_str",
            "as_ref",
            "to_string",
            "to_owned",
            "ok",
            "err",
            "unwrap",
            "expect",
            "map",
            "and_then",
            "is_empty",
            "len",
            "push",
            "pop",
            "insert",
            "get",
            "set",
            "read",
            "write",
            "flush",
            "close",
            // JS/TS Promise & async
            "then",
            "catch",
            "finally",
            "resolve",
            "reject",
            "all",
            "race",
            // JS/TS Array iteration (built-in, not user-defined)
            "foreach",
            "filter",
            "find",
            "reduce",
            "some",
            "every",
            "flat",
            "flatmap",
            "join",
            "slice",
            "splice",
            "includes",
            "sort",
            "reverse",
            "entries",
            "values",
            "keys",
            // JS/TS String built-ins
            "split",
            "trim",
            "replace",
            "startswith",
            "endswith",
            "substring",
            "tolowercase",
            "touppercase",
            "charat",
            "charcodeat",
            // JS/TS Object / Function built-ins
            "assign",
            "freeze",
            "bind",
            "call",
            "apply",
            // Console / logging (appear in every file)
            "log",
            "warn",
            "error",
            "info",
            "debug",
            "trace",
            // Node.js path module — path.basename(), path.dirname(), etc.
            "basename",
            "dirname",
            "extname",
            // HTTP response body parsers — response.json(), response.text(), etc.
            "json",
            "text",
            "arraybuffer",
            "formdata",
            // Text/binary decoders — new TextDecoder().decode(), atob, etc.
            "decode",
            "encode",
            // Terminal color/style helpers — picocolors, chalk dim(), green(), etc.
            "dim",
            "green",
            "red",
            "yellow",
            "blue",
            "cyan",
            "magenta",
            "bold",
            "italic",
        ]
        .iter()
        .copied()
        .collect();

        let mut seen = std::collections::HashSet::new();
        let unique: Vec<_> = pending
            .iter()
            .filter(|(caller, method, _line)| {
                method.len() >= 3
                    && !method.ends_with('!')
                    && !overly_common.contains(method.to_lowercase().as_str())
                    && seen.insert((caller.clone(), method.clone()))
            })
            .collect();

        if unique.is_empty() {
            return Ok(0);
        }

        // === One-shot graph fetch ===
        // Pull every code_node once and build in-memory indexes:
        //  1. id → file_path (for same-file exclusion)
        //  2. lowercase name → Vec<(id, file_path)>  (for name lookup)
        let all_nodes =
            self.run_query("?[id, name, file_path] := *code_node{id, name, file_path}")?;
        let mut id_to_file: HashMap<String, String> = HashMap::with_capacity(all_nodes.rows.len());
        // lowercase key → Vec<(id, file_path, original_name)>
        let mut name_index: HashMap<String, Vec<(String, String, String)>> = HashMap::new();

        for row in all_nodes.rows {
            let cols: Vec<DataValue> = row;
            if cols.len() < 3 {
                continue;
            }
            let id = Self::as_str(cols[0].clone()).unwrap_or_default();
            let name = Self::as_str(cols[1].clone()).unwrap_or_default();
            let file_path = Self::as_str(cols[2].clone()).unwrap_or_default();
            if id.is_empty() || name.is_empty() {
                continue;
            }
            id_to_file.insert(id.clone(), file_path.clone());
            name_index
                .entry(name.to_lowercase())
                .or_default()
                .push((id, file_path, name));
        }

        // Deterministic candidate order: the same graph must always resolve to the
        // same edges. Cross-file resolution picks the "first" different-file node for
        // a name, but the code_node query has no ORDER BY and parallel indexing
        // inserts nodes non-deterministically — so without a stable order that pick
        // (and the whole caller graph) varies run-to-run for any name defined in
        // multiple files. Sort each candidate list by (file_path, id).
        for cands in name_index.values_mut() {
            cands.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        }

        // === One-shot parent→method fetch for Type::method resolution ===
        // For each CONTAINS edge, record (parent_name_lower, method_name_lower) → child_id
        let parent_methods = self.run_query(
            "?[parent_name, target_id, target_name] := \
               *code_node{id: parent_id, name: parent_name}, \
               *code_edge{source: parent_id, target: target_id, relation: rel}, \
               rel = 'CONTAINS', \
               *code_node{id: target_id, name: target_name}",
        )?;
        let mut qualified_index: HashMap<(String, String), String> = HashMap::new();
        for row in parent_methods.rows {
            let cols: Vec<DataValue> = row;
            if cols.len() < 3 {
                continue;
            }
            let parent_name = Self::as_str(cols[0].clone()).unwrap_or_default();
            let target_id = Self::as_str(cols[1].clone()).unwrap_or_default();
            let target_name = Self::as_str(cols[2].clone()).unwrap_or_default();
            if parent_name.is_empty() || target_name.is_empty() || target_id.is_empty() {
                continue;
            }
            qualified_index
                .entry((parent_name.to_lowercase(), target_name.to_lowercase()))
                .or_insert(target_id);
        }

        // === Resolve each pending call via O(1) lookups ===
        let mut new_edges: Vec<GraphEdge> = Vec::new();
        for (caller_id, method_name, call_line) in &unique {
            let caller_file = id_to_file
                .get(caller_id.as_str())
                .cloned()
                .unwrap_or_default();

            // Try qualified "Type::method" first
            let mut matched_target: Option<String> = None;
            if method_name.contains("::") {
                let parts: Vec<&str> = method_name.split("::").collect();
                if parts.len() == 2 {
                    let key = (parts[0].to_lowercase(), parts[1].to_lowercase());
                    if let Some(target_id) = qualified_index.get(&key)
                        && target_id != caller_id
                    {
                        matched_target = Some(target_id.clone());
                    }
                }
            }

            // Fall back: first same-name node in a DIFFERENT file
            if matched_target.is_none() {
                // PascalCase callee names (class constructors via `new`) require an exact
                // case-sensitive match so that `new Request(...)` never resolves to a
                // user-defined function named `request`.
                let pascal = method_name.chars().next().is_some_and(|c| c.is_uppercase());
                if let Some(candidates) = name_index.get(&method_name.to_lowercase()) {
                    for (target_id, target_file, orig_name) in candidates {
                        if target_id == caller_id {
                            continue;
                        }
                        if !caller_file.is_empty() && target_file == &caller_file {
                            continue;
                        }
                        // Never resolve across language families (e.g. a Rust
                        // caller to a TypeScript target) just because a method
                        // name collides. Doing so fabricates cross-package,
                        // cross-language dependency cycles and nonsensical call
                        // chains (observed: a 52-file SCC mixing a Tauri Rust
                        // crate with a NestJS backend).
                        if !caller_file.is_empty() && !same_call_language(&caller_file, target_file)
                        {
                            continue;
                        }
                        // PascalCase callee must match the indexed node name exactly
                        if pascal && orig_name != method_name {
                            continue;
                        }
                        matched_target = Some(target_id.clone());
                        break;
                    }
                }
            }

            if let Some(target_id) = matched_target {
                new_edges.push(GraphEdge {
                    source_id: caller_id.clone(),
                    target_id,
                    relation: EdgeRelation::Calls,
                    target_name: Some(method_name.clone()),
                    call_line: *call_line,
                });
            }
        }

        // === Single bulk insert ===
        let created = new_edges.len();
        if created > 0 {
            self.bulk_insert_edges(&new_edges)?;
        }
        Ok(created)
    }

    /// Get the shared pending_inheritance queue.
    pub fn get_pending_inheritance(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>> {
        self.pending_inheritance.clone()
    }

    /// Resolve all queued EXTENDS/IMPLEMENTS edges that were stored with synthetic
    /// target ids (`class_<name>` / `interface_<name>` / `trait_<name>`).
    ///
    /// For each queued `(source_id, target_name_lowercase, relation)` triple:
    ///   1. Look up nodes whose name matches `target_name_lowercase` (case-insensitive)
    ///      and whose kind is CLASS, STRUCT, INTERFACE, or TRAIT.
    ///   2. If a match exists and it is not the same node as the source, insert a
    ///      real edge `(source_id) -[relation]-> (real_target_id)`.
    ///   3. The synthetic edge inserted during `bulk_insert_edges` is left in place
    ///      as a fallback for unresolved cross-package references.
    ///
    /// Complexity: O(n + m) — one graph fetch, then O(1) lookup per queued triple.
    pub fn resolve_pending_inheritance(&self) -> Result<usize> {
        use std::collections::HashMap;

        let pending: Vec<(String, String, String)> = {
            let mut queue = self
                .pending_inheritance
                .lock()
                .map_err(|e| anyhow!("Lock error: {}", e))?;
            std::mem::take(&mut *queue)
        };

        if pending.is_empty() {
            return Ok(0);
        }

        // Deduplicate: same (source, target_name, relation) only once.
        let mut seen = std::collections::HashSet::new();
        let unique: Vec<_> = pending
            .iter()
            .filter(|(src, tgt, rel)| seen.insert((src.clone(), tgt.clone(), rel.clone())))
            .collect();

        if unique.is_empty() {
            return Ok(0);
        }

        // Fetch every class/struct/interface/trait node once — build a
        // lowercase-name → Vec<(id, file_path)> index for O(1) lookup.
        let type_nodes = self.run_query(
            "?[id, name, file_path, node_type] := \
               *code_node{id, name, file_path, node_type: node_type}, \
               (node_type = 'CLASS' or node_type = 'STRUCT' \
                or node_type = 'INTERFACE' or node_type = 'TRAIT')",
        )?;

        // lowercase name → Vec<(id, file_path)>
        let mut name_index: HashMap<String, Vec<(String, String)>> = HashMap::new();
        let mut id_to_file: HashMap<String, String> = HashMap::new();
        for row in type_nodes.rows {
            let cols: Vec<DataValue> = row;
            if cols.len() < 3 {
                continue;
            }
            let id = Self::as_str(cols[0].clone()).unwrap_or_default();
            let name = Self::as_str(cols[1].clone()).unwrap_or_default();
            let file_path = Self::as_str(cols[2].clone()).unwrap_or_default();
            if id.is_empty() || name.is_empty() {
                continue;
            }
            id_to_file.insert(id.clone(), file_path.clone());
            name_index
                .entry(name.to_lowercase())
                .or_default()
                .push((id, file_path));
        }

        // Resolve each queued triple.
        let mut new_edges: Vec<GraphEdge> = Vec::new();
        for (source_id, target_name_lc, relation_str) in &unique {
            let source_file = id_to_file
                .get(source_id.as_str())
                .cloned()
                .unwrap_or_default();

            let relation = match relation_str.as_str() {
                "EXTENDS" => EdgeRelation::Extends,
                "IMPLEMENTS" => EdgeRelation::Implements,
                _ => continue,
            };

            if let Some(candidates) = name_index.get(target_name_lc.as_str()) {
                for (target_id, target_file) in candidates {
                    if target_id == source_id {
                        continue;
                    }
                    // Prefer a match in a different file (cross-file resolution is the
                    // whole point), but also accept a same-file match to handle the
                    // rare case where a file both declares and subclasses a type.
                    let _ = target_file; // used only for the comment above; no exclusion needed
                    let _ = source_file.as_str();
                    new_edges.push(GraphEdge {
                        source_id: source_id.clone(),
                        target_id: target_id.clone(),
                        relation,
                        target_name: Some(target_name_lc.clone()),
                        call_line: 0,
                    });
                    // Take the first (and usually only) match per name.
                    break;
                }
            }
        }

        let created = new_edges.len();
        if created > 0 {
            self.bulk_insert_edges(&new_edges)?;
        }
        Ok(created)
    }

    /// Check if any nodes exist for a given file
    pub fn file_has_nodes(&self, file_path: &str) -> Result<bool> {
        let result = self.run_query(&format!(
            "?[count(id)] := *code_node{{id, file_path}}, file_path = \"{}\"",
            Self::esc(file_path)
        ))?;
        Ok(Self::extract_count(result) > 0)
    }

    /// Get all distinct file paths that have nodes indexed
    pub fn get_indexed_files(&self) -> Result<Vec<String>> {
        let result = self.run_query("?[file_path] := *code_node{id, file_path}")?;
        let mut files: Vec<String> = result
            .rows
            .into_iter()
            .filter_map(|row| match row.into_iter().next() {
                Some(DataValue::Str(s)) => Some(s.to_string()),
                _ => None,
            })
            .collect();
        files.sort();
        files.dedup();
        Ok(files)
    }

    // =========================================================================
    // QUERY OPERATIONS
    // =========================================================================

    pub fn get_callers(&self, function_name: &str) -> Result<Vec<String>> {
        let result = self.run_query(&format!(
            "?[caller_name] := \
               *code_node{{id: target_id, name: \"{}\"}}, \
               *code_edge{{source: source_id, target: target_id, relation}}, \
               relation = 'CALLS', \
               *code_node{{id: source_id, name: caller_name}}",
            Self::esc(function_name)
        ))?;
        Ok(Self::extract_string_column(result))
    }

    /// Like get_callers but also returns the caller's file_path + start_line so
    /// the MCP wrapper can render `name (file:line)` instead of bare names.
    /// All (file_path, import_text) pairs whose import statement contains
    /// `needle` (case-insensitive substring). Backs `code_imports` — replaces
    /// the older ripgrep-based handler with a graph query.
    pub fn get_files_importing(&self, needle: &str) -> Result<Vec<(String, String)>> {
        // Cozo has no substring operator — fetch all IMPORTS rows, filter
        // in Rust. The graph stores one IMPORT node per import statement
        // so row counts stay linear in lines-of-import-text, which is
        // small even for big repos.
        let result = self.run_query(
            "?[file_path, import_name] := \
               *code_edge{source: file_id, target: import_id, relation}, \
               relation = 'IMPORTS', \
               *code_node{id: import_id, name: import_name, node_type}, \
               node_type = 'IMPORT', \
               *code_node{id: file_id, file_path}",
        )?;
        let needle_lc = needle.to_lowercase();
        let mut out: Vec<(String, String)> = result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let file = Self::as_str(it.next()?)?;
                let import = Self::as_str(it.next()?)?;
                if import.to_lowercase().contains(&needle_lc) {
                    Some((file, import))
                } else {
                    None
                }
            })
            .collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    pub fn get_callers_with_locations(
        &self,
        function_name: &str,
    ) -> Result<Vec<(String, String, i64, i64)>> {
        let result = self.run_query(&format!(
            "?[caller_name, caller_file, caller_line, call_site_line] := \
               *code_node{{id: target_id, name: \"{}\"}}, \
               *code_edge{{source: source_id, target: target_id, relation, call_line: call_site_line}}, \
               relation = 'CALLS', \
               *code_node{{id: source_id, name: caller_name, \
                          file_path: caller_file, start_line: caller_line}}",
            Self::esc(function_name)
        ))?;
        Ok(Self::extract_name_file_line_callsite(result))
    }

    pub fn get_callees(&self, function_name: &str) -> Result<Vec<String>> {
        let result = self.run_query(&format!(
            "?[callee_name] := \
               *code_node{{id: source_id, name: \"{}\"}}, \
               *code_edge{{source: source_id, target: target_id, relation}}, \
               relation = 'CALLS', \
               *code_node{{id: target_id, name: callee_name}}",
            Self::esc(function_name)
        ))?;
        Ok(Self::extract_string_column(result))
    }

    pub fn get_callees_with_locations(
        &self,
        function_name: &str,
    ) -> Result<Vec<(String, String, i64, i64)>> {
        let result = self.run_query(&format!(
            "?[callee_name, callee_file, callee_line, call_site_line] := \
               *code_node{{id: source_id, name: \"{}\"}}, \
               *code_edge{{source: source_id, target: target_id, relation, call_line: call_site_line}}, \
               relation = 'CALLS', \
               *code_node{{id: target_id, name: callee_name, \
                          file_path: callee_file, start_line: callee_line}}",
            Self::esc(function_name)
        ))?;
        Ok(Self::extract_name_file_line_callsite(result))
    }

    /// Like `get_callees_with_locations` but also surfaces each CALLS edge's
    /// provenance `tier` (`"certain"` for a same-file AST fact, `"may"` for a
    /// cross-file guess) so callers can distinguish a hard fact from an
    /// inference. Returns `(callee_name, callee_file, callee_line, call_site_line, tier)`.
    pub fn get_callees_with_provenance(
        &self,
        function_name: &str,
    ) -> Result<Vec<(String, String, i64, i64, String)>> {
        let result = self.run_query(&format!(
            "?[callee_name, callee_file, callee_line, call_site_line, tier] := \
               *code_node{{id: source_id, name: \"{}\"}}, \
               *code_edge{{source: source_id, target: target_id, relation, \
                          call_line: call_site_line, tier}}, \
               relation = 'CALLS', \
               *code_node{{id: target_id, name: callee_name, \
                          file_path: callee_file, start_line: callee_line}}",
            Self::esc(function_name)
        ))?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let name = Self::as_str(it.next()?)?;
                let file = Self::as_str(it.next()?)?;
                let line = Self::as_int(it.next()?)?;
                let call_site = Self::as_int(it.next()?).unwrap_or(0);
                let tier = Self::as_str(it.next()?).unwrap_or_else(|| "certain".to_string());
                Some((name, file, line, call_site, tier))
            })
            .collect())
    }

    /// Pull every cross-file (source_file, target_file) edge induced by CALLS.
    /// Used to build the file-level dependency graph for cycle detection.
    pub fn get_cross_file_call_edges(&self) -> Result<Vec<(String, String)>> {
        let result = self.run_query(
            "?[source_file, target_file] := \
               *code_edge{source: src_id, target: tgt_id, relation}, \
               relation = 'CALLS', \
               *code_node{id: src_id, file_path: source_file}, \
               *code_node{id: tgt_id, file_path: target_file}, \
               source_file != target_file",
        )?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let s = Self::as_str(it.next()?)?;
                let t = Self::as_str(it.next()?)?;
                Some((s, t))
            })
            .collect())
    }

    pub fn query_all_nodes(&self) -> Result<Vec<(String, String, String, String, i64, i64)>> {
        let result = self.run_query(
            "?[id, name, node_type, file_path, start_line, end_line] := \
               *code_node{id, name, node_type, file_path, start_line, end_line}",
        )?;
        Ok(Self::node_rows(result))
    }

    fn node_rows(result: NamedRows) -> Vec<(String, String, String, String, i64, i64)> {
        result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let id = Self::as_str(it.next()?)?;
                let name = Self::as_str(it.next()?)?;
                let node_type = Self::as_str(it.next()?)?;
                let file_path = Self::as_str(it.next()?)?;
                let start_line = Self::as_int(it.next()?)?;
                let end_line = Self::as_int(it.next()?)?;
                Some((id, name, node_type, file_path, start_line, end_line))
            })
            .collect()
    }

    // Narrow node queries. A full load of a large graph costs about 1 GB, so a
    // caller that only needs some nodes filters inside the database. Rows come
    // back in the same order as `query_all_nodes`.

    /// `condition` refers to the search text as `$needle`: a parameter, so no
    /// name needs escaping.
    fn query_nodes_where(
        &self,
        condition: &str,
        needle: &str,
    ) -> Result<Vec<(String, String, String, String, i64, i64)>> {
        let script = format!(
            "?[id, name, node_type, file_path, start_line, end_line] := \
               *code_node{{id, name, node_type, file_path, start_line, end_line}}, {condition}"
        );
        let params = BTreeMap::from([("needle".to_string(), DataValue::from(needle))]);
        let result = self.run_script_retrying(&script, params, ScriptMutability::Immutable)?;
        Ok(Self::node_rows(result))
    }

    pub fn query_nodes_name_contains(
        &self,
        needle: &str,
    ) -> Result<Vec<(String, String, String, String, i64, i64)>> {
        self.query_nodes_where("str_includes(name, $needle)", needle)
    }

    pub fn query_nodes_name_contains_ignore_case(
        &self,
        needle: &str,
    ) -> Result<Vec<(String, String, String, String, i64, i64)>> {
        self.query_nodes_where(
            "str_includes(lowercase(name), $needle)",
            &needle.to_lowercase(),
        )
    }

    pub fn query_nodes_path_contains(
        &self,
        needle: &str,
    ) -> Result<Vec<(String, String, String, String, i64, i64)>> {
        self.query_nodes_where("str_includes(file_path, $needle)", needle)
    }

    /// Paths of up to `limit` indexed files.
    pub fn query_file_paths(&self, limit: usize) -> Result<Vec<String>> {
        let result = self.run_query(&format!(
            "?[id, file_path] := *code_node{{id, node_type, file_path}}, \
               node_type = \"FILE\", file_path != \"\" :order id :limit {limit}"
        ))?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| Self::as_str(row.into_iter().nth(1)?))
            .collect())
    }

    pub fn count_nodes_by_type(&self) -> Result<std::collections::HashMap<String, usize>> {
        let result = self.run_query("?[node_type, count(id)] := *code_node{id, node_type}")?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let node_type = Self::as_str(it.next()?)?;
                let count = Self::as_int(it.next()?)?;
                Some((node_type, count as usize))
            })
            .collect())
    }

    /// Query only FUNCTION/METHOD nodes — faster for deadgame scan
    pub fn query_fn_nodes(&self) -> Result<Vec<(String, String, String, i64, i64)>> {
        let result = self.run_query(
            "?[id, name, file_path, start_line, end_line] := \
               *code_node{id, name, node_type, file_path, start_line, end_line}, \
               node_type in [\"FUNCTION\", \"METHOD\"]",
        )?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let id = Self::as_str(it.next()?)?;
                let name = Self::as_str(it.next()?)?;
                let file_path = Self::as_str(it.next()?)?;
                let start_line = Self::as_int(it.next()?)?;
                let end_line = Self::as_int(it.next()?)?;
                Some((id, name, file_path, start_line, end_line))
            })
            .collect())
    }

    /// Query only CALLS edges — faster for deadgame scan
    pub fn query_calls_edges(&self) -> Result<Vec<(String, String, i64)>> {
        let result = self.run_query(
            "?[source, target, call_line] := *code_edge{source, target, relation, call_line}, relation = \"CALLS\"",
        )?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let source = Self::as_str(it.next()?)?;
                let target = Self::as_str(it.next()?)?;
                let call_line = Self::as_int(it.next()?).unwrap_or(0);
                Some((source, target, call_line))
            })
            .collect())
    }

    pub fn query_all_edges(&self) -> Result<Vec<(String, String, String, i64)>> {
        let result = self.run_query(
            "?[source, target, relation, call_line] := *code_edge{source, target, relation, call_line}",
        )?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let source = Self::as_str(it.next()?)?;
                let target = Self::as_str(it.next()?)?;
                let relation = Self::as_str(it.next()?)?;
                let call_line = Self::as_int(it.next()?).unwrap_or(0);
                Some((source, target, relation, call_line))
            })
            .collect())
    }

    pub fn get_stats(&self) -> Result<GraphStats> {
        let n_result = self.run_query("?[count(id)] := *code_node{id}")?;
        let e_result =
            self.run_query("?[count(source)] := *code_edge{source, target, relation}")?;

        let nodes = Self::extract_count(n_result);
        let edges = Self::extract_count(e_result);

        Ok(GraphStats { nodes, edges })
    }

    /// Find elements in a specific file (like code_structure)
    pub fn get_file_elements(&self, file_path: &str) -> Result<Vec<String>> {
        let result = self.run_query(&format!(
            "?[name] := *code_node{{id, name, file_path}}, file_path = \"{}\"",
            Self::esc(file_path)
        ))?;
        Ok(Self::extract_string_column(result))
    }

    // =========================================================================
    // GRAPH MEMORY (v0.1 — additive, no schema bump)
    //
    // Memory rides on `code_node` with node_type='MEMORY' and edges live on
    // `code_edge` with relations ABOUT / MENTIONS_FILE / TAGGED / IN_SESSION /
    // REFERENCES / FOLLOWS. Node ids are prefixed `memory:<uuid>` so they
    // never collide with real code symbols.
    // =========================================================================

    /// Upsert a memory node into the code graph. `id` is the caller-supplied
    /// memory id (we prefix `memory:` internally so the namespace is unique).
    /// `text` is stored in `signature` so the existing `code_node` schema
    /// carries everything we need without a column add — `signature` is the
    /// only free-form String column already available for arbitrary content.
    pub fn upsert_memory_node(
        &self,
        id: &str,
        text: &str,
        project: &str,
        created_at: &str,
    ) -> Result<()> {
        let node_id = format!("memory:{}", id);
        let one_line: String = text
            .chars()
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        self.run_mutable(&format!(
            "{{?[id, name, node_type, file_path, start_line, end_line, start_col, end_col, signature, return_type, framework_role] <- \
              [[\"{}\", \"{}\", \"MEMORY\", \"{}\", 0, 0, 0, 0, \"{}\", \"\", \"\"]] \
              :put code_node {{id => name, node_type, file_path, start_line, end_line, start_col, end_col, signature, return_type, framework_role}}}}",
            Self::esc(&node_id),
            Self::esc(id),
            Self::esc(&format!("memory:{}", project)),
            Self::esc(&one_line),
        ))?;
        // Bookkeeping in framework_role: store created_at for chronological
        // ordering inside the same project. Schema already has the column.
        self.run_mutable(&format!(
            "{{?[id, framework_role] <- [[\"{}\", \"{}\"]] \
              :update code_node {{id => framework_role}}}}",
            Self::esc(&node_id),
            Self::esc(created_at),
        ))?;
        Ok(())
    }

    /// Add a directed edge from a memory node to any target. Idempotent on
    /// (source, target, relation) — the `code_edge` schema already keys on
    /// that tuple. Targets are resolved code node ids (or another memory
    /// node id for REFERENCES / FOLLOWS).
    pub fn add_memory_edge(
        &self,
        memory_id: &str,
        target_id: &str,
        relation: &str,
        target_name: &str,
    ) -> Result<()> {
        let source = if memory_id.starts_with("memory:") {
            memory_id.to_string()
        } else {
            format!("memory:{}", memory_id)
        };
        self.run_mutable(&format!(
            "{{?[source, target, relation, target_name, call_line] <- \
              [[\"{}\", \"{}\", \"{}\", \"{}\", 0]] \
              :put code_edge {{source, target, relation => target_name, call_line}}}}",
            Self::esc(&source),
            Self::esc(target_id),
            Self::esc(relation),
            Self::esc(target_name),
        ))?;
        Ok(())
    }

    /// Memories whose ABOUT edge points at the named symbol. Resolves the
    /// symbol name to its current node id, then returns the (memory_id, text)
    /// pairs. Empty when nothing matches — callers fall back to flat search.
    pub fn query_memories_about(&self, symbol_name: &str) -> Result<Vec<(String, String)>> {
        let result = self.run_query(&format!(
            "?[mid, text] := \
              *code_node{{id: target_id, name: \"{}\"}}, \
              *code_edge{{source: mid, target: target_id, relation: \"ABOUT\"}}, \
              *code_node{{id: mid, signature: text, node_type: \"MEMORY\"}}",
            Self::esc(symbol_name)
        ))?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mid = row.first()?.get_str()?.to_string();
                let text = row.get(1)?.get_str()?.to_string();
                Some((
                    mid.strip_prefix("memory:").unwrap_or(&mid).to_string(),
                    text,
                ))
            })
            .collect())
    }

    /// Memories whose MENTIONS_FILE edge points at the given file path.
    pub fn query_memories_mentioning_file(&self, file_path: &str) -> Result<Vec<(String, String)>> {
        let result = self.run_query(&format!(
            "?[mid, text] := \
              *code_edge{{source: mid, target: \"file:{}\", relation: \"MENTIONS_FILE\"}}, \
              *code_node{{id: mid, signature: text, node_type: \"MEMORY\"}}",
            Self::esc(file_path)
        ))?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mid = row.first()?.get_str()?.to_string();
                let text = row.get(1)?.get_str()?.to_string();
                Some((
                    mid.strip_prefix("memory:").unwrap_or(&mid).to_string(),
                    text,
                ))
            })
            .collect())
    }

    /// Count of memory nodes currently in the graph. Used by the importer
    /// to confirm round-trip integrity.
    pub fn count_memory_nodes(&self) -> Result<usize> {
        let result =
            self.run_query("?[count(id)] := *code_node{id, node_type}, node_type = \"MEMORY\"")?;
        Ok(Self::extract_count(result))
    }

    /// Resolve a symbol name to its node id, if exactly one matches. Used
    /// by the importer's auto-link pass — ambiguous matches (two symbols
    /// with the same name in different files) skip linking; v0.2 can do
    /// project-scoped disambiguation.
    pub fn resolve_symbol_to_id(&self, name: &str) -> Result<Option<String>> {
        let result = self.run_query(&format!(
            "?[id] := *code_node{{id, name, node_type}}, name = \"{}\", node_type != \"MEMORY\"",
            Self::esc(name)
        ))?;
        if result.rows.len() != 1 {
            return Ok(None);
        }
        Ok(result.rows[0]
            .first()
            .and_then(|v| v.get_str())
            .map(|s| s.to_string()))
    }

    // =========================================================================
    // KNOWLEDGE LAYER
    // =========================================================================

    pub fn knowledge_save(
        &self,
        subject: &str,
        note: &str,
        links: &[String],
        tags: &[String],
    ) -> Result<usize> {
        let now = chrono::Utc::now().to_rfc3339();
        let linked_str = links.join(",");
        let tags_str = tags.join(",");

        // Upsert via :put
        self.run_mutable(&format!(
            "{{?[subject, note, tags, linked_names, created_at, updated_at] <- [[\"{}\", \"{}\", \"{}\", \"{}\", \"{}\", \"{}\"]] \
             :put knowledge {{subject => note, tags, linked_names, created_at, updated_at}}}}",
            Self::esc(subject),
            Self::esc(note),
            Self::esc(&tags_str),
            Self::esc(&linked_str),
            now,
            now,
        ))?;

        // Count total
        let result = self.run_query("?[count(subject)] := *knowledge{subject}")?;
        Ok(Self::extract_count(result))
    }

    pub fn knowledge_read(&self, subject: &str) -> Result<Option<KnowledgeNode>> {
        let result = self.run_query(&format!(
            "?[subject, note, tags, linked_names, created_at, updated_at] := \
               *knowledge{{subject, note, tags, linked_names, created_at, updated_at}}, \
               subject = \"{}\"",
            Self::esc(subject)
        ))?;
        Ok(Self::parse_knowledge_rows(result).into_iter().next())
    }

    pub fn knowledge_search(&self, _query: &str) -> Result<Vec<KnowledgeNode>> {
        // CozoDB doesn't have built-in substring search in the free tier;
        // fetch all and filter in Rust (OK for typical KB sizes)
        let result = self.run_query(
            "?[subject, note, tags, linked_names, created_at, updated_at] := \
               *knowledge{subject, note, tags, linked_names, created_at, updated_at}",
        )?;
        let all = Self::parse_knowledge_rows(result);
        let q = _query.to_lowercase();
        Ok(all
            .into_iter()
            .filter(|k| {
                k.subject.to_lowercase().contains(&q)
                    || k.note.to_lowercase().contains(&q)
                    || k.tags.iter().any(|t| t.to_lowercase().contains(&q))
            })
            .collect())
    }

    pub fn knowledge_list(&self) -> Result<Vec<KnowledgeNode>> {
        let result = self.run_query(
            "?[subject, note, tags, linked_names, created_at, updated_at] := \
               *knowledge{subject, note, tags, linked_names, created_at, updated_at}",
        )?;
        Ok(Self::parse_knowledge_rows(result))
    }

    pub fn knowledge_delete(&self, subject: &str) -> Result<bool> {
        // Check existence
        let check = self.run_query(&format!(
            "?[subject] := *knowledge{{subject}}, subject = \"{}\"",
            Self::esc(subject)
        ))?;
        if check.rows.is_empty() {
            return Ok(false);
        }
        self.run_mutable(&format!(
            "{{?[subject] <- [[\"{}\"]] :rm knowledge {{subject}}}}",
            Self::esc(subject)
        ))?;
        Ok(true)
    }

    pub fn knowledge_for_symbol(&self, symbol_name: &str) -> Result<Vec<KnowledgeNode>> {
        // linked_names is a comma-joined string, so we filter in Rust
        let all = self.knowledge_list()?;
        Ok(all
            .into_iter()
            .filter(|k| k.linked_nodes.iter().any(|n| n == symbol_name))
            .collect())
    }

    // =========================================================================
    // SMELT INSIGHT LAYER
    // =========================================================================

    pub fn insight_save(&self, triple: &SmeltTriple, source_hash: &str) -> Result<bool> {
        // Dedup check
        let dedup = self.run_query(&format!(
            "?[id] := *insight{{id, subject, object, source_hash}}, \
               subject = \"{}\", object = \"{}\", source_hash = \"{}\"",
            Self::esc(&triple.subject),
            Self::esc(&triple.object),
            Self::esc(source_hash)
        ))?;
        if !dedup.rows.is_empty() {
            return Ok(false);
        }

        let tier: i64 = if triple.confidence > 0.8 {
            1
        } else if triple.confidence >= 0.5 {
            2
        } else {
            return Ok(false);
        };

        let now = chrono::Utc::now().to_rfc3339();
        let id = format!(
            "insight_{}_{}",
            triple.subject.replace(' ', "_"),
            triple.object.replace(' ', "_")
        )
        .to_lowercase();

        self.run_mutable(&format!(
            "{{?[id, subject, predicate, object, confidence, tier, recall_count, source_hash, created_at] <- \
               [[\"{}\", \"{}\", \"{}\", \"{}\", {}, {}, 0, \"{}\", \"{}\"]] \
             :put insight {{id => subject, predicate, object, confidence, tier, recall_count, source_hash, created_at}}}}",
            Self::esc(&id),
            Self::esc(&triple.subject),
            Self::esc(&triple.predicate),
            Self::esc(&triple.object),
            triple.confidence,
            tier,
            Self::esc(source_hash),
            now
        ))?;

        // Link to code nodes (tier 1 only) — store in separate link table
        if tier == 1 {
            for entity in [&triple.subject, &triple.object] {
                // Only link if code node exists with that name
                let exists = self.run_query(&format!(
                    "?[name] := *code_node{{id, name}}, name = \"{}\"",
                    Self::esc(entity)
                ))?;
                if !exists.rows.is_empty() {
                    let _ = self.run_mutable(&format!(
                        "{{?[insight_id, node_name] <- [[\"{}\", \"{}\"]] :put insight_link {{insight_id, node_name}}}}",
                        Self::esc(&id),
                        Self::esc(entity)
                    ));
                }
            }
        }

        Ok(true)
    }

    pub fn insight_search(&self, query: &str, min_confidence: f64) -> Result<Vec<InsightNode>> {
        let filter = if query.is_empty() {
            format!(
                "?[id, subject, predicate, object, confidence, tier, recall_count, source_hash, created_at] := \
                 *insight{{id, subject, predicate, object, confidence, tier, recall_count, source_hash, created_at}}, \
                 confidence >= {}",
                min_confidence
            )
        } else {
            let q = query.to_lowercase();
            // Cozo doesn't have CONTAINS; fetch all matching confidence, filter in Rust
            let _ = q;
            format!(
                "?[id, subject, predicate, object, confidence, tier, recall_count, source_hash, created_at] := \
                 *insight{{id, subject, predicate, object, confidence, tier, recall_count, source_hash, created_at}}, \
                 confidence >= {}",
                min_confidence
            )
        };
        let result = self.run_query(&filter)?;
        let mut all = Self::parse_insight_rows(result);
        if !query.is_empty() {
            let q = query.to_lowercase();
            all.retain(|i| {
                i.subject.to_lowercase().contains(&q)
                    || i.object.to_lowercase().contains(&q)
                    || i.predicate.to_lowercase().contains(&q)
            });
        }
        Ok(all)
    }

    pub fn insights_for_symbol(&self, symbol_name: &str) -> Result<Vec<InsightNode>> {
        // Get insight ids linked to this symbol
        let links = self.run_query(&format!(
            "?[insight_id] := *insight_link{{insight_id, node_name}}, node_name = \"{}\"",
            Self::esc(symbol_name)
        ))?;
        let ids: Vec<String> = links
            .rows
            .into_iter()
            .filter_map(|row| Self::as_str(row.into_iter().next()?))
            .collect();

        if ids.is_empty() {
            return Ok(vec![]);
        }

        // Fetch the insights
        let all = self.insight_search("", 0.0)?;
        let mut filtered: Vec<InsightNode> =
            all.into_iter().filter(|i| ids.contains(&i.id)).collect();

        // Bump recall_count for each surfaced insight
        for i in &filtered {
            let _ = self.run_mutable(&format!(
                "{{?[id, new_count] := *insight{{id, recall_count}}, id = \"{}\", new_count = recall_count + 1 \
                 :update insight {{id => recall_count: new_count}}}}",
                Self::esc(&i.id)
            ));
        }

        // Set linked_nodes field
        for i in filtered.iter_mut() {
            let ln = self.run_query(&format!(
                "?[node_name] := *insight_link{{insight_id, node_name}}, insight_id = \"{}\"",
                Self::esc(&i.id)
            ))?;
            i.linked_nodes = Self::extract_string_column(ln);
        }

        Ok(filtered)
    }

    pub fn insight_prune(&self, _max_age_days: u32, min_confidence: f64) -> Result<usize> {
        let before = Self::extract_count(self.run_query("?[count(id)] := *insight{id}")?);

        // Delete tier-2 never recalled
        let _ = self.run_mutable(
            "{?[id] := *insight{id, tier, recall_count}, tier >= 2, recall_count = 0 \
             :rm insight {id}}",
        );
        // Delete tier-1 below confidence threshold with no recalls
        let _ = self.run_mutable(&format!(
            "{{?[id] := *insight{{id, tier, recall_count, confidence}}, tier = 1, recall_count = 0, confidence < {} \
             :rm insight {{id}}}}",
            min_confidence
        ));

        let after = Self::extract_count(self.run_query("?[count(id)] := *insight{id}")?);
        Ok(before.saturating_sub(after))
    }

    pub fn insight_stats(&self) -> Result<(usize, usize, usize)> {
        let t1 =
            Self::extract_count(self.run_query("?[count(id)] := *insight{id, tier}, tier = 1")?);
        let t2 =
            Self::extract_count(self.run_query("?[count(id)] := *insight{id, tier}, tier = 2")?);
        let linked = Self::extract_count(
            self.run_query("?[count(insight_id)] := *insight_link{insight_id, node_name}")?,
        );
        Ok((t1, t2, linked))
    }

    // =========================================================================
    // ADVANCED QUERIES
    // =========================================================================

    /// Find all nodes that reference a symbol by name via CALLS/USES_TYPE/REFERENCES edges
    pub fn find_all_references(&self, name: &str) -> Result<Vec<SymbolReference>> {
        let result = self.run_query(&format!(
            "?[caller_name, caller_file, caller_start_line, caller_start_col, \
               caller_end_line, caller_end_col, rel] := \
               *code_node{{id: target_id, name: target_name}}, \
               target_name = \"{}\", \
               *code_edge{{source: caller_id, target: target_id, relation: rel}}, \
               (rel = 'CALLS' or rel = 'USES_TYPE' or rel = 'REFERENCES'), \
               *code_node{{id: caller_id, name: caller_name, file_path: caller_file, \
                          start_line: caller_start_line, start_col: caller_start_col, \
                          end_line: caller_end_line, end_col: caller_end_col}}",
            Self::esc(name)
        ))?;

        let mut refs = Vec::new();
        for row in result.rows {
            let mut it = row.into_iter();
            let name = match Self::as_str(it.next().unwrap_or(DataValue::Null)) {
                Some(s) => s,
                None => continue,
            };
            let file_path = Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
            let start_line =
                Self::as_int(it.next().unwrap_or(DataValue::Null)).unwrap_or(0) as usize;
            let start_col =
                Self::as_int(it.next().unwrap_or(DataValue::Null)).unwrap_or(0) as usize;
            let end_line = Self::as_int(it.next().unwrap_or(DataValue::Null)).unwrap_or(0) as usize;
            let end_col = Self::as_int(it.next().unwrap_or(DataValue::Null)).unwrap_or(0) as usize;
            let ref_type = Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();

            refs.push(SymbolReference {
                name,
                file_path,
                start_line,
                start_col,
                end_line,
                end_col,
                ref_type,
            });
        }
        Ok(refs)
    }

    /// Find all places a type is used via USES_TYPE edges.
    /// `usage_kind` is currently ignored (not stored on cozo edges yet).
    pub fn get_type_usages(
        &self,
        type_name: &str,
        usage_kind: Option<&str>,
    ) -> Result<Vec<TypeUsage>> {
        let result = self.run_query(&format!(
            "?[user_name, user_file, user_start_line, user_kind] := \
               *code_node{{id: type_id, name: target_name}}, \
               target_name = \"{}\", \
               *code_edge{{source: user_id, target: type_id, relation: rel}}, \
               rel = 'USES_TYPE', \
               *code_node{{id: user_id, name: user_name, file_path: user_file, \
                          start_line: user_start_line, node_type: user_kind}}",
            Self::esc(type_name)
        ))?;

        let mut usages = Vec::new();
        for row in result.rows {
            let mut it = row.into_iter();
            let user_name = match Self::as_str(it.next().unwrap_or(DataValue::Null)) {
                Some(s) => s,
                None => continue,
            };
            let file_path = Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
            let start_line =
                Self::as_int(it.next().unwrap_or(DataValue::Null)).unwrap_or(0) as usize;
            let user_kind = Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();

            usages.push(TypeUsage {
                user_name,
                file_path,
                start_line,
                user_kind,
                usage_context: usage_kind.map(String::from),
            });
        }
        Ok(usages)
    }

    /// BFS-based impact analysis: find all nodes that depend on `name` up to `depth` hops
    /// via reverse CALLS/HAS_METHOD edges. Scored by distance + framework role.
    pub fn get_impact_analysis(&self, name: &str, depth: u32) -> Result<ImpactAnalysis> {
        use std::collections::HashSet;

        // Find target node
        let target_result = self.run_query(&format!(
            "?[id, file_path, start_line, node_type, framework_role] := \
               *code_node{{id, name, file_path, start_line, node_type, framework_role}}, \
               name = \"{}\"",
            Self::esc(name)
        ))?;

        let mut analysis = ImpactAnalysis {
            target_name: name.to_string(),
            target_file: String::new(),
            target_line: 0,
            target_kind: String::new(),
            affected: Vec::new(),
            total_score: 0,
        };

        let target_id = if let Some(row) = target_result.rows.into_iter().next() {
            let mut it = row.into_iter();
            let id = Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
            analysis.target_file =
                Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
            analysis.target_line =
                Self::as_int(it.next().unwrap_or(DataValue::Null)).unwrap_or(0) as usize;
            analysis.target_kind =
                Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
            id
        } else {
            return Ok(analysis);
        };

        if target_id.is_empty() {
            return Ok(analysis);
        }

        // BFS outwards from target via reverse CALLS/HAS_METHOD/EXTENDS/IMPLEMENTS.
        //
        // EXTENDS and IMPLEMENTS edges land on SYNTHETIC target ids
        // (`class_<name>` / `interface_<name>` / `trait_<name>`) emitted by
        // the graph builder for cross-file class/trait references. When
        // impact starts from a real class/interface/trait node, we also
        // seed the matching synthetic id so subclass overrides are reached.
        let mut visited: HashSet<String> = HashSet::new();
        let mut frontier: Vec<String> = Vec::new();
        visited.insert(target_id.clone());
        frontier.push(target_id.clone());
        // A symbol can have multiple definitions (e.g. Rust trait-impl methods); seed
        // every same-named node so impact covers all of them, not just the first row.
        if let Ok(all) = self.run_query(&format!(
            "?[id] := *code_node{{id, name}}, name = \"{}\"",
            Self::esc(name)
        )) {
            for row in all.rows {
                if let Some(id) = row.into_iter().next().and_then(Self::as_str)
                    && !id.is_empty()
                    && visited.insert(id.clone())
                {
                    frontier.push(id);
                }
            }
        }
        let lname = name.to_lowercase();
        let synth_ids = match analysis.target_kind.as_str() {
            "CLASS" | "STRUCT" => vec![format!("class_{}", lname)],
            "INTERFACE" => vec![format!("interface_{}", lname)],
            "TRAIT" => vec![format!("trait_{}", lname)],
            // Methods on a parent class flow through HAS_METHOD; impact on a
            // method also needs to reach the class's subclasses indirectly,
            // but that requires a 2-hop (CLASS -> HAS_METHOD -> METHOD reverse,
            // then class -> EXTENDS reverse). The BFS naturally hits this on
            // hop 2 once we add the class as an intermediary.
            _ => Vec::new(),
        };
        for sid in synth_ids {
            if visited.insert(sid.clone()) {
                frontier.push(sid);
            }
        }

        for hop in 1..=depth {
            if frontier.is_empty() {
                break;
            }

            let mut next_frontier: Vec<String> = Vec::new();
            for target in &frontier {
                // Reverse-traverse along four edge types:
                //   CALLS         — callers of the target function/method
                //   HAS_METHOD    — parent class that owns the target method
                //   EXTENDS       — subclasses that inherit from a target class
                //   IMPLEMENTS    — classes that implement a target interface/trait
                // EXTENDS and IMPLEMENTS catch subclass overrides that wouldn't show
                // up via CALLS alone — e.g. renaming `Animal.speak()` impacts every
                // `Dog`/`Puppy` that overrides it, even if nothing calls Animal.speak
                // directly.
                let result = self.run_query(&format!(
                    "?[caller_id, caller_name, caller_file, caller_line, caller_type, caller_role, rel] := \
                       *code_edge{{source: caller_id, target: target_id, relation: rel}}, \
                       target_id = \"{}\", \
                       (rel = 'CALLS' or rel = 'HAS_METHOD' or rel = 'EXTENDS' or rel = 'IMPLEMENTS'), \
                       *code_node{{id: caller_id, name: caller_name, file_path: caller_file, \
                                  start_line: caller_line, node_type: caller_type, \
                                  framework_role: caller_role}}",
                    Self::esc(target)
                ))?;

                for row in result.rows {
                    let mut it = row.into_iter();
                    let caller_id =
                        Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
                    if caller_id.is_empty() || visited.contains(&caller_id) {
                        continue;
                    }
                    visited.insert(caller_id.clone());
                    next_frontier.push(caller_id.clone());

                    let name =
                        Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
                    let file_path =
                        Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
                    let start_line =
                        Self::as_int(it.next().unwrap_or(DataValue::Null)).unwrap_or(0) as usize;
                    let kind =
                        Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
                    let role =
                        Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
                    let via_relation = Self::as_str(it.next().unwrap_or(DataValue::Null))
                        .filter(|s| !s.is_empty());

                    // For class-kind callers, also seed the synthetic id so the
                    // NEXT BFS hop can follow EXTENDS/IMPLEMENTS edges that point
                    // to this class by synthetic name (e.g. Puppy --EXTENDS--> class_dog).
                    let synth_caller = match kind.as_str() {
                        "CLASS" | "STRUCT" => Some(format!("class_{}", name.to_lowercase())),
                        "INTERFACE" => Some(format!("interface_{}", name.to_lowercase())),
                        "TRAIT" => Some(format!("trait_{}", name.to_lowercase())),
                        _ => None,
                    };
                    if let Some(sid) = synth_caller
                        && visited.insert(sid.clone())
                    {
                        next_frontier.push(sid);
                    }

                    // Score: distance + framework role
                    let distance_score = match hop {
                        1 => 40,
                        2 => 25,
                        _ => 15,
                    };
                    let role_score = match role.as_str() {
                        "Controller" | "Route" => 30,
                        "Service" => 25,
                        "Repository" => 20,
                        _ => 10,
                    };
                    let score = distance_score + role_score;

                    let severity = if score >= 80 {
                        "CRITICAL"
                    } else if score >= 60 {
                        "HIGH"
                    } else if score >= 40 {
                        "MEDIUM"
                    } else {
                        "LOW"
                    };

                    analysis.affected.push(AffectedNode {
                        name,
                        file_path,
                        start_line,
                        kind,
                        framework_role: if role.is_empty() { None } else { Some(role) },
                        distance: hop,
                        confidence: impact_confidence(hop, via_relation.as_deref()),
                        impact_score: score,
                        severity: severity.to_string(),
                        via_relation,
                    });
                    analysis.total_score += score;
                }
            }
            frontier = next_frontier;
        }

        // Sort by score descending
        analysis
            .affected
            .sort_by(|a, b| b.impact_score.cmp(&a.impact_score));
        Ok(analysis)
    }

    /// Trace an HTTP route from controller to database via CALLS chain (up to 5 hops)
    pub fn get_route_trace(&self, route: &str, method: Option<&str>) -> Result<RouteTrace> {
        use std::collections::HashSet;

        let mut trace = RouteTrace {
            route: route.to_string(),
            method: method.map(String::from),
            handler: None,
            layers: Vec::new(),
        };

        // Find handler: node whose framework_role contains the route pattern
        // (and optionally the HTTP method). Cozo's stdlib doesn't expose substring
        // matching cleanly, so we fetch all nodes with non-empty framework_role
        // and filter in Rust.
        let all_candidates = self.run_query(
            "?[id, name, file_path, start_line, node_type, framework_role] := \
               *code_node{id, name, file_path, start_line, node_type, framework_role}, \
               framework_role != \"\"",
        )?;

        let mut handler_id = String::new();
        for row in all_candidates.rows {
            let cols: Vec<DataValue> = row;
            if cols.len() < 6 {
                continue;
            }
            let role = Self::as_str(cols[5].clone()).unwrap_or_default();
            if !role.contains(route) {
                continue;
            }
            if let Some(m) = method
                && !role.contains(m)
            {
                continue;
            }
            let id = Self::as_str(cols[0].clone()).unwrap_or_default();
            let name = Self::as_str(cols[1].clone()).unwrap_or_default();
            let file_path = Self::as_str(cols[2].clone()).unwrap_or_default();
            let start_line = Self::as_int(cols[3].clone()).unwrap_or(0) as usize;
            let kind = Self::as_str(cols[4].clone()).unwrap_or_default();
            if !id.is_empty() {
                trace.handler = Some(TraceNode {
                    name,
                    file_path,
                    start_line,
                    kind,
                    layer: "controller".to_string(),
                });
                handler_id = id;
                break;
            }
        }
        if handler_id.is_empty() {
            return Ok(trace);
        }

        if handler_id.is_empty() {
            return Ok(trace);
        }

        // BFS forward via CALLS up to 5 hops
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(handler_id.clone());
        let mut frontier: Vec<String> = vec![handler_id];

        for _hop in 1..=5u32 {
            if frontier.is_empty() {
                break;
            }
            let mut next_frontier: Vec<String> = Vec::new();

            for source in &frontier {
                let result = self.run_query(&format!(
                    "?[called_id, called_name, called_file, called_line, called_type, called_role] := \
                       *code_edge{{source: source_id, target: called_id, relation: rel}}, \
                       source_id = \"{}\", rel = 'CALLS', \
                       *code_node{{id: called_id, name: called_name, file_path: called_file, \
                                  start_line: called_line, node_type: called_type, \
                                  framework_role: called_role}}",
                    Self::esc(source)
                ))?;

                for row in result.rows {
                    let mut it = row.into_iter();
                    let called_id =
                        Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
                    if called_id.is_empty() || visited.contains(&called_id) {
                        continue;
                    }
                    visited.insert(called_id.clone());
                    next_frontier.push(called_id.clone());

                    let name =
                        Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
                    let file_path =
                        Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
                    let start_line =
                        Self::as_int(it.next().unwrap_or(DataValue::Null)).unwrap_or(0) as usize;
                    let kind =
                        Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
                    let role =
                        Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();

                    let layer = Self::classify_layer(&role, &kind);

                    trace.layers.push(TraceNode {
                        name,
                        file_path,
                        start_line,
                        kind,
                        layer,
                    });
                }
            }
            frontier = next_frontier;
        }

        Ok(trace)
    }

    /// Classify a node into an architectural layer based on its framework_role and kind
    fn classify_layer(role: &str, kind: &str) -> String {
        let r = role.to_lowercase();
        let k = kind.to_lowercase();
        if r.contains("controller") || r.contains("route") || r.contains("handler") {
            "controller".to_string()
        } else if r.contains("service") {
            "service".to_string()
        } else if r.contains("repository") || r.contains("dao") || r.contains("model") {
            "data".to_string()
        } else if k.contains("method") || k.contains("function") {
            "logic".to_string()
        } else {
            "other".to_string()
        }
    }

    // =========================================================================
    // PARSING HELPERS
    // =========================================================================

    pub(crate) fn as_str(v: DataValue) -> Option<String> {
        match v {
            DataValue::Str(s) => Some(s.to_string()),
            _ => None,
        }
    }

    pub(crate) fn as_int(v: DataValue) -> Option<i64> {
        // DataValue Debug prints numbers as raw (e.g., "3", "1.5")
        let s = format!("{:?}", v);
        // Try plain integer first
        if let Ok(n) = s.parse::<i64>() {
            return Some(n);
        }
        // Try parsing "3.0" as int
        if let Ok(f) = s.parse::<f64>() {
            return Some(f as i64);
        }
        None
    }

    pub(crate) fn as_float(v: DataValue) -> Option<f64> {
        let s = format!("{:?}", v);
        s.parse::<f64>().ok()
    }

    fn extract_string_column(result: NamedRows) -> Vec<String> {
        result
            .rows
            .into_iter()
            .filter_map(|row| match row.into_iter().next()? {
                DataValue::Str(s) => Some(s.to_string()),
                _ => None,
            })
            .collect()
    }

    fn extract_name_file_line(result: NamedRows) -> Vec<(String, String, i64)> {
        result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let name = Self::as_str(it.next()?)?;
                let file = Self::as_str(it.next()?)?;
                let line = Self::as_int(it.next()?)?;
                Some((name, file, line))
            })
            .collect()
    }

    /// Same as extract_name_file_line, plus a 4th column for the call-site
    /// line on the CALLS edge (0 when the relation has no call site).
    fn extract_name_file_line_callsite(result: NamedRows) -> Vec<(String, String, i64, i64)> {
        result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let name = Self::as_str(it.next()?)?;
                let file = Self::as_str(it.next()?)?;
                let line = Self::as_int(it.next()?)?;
                let call_site = Self::as_int(it.next()?).unwrap_or(0);
                Some((name, file, line, call_site))
            })
            .collect()
    }

    fn extract_count(result: NamedRows) -> usize {
        result
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|v| Self::as_int(v.clone()))
            .map(|n| n as usize)
            .unwrap_or(0)
    }

    fn parse_knowledge_rows(result: NamedRows) -> Vec<KnowledgeNode> {
        result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let subject = Self::as_str(it.next()?)?;
                let note = Self::as_str(it.next()?)?;
                let tags_str = Self::as_str(it.next()?)?;
                let linked_str = Self::as_str(it.next()?)?;
                let created_at = Self::as_str(it.next()?)?;
                let updated_at = Self::as_str(it.next()?)?;

                let tags: Vec<String> = if tags_str.is_empty() {
                    vec![]
                } else {
                    tags_str
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                };
                let linked_nodes: Vec<String> = if linked_str.is_empty() {
                    vec![]
                } else {
                    linked_str
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                };

                Some(KnowledgeNode {
                    subject,
                    note,
                    tags,
                    linked_nodes,
                    created_at,
                    updated_at,
                })
            })
            .collect()
    }

    #[cfg(test)]
    pub fn new_in_memory() -> Result<Self> {
        let db = DbInstance::new("mem", "", Default::default())
            .map_err(|e| anyhow!("Failed to open mem cozo: {}", e))?;
        let store = Self {
            db,
            pending_calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            pending_inheritance: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        store.init_schema()?;
        Ok(store)
    }

    fn parse_insight_rows(result: NamedRows) -> Vec<InsightNode> {
        result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let id = Self::as_str(it.next()?)?;
                let subject = Self::as_str(it.next()?)?;
                let predicate = Self::as_str(it.next()?)?;
                let object = Self::as_str(it.next()?)?;
                let confidence = Self::as_float(it.next()?)?;
                let tier = Self::as_int(it.next()?)? as u8;
                let recall_count = Self::as_int(it.next()?)? as u32;
                let source_hash = Self::as_str(it.next()?)?;
                let created_at = Self::as_str(it.next()?)?;

                Some(InsightNode {
                    id,
                    subject,
                    predicate,
                    object,
                    confidence,
                    tier,
                    recall_count,
                    source_hash,
                    linked_nodes: vec![],
                    created_at,
                })
            })
            .collect()
    }

    // =========================================================================
    // DOC LAYER — external document indexing
    // =========================================================================

    /// Insert (or replace) document metadata and all its chunks.
    /// Any existing chunks for the same `doc_id` are deleted first.
    pub fn doc_insert(
        &self,
        meta: &crate::doc_parser::DocMeta,
        chunks: &[crate::doc_parser::DocChunk],
    ) -> Result<()> {
        // Delete existing chunks for this doc_id
        let _ = self.run_mutable(&format!(
            "{{?[id] := *doc_chunk{{id, doc_id}}, doc_id = \"{}\" :rm doc_chunk {{id}}}}",
            Self::esc(&meta.doc_id)
        ));
        // Delete existing meta
        let _ = self.run_mutable(&format!(
            "{{?[doc_id] := *doc_meta{{doc_id}}, doc_id = \"{}\" :rm doc_meta {{doc_id}}}}",
            Self::esc(&meta.doc_id)
        ));

        // Insert meta
        let now = chrono::Utc::now().to_rfc3339();
        self.run_mutable(&format!(
            "{{?[doc_id, source_file, title, chunk_count, indexed_at] \
               <- [[\"{}\", \"{}\", \"{}\", {}, \"{}\"]] \
               :put doc_meta {{doc_id => source_file, title, chunk_count, indexed_at}}}}",
            Self::text_esc(&meta.doc_id),
            Self::text_esc(&meta.source_file),
            Self::text_esc(&meta.title),
            meta.chunk_count,
            now,
        ))?;

        // Insert chunks one by one; skip any chunk whose text can't be serialised
        let mut inserted = 0usize;
        for chunk in chunks {
            let ok = self.run_mutable(&format!(
                "{{?[id, doc_id, source_file, chunk_index, heading, text, token_count, chunk_type] \
                   <- [[\"{}\", \"{}\", \"{}\", {}, \"{}\", \"{}\", {}, \"{}\"]] \
                   :put doc_chunk {{id => doc_id, source_file, chunk_index, heading, text, token_count, chunk_type}}}}",
                Self::esc(&chunk.id),
                Self::esc(&chunk.doc_id),
                Self::esc(&chunk.source_file),
                chunk.chunk_index,
                Self::text_esc(&chunk.heading),
                Self::text_esc(&chunk.text),
                chunk.token_count,
                Self::esc(&chunk.chunk_type),
            )).is_ok();
            if ok {
                inserted += 1;
            }
        }
        // Update meta with actual inserted count (may differ if some chunks were skipped)
        if inserted != meta.chunk_count {
            let _ = self.run_mutable(&format!(
                "{{?[doc_id, chunk_count] <- [[\"{}\", {}]] \
                  :put doc_meta {{doc_id => chunk_count}}}}",
                Self::text_esc(&meta.doc_id),
                inserted
            ));
        }
        Ok(())
    }

    /// Return `(doc_id, source_file, chunk_count)` for every indexed document.
    pub fn doc_list(&self) -> Result<Vec<(String, String, usize)>> {
        let result = self.run_query(
            "?[doc_id, source_file, chunk_count] := *doc_meta{doc_id, source_file, chunk_count}",
        )?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let doc_id = Self::as_str(it.next()?)?;
                let source_file = Self::as_str(it.next()?)?;
                let chunk_count = Self::as_int(it.next()?)? as usize;
                Some((doc_id, source_file, chunk_count))
            })
            .collect())
    }

    /// Return `(chunk_index, heading)` for all chunks with a non-empty heading,
    /// ordered by chunk_index.
    pub fn doc_toc(&self, doc_id: &str) -> Result<Vec<(usize, String)>> {
        let result = self.run_query(&format!(
            "?[chunk_index, heading] := \
               *doc_chunk{{doc_id, chunk_index, heading}}, \
               doc_id = \"{}\", \
               heading != '' \
             :order chunk_index",
            Self::esc(doc_id)
        ))?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let idx = Self::as_int(it.next()?)? as usize;
                let heading = Self::as_str(it.next()?)?;
                Some((idx, heading))
            })
            .collect())
    }

    /// Fetch chunks whose heading or text contains `section` (case-insensitive substring).
    /// Returns formatted strings ready for display.
    pub fn doc_get(&self, doc_id: &str, section: &str) -> Result<Vec<String>> {
        let result = self.run_query(&format!(
            "?[chunk_index, heading, text] := \
               *doc_chunk{{doc_id, chunk_index, heading, text}}, \
               doc_id = \"{}\" \
             :order chunk_index",
            Self::esc(doc_id)
        ))?;
        let section_lower = section.to_lowercase();
        let mut matches: Vec<(usize, String, String)> = result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let idx = Self::as_int(it.next()?)? as usize;
                let heading = Self::as_str(it.next()?)?;
                let text = Self::as_str(it.next()?)?;
                Some((idx, heading, text))
            })
            .filter(|(_, h, t)| {
                h.to_lowercase().contains(&section_lower)
                    || t.to_lowercase().contains(&section_lower)
            })
            .collect();
        matches.sort_by_key(|(i, _, _)| *i);
        Ok(matches
            .into_iter()
            .map(|(_, h, t)| {
                if h.is_empty() {
                    t
                } else {
                    format!("## {}\n\n{}", h, t)
                }
            })
            .collect())
    }

    /// Full-text search: return `(chunk_index, heading, text)` for chunks that
    /// contain `keyword` in their heading or text (case-insensitive).
    pub fn doc_query(&self, doc_id: &str, keyword: &str) -> Result<Vec<(usize, String, String)>> {
        let result = self.run_query(&format!(
            "?[chunk_index, heading, text] := \
               *doc_chunk{{doc_id, chunk_index, heading, text}}, \
               doc_id = \"{}\" \
             :order chunk_index",
            Self::esc(doc_id)
        ))?;
        let keyword_lower = keyword.to_lowercase();
        let mut hits: Vec<(usize, String, String)> = result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let idx = Self::as_int(it.next()?)? as usize;
                let heading = Self::as_str(it.next()?)?;
                let text = Self::as_str(it.next()?)?;
                Some((idx, heading, text))
            })
            .filter(|(_, h, t)| {
                h.to_lowercase().contains(&keyword_lower)
                    || t.to_lowercase().contains(&keyword_lower)
            })
            .collect();
        hits.sort_by_key(|(i, _, _)| *i);
        Ok(hits)
    }

    /// Export every indexed document with its full chunk bodies, for syncing to
    /// an external consumer (e.g. the team dashboard). Returns
    /// `(doc_id, source_file, title, chunks)` where each chunk is
    /// `(chunk_index, heading, text, token_count, chunk_type)`, ordered by index.
    #[allow(clippy::type_complexity)]
    pub fn doc_export_all(
        &self,
    ) -> Result<
        Vec<(
            String,
            String,
            String,
            Vec<(usize, String, String, usize, String)>,
        )>,
    > {
        let metas = self
            .run_query("?[doc_id, source_file, title] := *doc_meta{doc_id, source_file, title}")?;
        let mut docs = Vec::new();
        for row in metas.rows {
            let mut it = row.into_iter();
            let (doc_id, source_file, title) = match (
                it.next().and_then(Self::as_str),
                it.next().and_then(Self::as_str),
                it.next().and_then(Self::as_str),
            ) {
                (Some(d), Some(s), Some(t)) => (d, s, t),
                _ => continue,
            };
            let chunk_rows = self.run_query(&format!(
                "?[chunk_index, heading, text, token_count, chunk_type] := \
                   *doc_chunk{{doc_id, chunk_index, heading, text, token_count, chunk_type}}, \
                   doc_id = \"{}\" \
                 :order chunk_index",
                Self::esc(&doc_id)
            ))?;
            let chunks = chunk_rows
                .rows
                .into_iter()
                .filter_map(|r| {
                    let mut c = r.into_iter();
                    let idx = Self::as_int(c.next()?)? as usize;
                    let heading = Self::as_str(c.next()?)?;
                    let text = Self::as_str(c.next()?)?;
                    let token_count = Self::as_int(c.next()?)? as usize;
                    let chunk_type = Self::as_str(c.next()?)?;
                    Some((idx, heading, text, token_count, chunk_type))
                })
                .collect();
            docs.push((doc_id, source_file, title, chunks));
        }
        Ok(docs)
    }

    // ────────────────────────────────────────────────────────────
    //  Embeddings — symbol vectors for semantic search
    // ────────────────────────────────────────────────────────────

    /// Query every indexable symbol with enough metadata to build a fingerprint.
    /// Returns (id, name, kind, file, signature).
    pub fn query_symbols_for_embedding(
        &self,
    ) -> Result<Vec<(String, String, String, String, String)>> {
        let result = self.run_query(
            "?[id, name, node_type, file_path, signature] := \
               *code_node{id, name, node_type, file_path, signature}, \
               node_type in [\"FUNCTION\", \"METHOD\", \"CLASS\", \"STRUCT\", \"INTERFACE\", \"ENUM\"]",
        )?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut it = row.into_iter();
                let id = Self::as_str(it.next()?)?;
                let name = Self::as_str(it.next()?)?;
                let kind = Self::as_str(it.next()?)?;
                let file = Self::as_str(it.next()?)?;
                let sig = Self::as_str(it.next()?)?;
                Some((id, name, kind, file, sig))
            })
            .collect())
    }

    /// Get metadata for a specific symbol id — used to decorate search results.
    pub fn get_symbol_meta(
        &self,
        symbol_id: &str,
    ) -> Result<Option<(String, String, String, i64, String)>> {
        let mut params = BTreeMap::new();
        params.insert("sid".to_string(), DataValue::Str(symbol_id.into()));
        let result = self
            .db
            .run_script(
                "?[name, node_type, file_path, start_line, signature] := \
                 *code_node{id: $sid, name, node_type, file_path, start_line, signature}",
                params,
                ScriptMutability::Immutable,
            )
            .map_err(|e| anyhow!("get_symbol_meta: {}", e))?;
        if let Some(row) = result.rows.into_iter().next() {
            let mut it = row.into_iter();
            let name = Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
            let kind = Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
            let file = Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
            let line = Self::as_int(it.next().unwrap_or(DataValue::Null)).unwrap_or(0);
            let sig = Self::as_str(it.next().unwrap_or(DataValue::Null)).unwrap_or_default();
            return Ok(Some((name, kind, file, line, sig)));
        }
        Ok(None)
    }

    /// Insert or update the embedding for a symbol. Vector is stored as raw
    /// little-endian f32 bytes.
    pub fn upsert_embedding(
        &self,
        symbol_id: &str,
        model: &str,
        vector: &[f32],
        hash: &str,
    ) -> Result<()> {
        let bytes: Vec<u8> = vector.iter().flat_map(|f| f.to_le_bytes()).collect();
        let now = chrono::Utc::now().to_rfc3339();
        let mut params = BTreeMap::new();
        params.insert("sid".to_string(), DataValue::Str(symbol_id.into()));
        params.insert("mdl".to_string(), DataValue::Str(model.into()));
        params.insert("dim".to_string(), DataValue::from(vector.len() as i64));
        params.insert("h".to_string(), DataValue::Str(hash.into()));
        params.insert("vec".to_string(), DataValue::Bytes(bytes));
        params.insert("ts".to_string(), DataValue::Str(now.into()));

        self.db
            .run_script(
                "?[symbol_id, model, dim, hash, vector, updated_at] \
                 <- [[$sid, $mdl, $dim, $h, $vec, $ts]] \
                 :put embedding {symbol_id => model, dim, hash, vector, updated_at}",
                params,
                ScriptMutability::Mutable,
            )
            .map_err(|e| anyhow!("upsert_embedding: {}", e))?;
        Ok(())
    }

    /// Get the stored fingerprint hash for a symbol, if any. Used by the
    /// background embed task to skip unchanged symbols.
    pub fn get_embedding_hash(&self, symbol_id: &str, model: &str) -> Result<Option<String>> {
        let mut params = BTreeMap::new();
        params.insert("sid".to_string(), DataValue::Str(symbol_id.into()));
        params.insert("mdl".to_string(), DataValue::Str(model.into()));
        let result = self
            .db
            .run_script(
                "?[hash] := *embedding{symbol_id: $sid, model: $mdl, hash}",
                params,
                ScriptMutability::Immutable,
            )
            .map_err(|e| anyhow!("get_embedding_hash: {}", e))?;

        Ok(result.rows.first().and_then(|row| match &row[0] {
            DataValue::Str(s) => Some(s.to_string()),
            _ => None,
        }))
    }

    /// Load every embedding that matches the given model. Returns
    /// `(symbol_id, vector)` pairs. Used for brute-force cosine search.
    pub fn load_embeddings_for_model(&self, model: &str) -> Result<Vec<(String, Vec<f32>)>> {
        let mut params = BTreeMap::new();
        params.insert("mdl".to_string(), DataValue::Str(model.into()));
        let result = self
            .db
            .run_script(
                "?[symbol_id, vector] := *embedding{symbol_id, model: $mdl, vector}",
                params,
                ScriptMutability::Immutable,
            )
            .map_err(|e| anyhow!("load_embeddings_for_model: {}", e))?;

        let mut out = Vec::with_capacity(result.rows.len());
        for row in result.rows {
            if row.len() < 2 {
                continue;
            }
            let sid = match &row[0] {
                DataValue::Str(s) => s.to_string(),
                _ => continue,
            };
            let vec = match &row[1] {
                DataValue::Bytes(b) => bytes_to_f32(b),
                _ => continue,
            };
            if !vec.is_empty() {
                out.push((sid, vec));
            }
        }
        Ok(out)
    }

    /// Count embeddings stored for a given model. Useful for progress reporting.
    pub fn embedding_count(&self, model: &str) -> Result<usize> {
        let mut params = BTreeMap::new();
        params.insert("mdl".to_string(), DataValue::Str(model.into()));
        let result = self
            .db
            .run_script(
                "?[count(symbol_id)] := *embedding{symbol_id, model: $mdl}",
                params,
                ScriptMutability::Immutable,
            )
            .map_err(|e| anyhow!("embedding_count: {}", e))?;

        Ok(result
            .rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next())
            .and_then(Self::as_int)
            .unwrap_or(0) as usize)
    }

    /// Delete all embeddings (e.g. after a model change). Safe to call when
    /// the relation is empty.
    pub fn wipe_embeddings(&self) -> Result<()> {
        let _ = self.db.run_script(
            "?[symbol_id] := *embedding{symbol_id} :rm embedding {symbol_id}",
            Default::default(),
            ScriptMutability::Mutable,
        );
        Ok(())
    }

    /// Insert or replace the biography for an entity at a given level. The
    /// narrative vector is stored as raw little-endian f32 bytes (same layout
    /// as `embedding.vector`); pass an empty slice when no vector exists yet.
    pub fn upsert_biography(
        &self,
        entity_id: &str,
        level: &str,
        bio_text: &str,
        bio_vector: &[f32],
        bio_hash: &str,
        bio_model: &str,
    ) -> Result<()> {
        let bytes: Vec<u8> = bio_vector.iter().flat_map(|f| f.to_le_bytes()).collect();
        let now = chrono::Utc::now().to_rfc3339();
        let mut params = BTreeMap::new();
        params.insert("eid".to_string(), DataValue::Str(entity_id.into()));
        params.insert("lvl".to_string(), DataValue::Str(level.into()));
        params.insert("txt".to_string(), DataValue::Str(bio_text.into()));
        params.insert("vec".to_string(), DataValue::Bytes(bytes));
        params.insert("h".to_string(), DataValue::Str(bio_hash.into()));
        params.insert("mdl".to_string(), DataValue::Str(bio_model.into()));
        params.insert("ts".to_string(), DataValue::Str(now.into()));

        self.db
            .run_script(
                "?[entity_id, level, bio_text, bio_vector, bio_hash, bio_model, bio_updated_at] \
                 <- [[$eid, $lvl, $txt, $vec, $h, $mdl, $ts]] \
                 :put biography {entity_id, level => \
                 bio_text, bio_vector, bio_hash, bio_model, bio_updated_at}",
                params,
                ScriptMutability::Mutable,
            )
            .map_err(|e| anyhow!("upsert_biography: {}", e))?;
        Ok(())
    }

    /// Fetch the stored biography for an entity at a given level, if any.
    pub fn get_biography(
        &self,
        entity_id: &str,
        level: &str,
    ) -> Result<Option<crate::backend::Biography>> {
        let mut params = BTreeMap::new();
        params.insert("eid".to_string(), DataValue::Str(entity_id.into()));
        params.insert("lvl".to_string(), DataValue::Str(level.into()));
        let result = self
            .db
            .run_script(
                "?[bio_text, bio_vector, bio_hash, bio_model, bio_updated_at] := \
                 *biography{entity_id: $eid, level: $lvl, \
                 bio_text, bio_vector, bio_hash, bio_model, bio_updated_at}",
                params,
                ScriptMutability::Immutable,
            )
            .map_err(|e| anyhow!("get_biography: {}", e))?;

        let Some(row) = result.rows.first() else {
            return Ok(None);
        };
        if row.len() < 5 {
            return Ok(None);
        }
        let as_str = |v: &DataValue| match v {
            DataValue::Str(s) => s.to_string(),
            _ => String::new(),
        };
        let vector = match &row[1] {
            DataValue::Bytes(b) => bytes_to_f32(b),
            _ => Vec::new(),
        };
        Ok(Some(crate::backend::Biography {
            entity_id: entity_id.to_string(),
            level: level.to_string(),
            bio_text: as_str(&row[0]),
            bio_vector: vector,
            bio_hash: as_str(&row[2]),
            bio_model: as_str(&row[3]),
            bio_updated_at: as_str(&row[4]),
        }))
    }

    /// Fetch just the stored `bio_hash` for an entity — the cheap gating
    /// primitive the synthesis pipeline uses to skip entities whose input
    /// facts are unchanged. Mirrors `get_embedding_hash`.
    pub fn get_biography_hash(&self, entity_id: &str, level: &str) -> Result<Option<String>> {
        let mut params = BTreeMap::new();
        params.insert("eid".to_string(), DataValue::Str(entity_id.into()));
        params.insert("lvl".to_string(), DataValue::Str(level.into()));
        let result = self
            .db
            .run_script(
                "?[bio_hash] := *biography{entity_id: $eid, level: $lvl, bio_hash}",
                params,
                ScriptMutability::Immutable,
            )
            .map_err(|e| anyhow!("get_biography_hash: {}", e))?;

        Ok(result.rows.first().and_then(|row| match &row[0] {
            DataValue::Str(s) => Some(s.to_string()),
            _ => None,
        }))
    }
}

fn bytes_to_f32(bytes: &[u8]) -> Vec<f32> {
    let mut out = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeRelation, GraphEdge, GraphNode};

    // Concurrent opens of the same on-disk cozo file must not panic. cozo
    // `.unwrap()`s a SQLITE_BUSY at open into a panic (uncatchable under
    // `panic = "abort"`); the open-serialization flock must make every open
    // succeed rather than one aborting the process.
    /// A lock held at the moment cozo prepares a statement must be waited out,
    /// not turned into a panic.
    #[test]
    fn a_briefly_locked_database_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph.cozo");
        // Set up without `CozoStore`, which would install the timeout early.
        DbInstance::new("sqlite", path.to_str().unwrap(), Default::default()).unwrap();

        let holder = sqlite::Connection::open_thread_safe(&path).unwrap();
        holder.execute("PRAGMA locking_mode=EXCLUSIVE").unwrap();
        holder.execute("BEGIN EXCLUSIVE; COMMIT").unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(holder);
        });

        install_busy_timeout();
        DbInstance::new("sqlite", path.to_str().unwrap(), Default::default())
            .expect("open must wait for the lock");
        release.join().unwrap();
    }

    #[test]
    fn concurrent_opens_do_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph.cozo");
        CozoStore::new(&path).unwrap(); // initialize the schema once
        let path = std::sync::Arc::new(path);
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let p = std::sync::Arc::clone(&path);
                std::thread::spawn(move || {
                    let r = if i % 2 == 0 {
                        CozoStore::new(&p).map(|_| ())
                    } else {
                        CozoStore::new_read_only(&p).map(|_| ())
                    };
                    r.map_err(|e| e.to_string())
                })
            })
            .collect();
        for h in handles {
            h.join()
                .expect("open thread panicked")
                .expect("open failed");
        }
    }

    // Regression for the prod panic:
    //   "start byte index 9771 is not a char boundary; it is inside '─'"
    // The GL_DEBUG_COZO dump sliced `script[s..e]` at raw byte offsets (p±120/60)
    // parsed from Cozo's error text. When a `:put` script embeds multi-byte
    // content (box-drawing chars in doc/memory text), those offsets land mid
    // codepoint and panic. `debug_byte_window` must floor both endpoints.
    #[test]
    fn debug_byte_window_never_lands_mid_codepoint() {
        // ASCII prefix shifts the box-drawing run off multiples of 3 so the
        // ±window offsets fall inside a `─` for many probe points.
        let script = format!("{}{}", "x".repeat(50), "─".repeat(4000));
        let probes = (0..260).chain((9700..9900).step_by(1)).chain([
            script.len(),
            script.len() - 1,
            script.len() + 999,
        ]);
        for p in probes {
            let (s, e) = CozoStore::debug_byte_window(&script, p);
            assert!(
                script.is_char_boundary(s),
                "s={s} not a char boundary (p={p})"
            );
            assert!(
                script.is_char_boundary(e),
                "e={e} not a char boundary (p={p})"
            );
            assert!(s <= e, "s={s} > e={e} (p={p})");
            // The slice the debug branch performs — must not panic.
            let _ = &script[s..e];
        }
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

    fn make_edge(source: &str, target: &str, relation: EdgeRelation) -> GraphEdge {
        GraphEdge {
            source_id: source.to_string(),
            target_id: target.to_string(),
            relation,
            target_name: None,
            call_line: 0,
        }
    }

    #[test]
    fn edge_provenance_stamped_on_insert() {
        let store = CozoStore::new_in_memory().unwrap();
        // Two callers + two callees: one same-file pair, one cross-file pair.
        store
            .bulk_insert_nodes(&[
                make_node("a_caller", "caller_a", "FUNCTION", "src/a.rs"),
                make_node("a_local", "local_callee", "FUNCTION", "src/a.rs"),
                make_node("b_remote", "remote_callee", "FUNCTION", "src/b.rs"),
            ])
            .unwrap();
        store
            .bulk_insert_edges(&[
                make_edge("a_caller", "a_local", EdgeRelation::Calls), // same file
                make_edge("a_caller", "b_remote", EdgeRelation::Calls), // cross file
            ])
            .unwrap();

        let rows = store
            .run_query(
                "?[target, tier, confidence, extractor] := \
                   *code_edge{source, target, relation, tier, confidence, extractor}, \
                   source = 'a_caller'",
            )
            .unwrap();
        let mut seen: std::collections::HashMap<String, (String, f64, String)> =
            std::collections::HashMap::new();
        for row in rows.rows {
            let mut it = row.into_iter();
            let target = CozoStore::as_str(it.next().unwrap()).unwrap();
            let tier = CozoStore::as_str(it.next().unwrap()).unwrap();
            let conf = CozoStore::as_float(it.next().unwrap()).unwrap();
            let extractor = CozoStore::as_str(it.next().unwrap()).unwrap();
            seen.insert(target, (tier, conf, extractor));
        }

        let (tier, conf, extractor) = seen.get("a_local").expect("same-file edge missing");
        assert_eq!(tier, "certain", "same-file CALLS must be certain");
        assert_eq!(*conf, 1.0);
        assert_eq!(extractor, "ast");

        let (tier, conf, extractor) = seen.get("b_remote").expect("cross-file edge missing");
        assert_eq!(tier, "may", "cross-file CALLS must be may");
        assert_eq!(*conf, 0.6);
        assert_eq!(extractor, "cross-file-resolver");
    }

    #[test]
    fn get_callees_with_provenance_surfaces_tier() {
        let store = CozoStore::new_in_memory().unwrap();
        store
            .bulk_insert_nodes(&[
                make_node("a_caller", "caller_a", "FUNCTION", "src/a.rs"),
                make_node("a_local", "local_callee", "FUNCTION", "src/a.rs"),
                make_node("b_remote", "remote_callee", "FUNCTION", "src/b.rs"),
            ])
            .unwrap();
        store
            .bulk_insert_edges(&[
                make_edge("a_caller", "a_local", EdgeRelation::Calls),
                make_edge("a_caller", "b_remote", EdgeRelation::Calls),
            ])
            .unwrap();

        let callees = store.get_callees_with_provenance("caller_a").unwrap();
        let tier_of = |name: &str| {
            callees
                .iter()
                .find(|(n, _, _, _, _)| n == name)
                .map(|(_, _, _, _, t)| t.clone())
        };
        assert_eq!(tier_of("local_callee").as_deref(), Some("certain"));
        assert_eq!(tier_of("remote_callee").as_deref(), Some("may"));
    }

    #[test]
    fn test_text_esc_round_trip_through_cozo() {
        // Probe what string escape sequences cozo-ce actually accepts. If this
        // test fails, the build's cozo grammar is stricter than the grammar
        // file claims, and text_esc needs to handle the diff.
        use cozo_ce::ScriptMutability;
        use std::collections::BTreeMap;
        let store = CozoStore::new_in_memory().unwrap();
        let cases: &[(&str, &str)] = &[
            ("plain", "hello"),
            ("dquote", r#"he"llo"#),
            ("squote", "he'llo"),
            ("backsl", "he\\llo"),
            ("newln", "he\nllo"),
            ("tab", "he\tllo"),
        ];
        // Probe via the same shape the indexer uses: an expression and a list literal.
        // We only care about parser errors; schema mismatches are expected here.
        let is_parser_err = |e: &dyn std::fmt::Display| {
            let s = e.to_string();
            s.contains("query parser") || s.contains("parser has encountered")
        };
        let mut failures = vec![];
        for (label, input) in cases {
            let escaped = CozoStore::text_esc(input);
            let script_a = format!(r#"?[x] := x = "{}""#, escaped);
            let script_b = format!(
                r#"{{?[id, name] <- [["k1", "{}"]] :put cg_meta {{key => str_value}}}}"#,
                escaped
            );
            let ra = store
                .db
                .run_script(&script_a, BTreeMap::new(), ScriptMutability::Immutable);
            let rb = store
                .db
                .run_script(&script_b, BTreeMap::new(), ScriptMutability::Mutable);
            if let Err(e) = ra
                && is_parser_err(&e)
            {
                failures.push(format!("[{}/expr] esc={:?} -> {}", label, escaped, e));
            }
            if let Err(e) = rb
                && is_parser_err(&e)
            {
                failures.push(format!("[{}/list] esc={:?} -> {}", label, escaped, e));
            }
        }
        assert!(failures.is_empty(), "\n{}\n", failures.join("\n"));
    }

    #[test]
    fn test_bulk_insert_and_count() {
        let store = CozoStore::new_in_memory().unwrap();
        let nodes = vec![
            make_node("n1", "foo", "FUNCTION", "src/a.rs"),
            make_node("n2", "bar", "FUNCTION", "src/a.rs"),
            make_node("n3", "baz", "METHOD", "src/b.rs"),
        ];
        store.bulk_insert_nodes(&nodes).unwrap();

        let stats = store.get_stats().unwrap();
        assert_eq!(stats.nodes, 3);
        assert_eq!(stats.edges, 0);
    }

    #[test]
    fn test_callers_callees() {
        let store = CozoStore::new_in_memory().unwrap();
        let nodes = vec![
            make_node("n1", "foo", "FUNCTION", "src/a.rs"),
            make_node("n2", "bar", "FUNCTION", "src/a.rs"),
            make_node("n3", "baz", "FUNCTION", "src/a.rs"),
        ];
        store.bulk_insert_nodes(&nodes).unwrap();

        let edges = vec![
            make_edge("n1", "n2", EdgeRelation::Calls), // foo calls bar
            make_edge("n1", "n3", EdgeRelation::Calls), // foo calls baz
            make_edge("n2", "n3", EdgeRelation::Calls), // bar calls baz
        ];
        store.bulk_insert_edges(&edges).unwrap();

        let callers_of_baz = store.get_callers("baz").unwrap();
        assert_eq!(callers_of_baz.len(), 2, "baz has 2 callers");
        assert!(callers_of_baz.contains(&"foo".to_string()));
        assert!(callers_of_baz.contains(&"bar".to_string()));

        let callees_of_foo = store.get_callees("foo").unwrap();
        assert_eq!(callees_of_foo.len(), 2, "foo calls 2 functions");
    }

    #[test]
    fn test_file_operations() {
        let store = CozoStore::new_in_memory().unwrap();
        let nodes = vec![
            make_node("n1", "foo", "FUNCTION", "src/a.rs"),
            make_node("n2", "bar", "FUNCTION", "src/a.rs"),
        ];
        store.bulk_insert_nodes(&nodes).unwrap();

        assert!(store.file_has_nodes("src/a.rs").unwrap());
        assert!(!store.file_has_nodes("src/nonexistent.rs").unwrap());

        let files = store.get_indexed_files().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0], "src/a.rs");

        let elements = store.get_file_elements("src/a.rs").unwrap();
        assert_eq!(elements.len(), 2);
    }

    #[test]
    fn test_knowledge_crud() {
        let store = CozoStore::new_in_memory().unwrap();

        let count = store
            .knowledge_save(
                "auth flow",
                "JWT validation via authenticate fn",
                &["authenticate".to_string()],
                &["architecture".to_string()],
            )
            .unwrap();
        assert_eq!(count, 1);

        let entry = store.knowledge_read("auth flow").unwrap().unwrap();
        assert_eq!(entry.subject, "auth flow");
        assert!(entry.note.contains("JWT"));
        assert_eq!(entry.tags, vec!["architecture"]);

        let matches = store.knowledge_search("JWT").unwrap();
        assert_eq!(matches.len(), 1);

        let for_symbol = store.knowledge_for_symbol("authenticate").unwrap();
        assert_eq!(for_symbol.len(), 1);

        let deleted = store.knowledge_delete("auth flow").unwrap();
        assert!(deleted);
        let entry2 = store.knowledge_read("auth flow").unwrap();
        assert!(entry2.is_none());
    }

    #[test]
    fn test_insight_save_and_stats() {
        let store = CozoStore::new_in_memory().unwrap();

        // Need a code node to link insights to
        let nodes = vec![make_node("n1", "authenticate", "METHOD", "src/auth.rs")];
        store.bulk_insert_nodes(&nodes).unwrap();

        let triple = SmeltTriple {
            subject: "authenticate".to_string(),
            predicate: "validates".to_string(),
            object: "JWT".to_string(),
            confidence: 0.9,
        };
        let saved = store.insight_save(&triple, "hash123").unwrap();
        assert!(saved);

        // Dedup: same triple, same hash → skipped
        let saved2 = store.insight_save(&triple, "hash123").unwrap();
        assert!(!saved2);

        let (t1, t2, linked) = store.insight_stats().unwrap();
        assert_eq!(t1, 1);
        assert_eq!(t2, 0);
        assert_eq!(linked, 1, "should be linked to 'authenticate'");

        let by_symbol = store.insights_for_symbol("authenticate").unwrap();
        assert_eq!(by_symbol.len(), 1);
    }

    #[test]
    fn test_find_all_references() {
        let store = CozoStore::new_in_memory().unwrap();
        let nodes = vec![
            make_node("n1", "Target", "STRUCT", "src/a.rs"),
            make_node("n2", "caller_a", "FUNCTION", "src/b.rs"),
            make_node("n3", "caller_b", "FUNCTION", "src/c.rs"),
        ];
        store.bulk_insert_nodes(&nodes).unwrap();
        store
            .bulk_insert_edges(&[
                make_edge("n2", "n1", EdgeRelation::UsesType),
                make_edge("n3", "n1", EdgeRelation::Calls),
            ])
            .unwrap();

        let refs = store.find_all_references("Target").unwrap();
        assert_eq!(refs.len(), 2);
        let names: Vec<String> = refs.iter().map(|r| r.name.clone()).collect();
        assert!(names.contains(&"caller_a".to_string()));
        assert!(names.contains(&"caller_b".to_string()));
    }

    #[test]
    fn test_get_type_usages() {
        let store = CozoStore::new_in_memory().unwrap();
        let nodes = vec![
            make_node("t1", "UserDTO", "STRUCT", "src/types.rs"),
            make_node("f1", "handle_user", "FUNCTION", "src/a.rs"),
            make_node("f2", "save_user", "FUNCTION", "src/b.rs"),
        ];
        store.bulk_insert_nodes(&nodes).unwrap();
        store
            .bulk_insert_edges(&[
                make_edge("f1", "t1", EdgeRelation::UsesType),
                make_edge("f2", "t1", EdgeRelation::UsesType),
            ])
            .unwrap();

        let usages = store.get_type_usages("UserDTO", None).unwrap();
        assert_eq!(usages.len(), 2);
        let names: Vec<String> = usages.iter().map(|u| u.user_name.clone()).collect();
        assert!(names.contains(&"handle_user".to_string()));
        assert!(names.contains(&"save_user".to_string()));
    }

    #[test]
    fn test_schema_migration_from_v1_drops_stale_code_data() {
        // Simulate a Phase 2 (v1) database: create code_node with the OLD schema
        // (no framework_role/start_col/end_col), no cg_meta stamp, then reopen
        // and verify migration drops the old data and recreates with v2 schema.
        use cozo_ce::{DbInstance, ScriptMutability};
        use std::collections::BTreeMap;

        let db = DbInstance::new("mem", "", Default::default()).unwrap();
        db.run_script(
            "{:create code_node {
                id: String =>
                name: String,
                node_type: String,
                file_path: String,
                start_line: Int default 0,
                end_line: Int default 0,
                signature: String default '',
                return_type: String default '',
            }}",
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )
        .unwrap();
        db.run_script(
            "{:create code_edge {
                source: String,
                target: String,
                relation: String,
                =>
                target_name: String default '',
            }}",
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )
        .unwrap();
        // Insert some old-schema data
        db.run_script(
            "{?[id, name, node_type, file_path] <- [[\"n1\", \"foo\", \"FUNCTION\", \"src/a.rs\"]] \
             :put code_node {id => name, node_type, file_path}}",
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )
        .unwrap();

        // Now "open" it through CozoStore — init_schema should detect the old data
        // (cg_meta missing, code_node exists) and trigger migration
        let store = CozoStore {
            db,
            pending_calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            pending_inheritance: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        store.init_schema().unwrap();

        // After migration: code_node should exist with the NEW schema, but old data is gone
        let stats = store.get_stats().unwrap();
        assert_eq!(stats.nodes, 0, "old node data should have been dropped");

        // Schema version should be stamped at current version
        let r = store
            .run_query("?[value] := *cg_meta{key, value}, key = 'schema_version'")
            .unwrap();
        let version = r
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|v| CozoStore::as_int(v.clone()))
            .unwrap_or(0);
        assert_eq!(version, SCHEMA_VERSION);

        // New schema should accept framework_role in inserts
        let nodes = vec![make_node("n1", "foo", "FUNCTION", "src/a.rs")];
        store.bulk_insert_nodes(&nodes).unwrap();
        assert_eq!(store.get_stats().unwrap().nodes, 1);
    }

    #[test]
    fn test_read_only_open_does_not_migrate_or_wipe() {
        // Regression for the `gng export` empty-output bug: a read-only open
        // (init_schema_inner(false)) must NOT drop code_node/code_edge or
        // re-stamp the version when the on-disk schema is stale. Otherwise a
        // newer export binary wipes a DB an older daemon owns and emits an
        // empty graph.
        use cozo_ce::{DbInstance, ScriptMutability};
        use std::collections::BTreeMap;

        let db = DbInstance::new("mem", "", Default::default()).unwrap();
        // Old-schema (v1) code_node + a row, plus a STALE version stamp so a
        // writable open would migrate.
        db.run_script(
            "{:create code_node {
                id: String =>
                name: String,
                node_type: String,
                file_path: String,
                start_line: Int default 0,
                end_line: Int default 0,
                signature: String default '',
                return_type: String default '',
            }}",
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )
        .unwrap();
        db.run_script(
            "{?[id, name, node_type, file_path] <- [[\"n1\", \"foo\", \"FUNCTION\", \"src/a.rs\"]] \
             :put code_node {id => name, node_type, file_path}}",
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )
        .unwrap();
        db.run_script(
            "{:create cg_meta { key: String => value: Int default 0, str_value: String default '' }}",
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )
        .unwrap();
        db.run_script(
            "{?[key, value, str_value] <- [['schema_version', 1, '']] \
             :put cg_meta {key => value, str_value}}",
            BTreeMap::new(),
            ScriptMutability::Mutable,
        )
        .unwrap();

        let store = CozoStore {
            db,
            pending_calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            pending_inheritance: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        };

        // Read-only open: data survives, version left untouched.
        store.init_schema_inner(false).unwrap();
        assert_eq!(
            store.get_stats().unwrap().nodes,
            1,
            "read-only open must not drop stale code data"
        );
        let r = store
            .run_query("?[value] := *cg_meta{key, value}, key = 'schema_version'")
            .unwrap();
        let version = r
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|v| CozoStore::as_int(v.clone()))
            .unwrap_or(0);
        assert_eq!(version, 1, "read-only open must not re-stamp the version");

        // A writable open on the same stale DB still migrates (drops) — proves
        // the gate only changed the read-only path, not the daemon's behavior.
        store.init_schema_inner(true).unwrap();
        assert_eq!(
            store.get_stats().unwrap().nodes,
            0,
            "writable open should still migrate + drop stale data"
        );
    }

    #[test]
    fn test_schema_version_stamped_on_fresh_db() {
        let store = CozoStore::new_in_memory().unwrap();
        let r = store
            .run_query("?[value] := *cg_meta{key, value}, key = 'schema_version'")
            .unwrap();
        assert!(
            !r.rows.is_empty(),
            "cg_meta should have a schema_version row"
        );
        let version = r
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|v| CozoStore::as_int(v.clone()))
            .unwrap_or(0);
        assert_eq!(
            version, SCHEMA_VERSION,
            "fresh DB should have current schema version"
        );
    }

    #[test]
    fn test_wipe_code_data_preserves_knowledge() {
        let store = CozoStore::new_in_memory().unwrap();

        // Index some nodes
        store
            .bulk_insert_nodes(&[
                make_node("n1", "foo", "FUNCTION", "src/a.rs"),
                make_node("n2", "bar", "FUNCTION", "src/a.rs"),
            ])
            .unwrap();

        // Save knowledge
        store
            .knowledge_save(
                "note",
                "important info",
                &["foo".to_string()],
                &["test".to_string()],
            )
            .unwrap();

        // Wipe code data
        store.wipe_code_data().unwrap();

        // Nodes gone, knowledge survives
        assert_eq!(store.get_stats().unwrap().nodes, 0);
        assert!(store.knowledge_read("note").unwrap().is_some());
    }

    #[test]
    fn test_impact_analysis_bfs() {
        let store = CozoStore::new_in_memory().unwrap();
        // Graph: leaf <- mid <- root (where <- is "calls")
        // root calls mid, mid calls leaf
        // impact of leaf with depth=2 should include: mid (dist 1), root (dist 2)
        let nodes = vec![
            make_node("root", "root_fn", "FUNCTION", "src/a.rs"),
            make_node("mid", "mid_fn", "FUNCTION", "src/b.rs"),
            make_node("leaf", "leaf_fn", "FUNCTION", "src/c.rs"),
        ];
        store.bulk_insert_nodes(&nodes).unwrap();
        store
            .bulk_insert_edges(&[
                make_edge("root", "mid", EdgeRelation::Calls),
                make_edge("mid", "leaf", EdgeRelation::Calls),
            ])
            .unwrap();

        let analysis = store.get_impact_analysis("leaf_fn", 2).unwrap();
        assert_eq!(analysis.target_name, "leaf_fn");
        assert_eq!(analysis.affected.len(), 2);

        // Verify distances: direct caller (mid) at 1, transitive (root) at 2
        let mid = analysis
            .affected
            .iter()
            .find(|n| n.name == "mid_fn")
            .unwrap();
        assert_eq!(mid.distance, 1);
        let root = analysis
            .affected
            .iter()
            .find(|n| n.name == "root_fn")
            .unwrap();
        assert_eq!(root.distance, 2);

        // Scores: distance 1 = higher than distance 2
        assert!(mid.impact_score > root.impact_score);
    }

    #[test]
    fn test_framework_role_stored_and_queried() {
        // Verify the schema change actually persists framework_role
        let store = CozoStore::new_in_memory().unwrap();
        let mut node = make_node("c1", "UserController", "STRUCT", "src/api.rs");
        node.framework_role = Some("Controller:GET /api/users".to_string());

        store.bulk_insert_nodes(&[node]).unwrap();

        // Query directly to verify the column was populated
        let r = store
            .run_query("?[framework_role] := *code_node{id, framework_role}, id = \"c1\"")
            .unwrap();
        assert!(!r.rows.is_empty());
        let role = r
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|v| CozoStore::as_str(v.clone()))
            .unwrap_or_default();
        assert_eq!(role, "Controller:GET /api/users");
    }

    #[test]
    fn impact_covers_all_same_name_definitions() {
        let store = CozoStore::new_in_memory().unwrap();
        // Two definitions of `foo`; only the SECOND has an incoming call.
        store
            .bulk_insert_nodes(&[
                make_node("foo1", "foo", "METHOD", "src/a.rs"),
                make_node("foo2", "foo", "METHOD", "src/b.rs"),
                make_node("c", "bar", "FUNCTION", "src/c.rs"),
            ])
            .unwrap();
        store
            .bulk_insert_edges(&[make_edge("c", "foo2", EdgeRelation::Calls)])
            .unwrap();
        let impact = store.get_impact_analysis("foo", 2).unwrap();
        assert!(
            impact.affected.iter().any(|a| a.name == "bar"),
            "impact should find `bar` via the second `foo` definition, got {:?}",
            impact
                .affected
                .iter()
                .map(|a| a.name.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_route_trace_finds_handler_and_layers() {
        let store = CozoStore::new_in_memory().unwrap();

        // Build a mini MVC graph:
        //   UserController (Controller:GET /api/users) -CALLS-> UserService -CALLS-> UserRepo
        let mut controller = make_node("c", "UserController", "METHOD", "src/api/users.rs");
        controller.framework_role = Some("Controller:GET /api/users".to_string());

        let mut service = make_node("s", "UserService", "METHOD", "src/services/user.rs");
        service.framework_role = Some("Service".to_string());

        let mut repo = make_node("r", "UserRepo", "METHOD", "src/repos/user.rs");
        repo.framework_role = Some("Repository".to_string());

        store
            .bulk_insert_nodes(&[controller, service, repo])
            .unwrap();
        store
            .bulk_insert_edges(&[
                make_edge("c", "s", EdgeRelation::Calls),
                make_edge("s", "r", EdgeRelation::Calls),
            ])
            .unwrap();

        let trace = store.get_route_trace("/api/users", Some("GET")).unwrap();
        assert!(
            trace.handler.is_some(),
            "should find UserController as handler"
        );
        let handler = trace.handler.as_ref().unwrap();
        assert_eq!(handler.name, "UserController");
        assert_eq!(handler.layer, "controller");

        // Should have traced through service and repo
        assert!(
            trace.layers.len() >= 2,
            "should trace at least 2 layers below handler"
        );
        let service_layer = trace.layers.iter().find(|n| n.name == "UserService");
        assert!(service_layer.is_some(), "should find UserService in trace");
        assert_eq!(service_layer.unwrap().layer, "service");

        let repo_layer = trace.layers.iter().find(|n| n.name == "UserRepo");
        assert!(repo_layer.is_some(), "should find UserRepo in trace");
        assert_eq!(repo_layer.unwrap().layer, "data");
    }

    #[test]
    fn test_smelt_insight_end_to_end() {
        // Regression test for Smelt working on cozo backend
        let store = CozoStore::new_in_memory().unwrap();

        // Create a code node the insight can link to
        store
            .bulk_insert_nodes(&[
                make_node("n1", "authenticate", "METHOD", "src/auth.rs"),
                make_node("n2", "token_verify", "FUNCTION", "src/auth.rs"),
            ])
            .unwrap();

        // Smelt multiple triples
        let triples = vec![
            SmeltTriple {
                subject: "authenticate".to_string(),
                predicate: "calls".to_string(),
                object: "token_verify".to_string(),
                confidence: 0.95,
            },
            SmeltTriple {
                subject: "authenticate".to_string(),
                predicate: "validates".to_string(),
                object: "JWT".to_string(),
                confidence: 0.85,
            },
            SmeltTriple {
                subject: "unclear_thing".to_string(),
                predicate: "does".to_string(),
                object: "something".to_string(),
                confidence: 0.3, // below 0.5 → should NOT save
            },
        ];

        let mut saved_count = 0;
        for t in &triples {
            if store.insight_save(t, "source_hash_abc").unwrap() {
                saved_count += 1;
            }
        }
        assert_eq!(
            saved_count, 2,
            "high-confidence triples saved, low-conf rejected"
        );

        let (t1, t2, linked) = store.insight_stats().unwrap();
        assert_eq!(t1, 2, "both saved insights are tier 1 (conf > 0.8)");
        assert_eq!(t2, 0);
        // At least 1 link (authenticate → existing node), plus token_verify if matched
        assert!(linked >= 1, "at least one insight linked to a code node");

        // Insights should surface when querying for the symbol
        let insights = store.insights_for_symbol("authenticate").unwrap();
        assert_eq!(
            insights.len(),
            2,
            "both insights involving authenticate should surface"
        );

        // Dedup: same triple with same hash should be rejected
        let again = store.insight_save(&triples[0], "source_hash_abc").unwrap();
        assert!(!again, "dedup via source_hash should prevent re-save");
    }

    #[test]
    fn bulk_insert_edges_does_not_persist_call_placeholders() {
        let store = CozoStore::new_in_memory().unwrap();
        store
            .bulk_insert_nodes(&[
                make_node("a", "caller", "FUNCTION", "src/a.rs"),
                make_node("b", "real_callee", "FUNCTION", "src/b.rs"),
            ])
            .unwrap();
        store
            .bulk_insert_edges(&vec![
                make_edge("a", "b", EdgeRelation::Calls),           // real
                make_edge("a", "call_helper", EdgeRelation::Calls), // placeholder
            ])
            .unwrap();
        let targets: Vec<String> = store
            .query_all_edges()
            .unwrap()
            .into_iter()
            .map(|(_, t, _, _)| t)
            .collect();
        assert!(
            targets.contains(&"b".to_string()),
            "real CALLS edge must persist"
        );
        assert!(
            !targets.iter().any(|t| t.starts_with("call_")),
            "placeholder must NOT persist, got {:?}",
            targets
        );
        // ...but it's still queued for cross-file resolution.
        let q = store.get_pending_calls();
        let pending = q.lock().unwrap();
        assert!(
            pending.iter().any(|(c, m, _)| c == "a" && m == "helper"),
            "placeholder must be queued for resolution"
        );
    }

    #[test]
    fn prune_removes_persisted_call_placeholders() {
        let store = CozoStore::new_in_memory().unwrap();
        store
            .bulk_insert_nodes(&[make_node("a", "caller", "FUNCTION", "src/a.rs")])
            .unwrap();
        // Insert a placeholder directly, bypassing bulk_insert_edges' filter,
        // to simulate a graph indexed by an older binary.
        store
            .run_mutable(
                "{?[source, target, relation, target_name, call_line] <- \
                    [['a', 'call_helper', 'CALLS', 'helper', 2]] \
                  :put code_edge {source, target, relation => target_name, call_line}}",
            )
            .unwrap();
        assert!(
            store
                .query_all_edges()
                .unwrap()
                .iter()
                .any(|(_, t, _, _)| t == "call_helper"),
            "placeholder seeded"
        );
        let removed = store.prune_unresolved_call_placeholders();
        assert_eq!(removed, 1, "one placeholder removed");
        assert!(
            !store
                .query_all_edges()
                .unwrap()
                .iter()
                .any(|(_, t, _, _)| t.starts_with("call_")),
            "placeholder pruned"
        );
    }

    #[test]
    fn test_resolve_pending_calls_batched_indexed_lookup() {
        // Regression test for the O(n×m) fix: 500 nodes + 200 pending calls
        // must resolve in one pass without re-querying per pending call.
        let store = CozoStore::new_in_memory().unwrap();

        // Build a graph: 500 nodes spread across 10 files, 200 callers in "main.rs"
        let mut nodes = Vec::with_capacity(500);
        for i in 0..500 {
            let file = format!("src/mod{}.rs", i / 50); // 10 files, 50 nodes each
            nodes.push(make_node(
                &format!("n{}", i),
                &format!("fn_{}", i),
                "FUNCTION",
                &file,
            ));
        }
        // Callers live in main.rs — a file NOT in mod0..mod9, so cross-file
        for i in 0..200 {
            nodes.push(make_node(
                &format!("caller_{}", i),
                &format!("caller_{}", i),
                "FUNCTION",
                "src/main.rs",
            ));
        }
        store.bulk_insert_nodes(&nodes).unwrap();

        // Queue 200 pending calls: caller_0 → fn_0, caller_1 → fn_1, ...
        // fn_0..fn_199 are in mod0..mod3, none in main.rs
        {
            let pending = store.get_pending_calls();
            let mut queue = pending.lock().unwrap();
            for i in 0..200 {
                queue.push((format!("caller_{}", i), format!("fn_{}", i), 0));
            }
        }

        let t0 = std::time::Instant::now();
        let created = store.resolve_pending_calls().unwrap();
        let elapsed = t0.elapsed();

        assert_eq!(created, 200, "all 200 pending calls should resolve");

        // With the indexed lookup this completes in well under 1s on 700 nodes.
        // The naive O(n×m) version would take orders of magnitude longer.
        assert!(
            elapsed.as_secs() < 5,
            "resolution took {:?}, expected < 5s (indexed lookup should be fast)",
            elapsed
        );

        // Spot-check: caller_0 should now have CALLS edges
        let callees = store.get_callees("caller_0").unwrap();
        assert!(
            callees.contains(&"fn_0".to_string()),
            "caller_0 should call fn_0"
        );
    }

    #[test]
    fn test_resolve_pending_calls_queues_and_resolves() {
        let store = CozoStore::new_in_memory().unwrap();

        // Set up caller and callee in different files so the cross-file heuristic fires
        store
            .bulk_insert_nodes(&[
                make_node("caller1", "main_fn", "FUNCTION", "src/main.rs"),
                make_node("callee1", "helper", "FUNCTION", "src/utils.rs"),
            ])
            .unwrap();

        // Queue a pending call: caller → "helper"
        {
            let pending = store.get_pending_calls();
            let mut queue = pending.lock().unwrap();
            queue.push(("caller1".to_string(), "helper".to_string(), 0));
        }

        // Before resolution: no CALLS edges
        let before_count = store.query_all_edges().unwrap().len();
        assert_eq!(before_count, 0);

        let created = store.resolve_pending_calls().unwrap();
        assert!(created >= 1, "should have created at least one CALLS edge");

        // Verify it appears in callees
        let callees = store.get_callees("main_fn").unwrap();
        assert!(callees.contains(&"helper".to_string()));
    }

    #[test]
    fn test_resolve_pending_calls_stays_within_language_family() {
        // A Rust caller invoking `update()` must NOT resolve to a same-named
        // TypeScript function — that fabricates cross-language cycles. With a
        // Rust target also present, it must pick the Rust one.
        let store = CozoStore::new_in_memory().unwrap();
        store
            .bulk_insert_nodes(&[
                make_node("rs_caller", "run", "FUNCTION", "agent/src/server.rs"),
                make_node("ts_update", "update", "FUNCTION", "backend/src/svc.ts"),
                make_node("rs_update", "update", "FUNCTION", "agent/src/state.rs"),
            ])
            .unwrap();
        {
            let pending = store.get_pending_calls();
            let mut queue = pending.lock().unwrap();
            queue.push(("rs_caller".to_string(), "update".to_string(), 0));
        }
        store.resolve_pending_calls().unwrap();

        let edges = store.query_all_edges().unwrap();
        let to_ts = edges
            .iter()
            .any(|(s, t, _, _)| s == "rs_caller" && t == "ts_update");
        let to_rs = edges
            .iter()
            .any(|(s, t, _, _)| s == "rs_caller" && t == "rs_update");
        assert!(
            !to_ts,
            "Rust caller must not resolve to a TypeScript target"
        );
        assert!(to_rs, "Rust caller should resolve to the Rust target");
    }

    #[test]
    fn test_apply_changes_replaces_file() {
        let store = CozoStore::new_in_memory().unwrap();

        // Initial indexing
        let changes1 = GraphChanges {
            file_path: "src/a.rs".to_string(),
            nodes: vec![
                make_node("a1", "old_fn", "FUNCTION", "src/a.rs"),
                make_node("a2", "other", "FUNCTION", "src/a.rs"),
            ],
            edges: vec![],
        };
        store.apply_changes(&changes1).unwrap();
        assert_eq!(store.get_stats().unwrap().nodes, 2);

        // Reindex — old_fn removed, new_fn added
        let changes2 = GraphChanges {
            file_path: "src/a.rs".to_string(),
            nodes: vec![make_node("a3", "new_fn", "FUNCTION", "src/a.rs")],
            edges: vec![],
        };
        store.apply_changes(&changes2).unwrap();

        let elements = store.get_file_elements("src/a.rs").unwrap();
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0], "new_fn");
    }

    #[test]
    fn embedding_roundtrip() {
        let store = CozoStore::new_in_memory().unwrap();
        let vec = vec![0.1f32, 0.2, 0.3, 0.4, 0.5];
        store
            .upsert_embedding("sym1", "test-model", &vec, "hash123")
            .unwrap();

        // Hash lookup
        assert_eq!(
            store.get_embedding_hash("sym1", "test-model").unwrap(),
            Some("hash123".to_string())
        );
        assert_eq!(
            store.get_embedding_hash("missing", "test-model").unwrap(),
            None
        );
        // Model-aware: a different model must NOT see this hash — otherwise a
        // provider switch never re-embeds and search (model-filtered) goes empty.
        assert_eq!(
            store.get_embedding_hash("sym1", "other-model").unwrap(),
            None
        );

        // Load back — vector should be byte-identical
        let all = store.load_embeddings_for_model("test-model").unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0, "sym1");
        assert_eq!(all[0].1, vec);

        // Count
        assert_eq!(store.embedding_count("test-model").unwrap(), 1);
        assert_eq!(store.embedding_count("other-model").unwrap(), 0);

        // Upsert overwrites
        let vec2 = vec![0.9f32, 0.8, 0.7, 0.6, 0.5];
        store
            .upsert_embedding("sym1", "test-model", &vec2, "hash456")
            .unwrap();
        let all = store.load_embeddings_for_model("test-model").unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].1, vec2);
        assert_eq!(
            store.get_embedding_hash("sym1", "test-model").unwrap(),
            Some("hash456".to_string())
        );
    }

    #[test]
    fn embedding_model_isolation() {
        let store = CozoStore::new_in_memory().unwrap();
        store
            .upsert_embedding("s1", "model-a", &[1.0, 2.0], "h1")
            .unwrap();
        store
            .upsert_embedding("s2", "model-b", &[3.0, 4.0], "h2")
            .unwrap();

        let a = store.load_embeddings_for_model("model-a").unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].0, "s1");

        let b = store.load_embeddings_for_model("model-b").unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].0, "s2");
    }

    #[test]
    fn biography_roundtrip() {
        let store = CozoStore::new_in_memory().unwrap();
        let vec = vec![0.1f32, 0.2, 0.3];
        store
            .upsert_biography("fn:foo", "function", "Does foo.", &vec, "bh1", "test-model")
            .unwrap();

        let bio = store.get_biography("fn:foo", "function").unwrap().unwrap();
        assert_eq!(bio.entity_id, "fn:foo");
        assert_eq!(bio.level, "function");
        assert_eq!(bio.bio_text, "Does foo.");
        assert_eq!(bio.bio_vector, vec);
        assert_eq!(bio.bio_hash, "bh1");
        assert_eq!(bio.bio_model, "test-model");
        assert!(!bio.bio_updated_at.is_empty());

        // Hash gating primitive
        assert_eq!(
            store.get_biography_hash("fn:foo", "function").unwrap(),
            Some("bh1".to_string())
        );
        assert_eq!(
            store.get_biography_hash("fn:missing", "function").unwrap(),
            None
        );
        assert!(
            store
                .get_biography("fn:missing", "function")
                .unwrap()
                .is_none()
        );

        // Upsert overwrites; an empty vector round-trips as empty.
        store
            .upsert_biography(
                "fn:foo",
                "function",
                "Does foo better.",
                &[],
                "bh2",
                "test-model",
            )
            .unwrap();
        let bio = store.get_biography("fn:foo", "function").unwrap().unwrap();
        assert_eq!(bio.bio_text, "Does foo better.");
        assert!(bio.bio_vector.is_empty());
        assert_eq!(
            store.get_biography_hash("fn:foo", "function").unwrap(),
            Some("bh2".to_string())
        );
    }

    #[test]
    fn biography_level_isolation() {
        let store = CozoStore::new_in_memory().unwrap();
        // Same entity_id, different level — independent rows.
        store
            .upsert_biography("src/a.rs", "function", "fn-level bio", &[], "h-fn", "m")
            .unwrap();
        store
            .upsert_biography("src/a.rs", "file", "file-level bio", &[], "h-file", "m")
            .unwrap();

        assert_eq!(
            store
                .get_biography("src/a.rs", "function")
                .unwrap()
                .unwrap()
                .bio_text,
            "fn-level bio"
        );
        assert_eq!(
            store
                .get_biography("src/a.rs", "file")
                .unwrap()
                .unwrap()
                .bio_text,
            "file-level bio"
        );
        assert_eq!(
            store.get_biography_hash("src/a.rs", "function").unwrap(),
            Some("h-fn".to_string())
        );
    }

    #[test]
    fn apply_changes_diff_skips_unchanged_nodes() {
        use crate::graph::GraphChanges;
        let store = CozoStore::new_in_memory().unwrap();

        // First index: 3 nodes
        let v1 = GraphChanges {
            file_path: "src/a.rs".to_string(),
            nodes: vec![
                make_node("n1", "alpha", "FUNCTION", "src/a.rs"),
                make_node("n2", "beta", "FUNCTION", "src/a.rs"),
                make_node("n3", "gamma", "FUNCTION", "src/a.rs"),
            ],
            edges: vec![
                make_edge("n1", "n2", EdgeRelation::Calls),
                make_edge("n2", "n3", EdgeRelation::Calls),
            ],
        };
        store.apply_changes_diff(&v1).unwrap();
        assert_eq!(store.get_stats().unwrap().nodes, 3);
        assert_eq!(store.get_stats().unwrap().edges, 2);

        // Second index: n1 unchanged, n2 has a different signature, n3 removed, n4 added.
        let mut n2_changed = make_node("n2", "beta", "FUNCTION", "src/a.rs");
        n2_changed.signature = Some("changed sig".to_string());
        let v2 = GraphChanges {
            file_path: "src/a.rs".to_string(),
            nodes: vec![
                make_node("n1", "alpha", "FUNCTION", "src/a.rs"),
                n2_changed,
                make_node("n4", "delta", "FUNCTION", "src/a.rs"),
            ],
            edges: vec![
                make_edge("n1", "n2", EdgeRelation::Calls),
                make_edge("n2", "n4", EdgeRelation::Calls),
            ],
        };
        store.apply_changes_diff(&v2).unwrap();

        let stats = store.get_stats().unwrap();
        assert_eq!(stats.nodes, 3, "should have n1, n2, n4 — n3 gone");

        // n1's outgoing edge should still be there (n1 unchanged → its edges kept).
        // n2's outgoing edge should now point to n4 (n2 changed → its edges refreshed).
        let edges = store.query_all_edges().unwrap();
        let has_n1_n2 = edges.iter().any(|(s, t, _, _)| s == "n1" && t == "n2");
        let has_n2_n4 = edges.iter().any(|(s, t, _, _)| s == "n2" && t == "n4");
        let has_n2_n3 = edges.iter().any(|(s, t, _, _)| s == "n2" && t == "n3");
        assert!(has_n1_n2, "n1→n2 should survive (n1 unchanged)");
        assert!(has_n2_n4, "n2→n4 should exist (n2 changed, new edge)");
        assert!(!has_n2_n3, "n2→n3 should be gone (n2's edges refreshed)");
    }

    #[test]
    fn apply_changes_diff_refreshes_edges_for_same_fingerprint_node() {
        // Regression: a function whose body changes (a different callee) but
        // whose fingerprint (kind, signature, line span) is identical must
        // still have its call edges refreshed. Previously the diff gated edge
        // refresh on fingerprint changes, leaving stale edges.
        use crate::graph::GraphChanges;
        let store = CozoStore::new_in_memory().unwrap();

        let v1 = GraphChanges {
            file_path: "src/a.rs".to_string(),
            nodes: vec![
                make_node("n1", "alpha", "FUNCTION", "src/a.rs"),
                make_node("n2", "beta", "FUNCTION", "src/a.rs"),
                make_node("n3", "gamma", "FUNCTION", "src/a.rs"),
            ],
            edges: vec![make_edge("n1", "n2", EdgeRelation::Calls)],
        };
        store.apply_changes_diff(&v1).unwrap();

        // Identical nodes (same fingerprints), but n1 now calls n3 instead of n2.
        let v2 = GraphChanges {
            file_path: "src/a.rs".to_string(),
            nodes: vec![
                make_node("n1", "alpha", "FUNCTION", "src/a.rs"),
                make_node("n2", "beta", "FUNCTION", "src/a.rs"),
                make_node("n3", "gamma", "FUNCTION", "src/a.rs"),
            ],
            edges: vec![make_edge("n1", "n3", EdgeRelation::Calls)],
        };
        store.apply_changes_diff(&v2).unwrap();

        let edges = store.query_all_edges().unwrap();
        assert!(
            edges.iter().any(|(s, t, _, _)| s == "n1" && t == "n3"),
            "n1→n3 must exist after body change"
        );
        assert!(
            !edges.iter().any(|(s, t, _, _)| s == "n1" && t == "n2"),
            "stale n1→n2 must be removed even though n1's fingerprint is unchanged"
        );
    }

    // Simulates a watch-mode edit in a realistic project: 100 files × 200
    // functions each (20K nodes / 20K edges total). One edit changes 1 of
    // the 200 functions in one file. Measures the orphan-sweep cost we avoid.
    // Run with: cargo test --release bench_apply_changes_diff_large -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_apply_changes_diff_large() {
        use crate::graph::GraphChanges;
        let store = CozoStore::new_in_memory().unwrap();

        let files = 100;
        let per_file = 200;

        // Seed the project
        for f in 0..files {
            let path = format!("src/file_{}.rs", f);
            let nodes: Vec<GraphNode> = (0..per_file)
                .map(|i| {
                    let mut node = make_node(
                        &format!("f{}_func_{}", f, i),
                        &format!("func_{}", i),
                        "FUNCTION",
                        &path,
                    );
                    node.signature = Some(format!("fn func_{}(x: u32) -> u32", i));
                    node
                })
                .collect();
            let edges: Vec<GraphEdge> = (0..per_file)
                .map(|i| {
                    make_edge(
                        &format!("f{}_func_{}", f, i),
                        &format!("f{}_func_{}", f, (i + 1) % per_file),
                        EdgeRelation::Calls,
                    )
                })
                .collect();
            store
                .apply_changes(&GraphChanges {
                    file_path: path,
                    nodes,
                    edges,
                })
                .unwrap();
        }
        eprintln!(
            "seeded: {} nodes, {} edges",
            store.get_stats().unwrap().nodes,
            store.get_stats().unwrap().edges
        );

        let path = "src/file_0.rs".to_string();
        let make_one_edit = |bump_id: usize| -> GraphChanges {
            let nodes: Vec<GraphNode> = (0..per_file)
                .map(|i| {
                    let mut node = make_node(
                        &format!("f0_func_{}", i),
                        &format!("func_{}", i),
                        "FUNCTION",
                        &path,
                    );
                    node.signature = Some(if i == bump_id {
                        format!("fn func_{}(x: u64) -> u64 // changed", i)
                    } else {
                        format!("fn func_{}(x: u32) -> u32", i)
                    });
                    node
                })
                .collect();
            let edges: Vec<GraphEdge> = (0..per_file)
                .map(|i| {
                    make_edge(
                        &format!("f0_func_{}", i),
                        &format!("f0_func_{}", (i + 1) % per_file),
                        EdgeRelation::Calls,
                    )
                })
                .collect();
            GraphChanges {
                file_path: path.clone(),
                nodes,
                edges,
            }
        };

        let mut full_total = std::time::Duration::ZERO;
        let mut diff_total = std::time::Duration::ZERO;
        let edits: u32 = 5;
        for e in 0..edits {
            let changes = make_one_edit(e as usize);
            let t = std::time::Instant::now();
            store.apply_changes(&changes).unwrap();
            full_total += t.elapsed();

            let t = std::time::Instant::now();
            store.apply_changes_diff(&changes).unwrap();
            diff_total += t.elapsed();
        }
        eprintln!("apply_changes (full): {:?} avg / edit", full_total / edits);
        eprintln!("apply_changes_diff:   {:?} avg / edit", diff_total / edits);
        eprintln!(
            "speedup:              {:.1}x",
            full_total.as_secs_f64() / diff_total.as_secs_f64()
        );
    }

    // Simulates a typical watch-mode edit: file with 1000 symbols, 1 changes.
    // Compares full apply_changes path vs the per-symbol diff path.
    // Run with: cargo test --release bench_apply_changes_diff -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_apply_changes_diff() {
        use crate::graph::GraphChanges;
        let store = CozoStore::new_in_memory().unwrap();

        let n = 1000;
        let make_changes = |bump_id: Option<usize>| -> GraphChanges {
            let nodes: Vec<GraphNode> = (0..n)
                .map(|i| {
                    let mut node = make_node(
                        &format!("file_a_func_{}", i),
                        &format!("func_{}", i),
                        "FUNCTION",
                        "src/a.rs",
                    );
                    node.signature = Some(format!("fn func_{}(x: u32) -> u32", i));
                    if bump_id == Some(i) {
                        node.signature = Some(format!("fn func_{}(x: u64) -> u64 // changed", i));
                    }
                    node
                })
                .collect();
            // Each function calls the next one
            let edges: Vec<GraphEdge> = (0..n)
                .map(|i| {
                    make_edge(
                        &format!("file_a_func_{}", i),
                        &format!("file_a_func_{}", (i + 1) % n),
                        EdgeRelation::Calls,
                    )
                })
                .collect();
            GraphChanges {
                file_path: "src/a.rs".to_string(),
                nodes,
                edges,
            }
        };

        // Initial index
        store.apply_changes(&make_changes(None)).unwrap();

        // Simulate 5 edits, each changing 1 of 1000 nodes
        let mut full_total = std::time::Duration::ZERO;
        let mut diff_total = std::time::Duration::ZERO;
        let edits: u32 = 5;
        for edit in 0..edits {
            let changes = make_changes(Some(edit as usize));

            let t = std::time::Instant::now();
            store.apply_changes(&changes).unwrap();
            full_total += t.elapsed();

            let t = std::time::Instant::now();
            store.apply_changes_diff(&changes).unwrap();
            diff_total += t.elapsed();
        }
        eprintln!("apply_changes (full): {:?} avg / edit", full_total / edits);
        eprintln!("apply_changes_diff:   {:?} avg / edit", diff_total / edits);
        eprintln!(
            "speedup:              {:.1}x",
            full_total.as_secs_f64() / diff_total.as_secs_f64()
        );
    }

    // Run with: cargo test --release bench_bulk_insert_50k -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_bulk_insert_50k() {
        let store = CozoStore::new_in_memory().unwrap();
        let n = 50_000;
        let nodes: Vec<GraphNode> = (0..n)
            .map(|i| GraphNode {
                id: format!("node_{}", i),
                name: format!("function_name_{}", i),
                kind: "FUNCTION".to_string(),
                file_path: format!("src/file_{}.rs", i / 50),
                start_line: i % 1000,
                end_line: i % 1000 + 10,
                start_col: 0,
                end_col: 0,
                signature: Some(format!("pub fn function_name_{}(arg: u32) -> u32", i)),
                return_type: Some("u32".to_string()),
                decorators: vec![],
                framework_role: None,
            })
            .collect();

        let t = std::time::Instant::now();
        store.bulk_insert_nodes(&nodes).unwrap();
        let elapsed = t.elapsed();
        eprintln!(
            "bulk_insert_nodes({}): {:?} ({:.0} rows/sec)",
            n,
            elapsed,
            n as f64 / elapsed.as_secs_f64()
        );

        // Edges too
        let edges: Vec<GraphEdge> = (0..n)
            .map(|i| GraphEdge {
                source_id: format!("node_{}", i),
                target_id: format!("node_{}", (i + 1) % n),
                relation: EdgeRelation::Calls,
                target_name: Some(format!("function_name_{}", (i + 1) % n)),
                call_line: 0,
            })
            .collect();

        let t = std::time::Instant::now();
        store.bulk_insert_edges(&edges).unwrap();
        let elapsed = t.elapsed();
        eprintln!(
            "bulk_insert_edges({}): {:?} ({:.0} rows/sec)",
            n,
            elapsed,
            n as f64 / elapsed.as_secs_f64()
        );
    }

    #[test]
    fn query_symbols_for_embedding_includes_interface_and_enum() {
        use crate::graph::GraphChanges;
        let store = CozoStore::new_in_memory().unwrap();

        let nodes = vec![
            make_node("n1", "MyFunction", "FUNCTION", "src/a.ts"),
            make_node("n2", "MyInterface", "INTERFACE", "src/a.ts"),
            make_node("n3", "MyEnum", "ENUM", "src/a.ts"),
            make_node("n4", "MyClass", "CLASS", "src/a.ts"),
            make_node("n5", "MyModule", "MODULE", "src/a.ts"),
        ];
        store
            .apply_changes(&GraphChanges {
                file_path: "src/a.ts".to_string(),
                nodes,
                edges: vec![],
            })
            .unwrap();

        let symbols = store.query_symbols_for_embedding().unwrap();
        let kinds: Vec<&str> = symbols.iter().map(|(_, _, k, _, _)| k.as_str()).collect();

        assert!(kinds.contains(&"FUNCTION"), "FUNCTION must be indexed");
        assert!(kinds.contains(&"CLASS"), "CLASS must be indexed");
        assert!(kinds.contains(&"INTERFACE"), "INTERFACE must be indexed");
        assert!(kinds.contains(&"ENUM"), "ENUM must be indexed");
        // MODULE is not in the allowlist and must be excluded
        assert!(!kinds.contains(&"MODULE"), "MODULE must not be indexed");
    }

    /// Verifies that AffectedNode.via_relation is populated correctly by the
    /// BFS and that the inheritance-aware filter in tool_impact works as intended.
    ///
    /// Graph (all nodes in "src/animals.rs" — the same file as Animal):
    ///
    ///   caller_in_same_file  --CALLS-->  Animal (CLASS)
    ///   Dog                  --EXTENDS-> class_animal (synthetic)
    ///
    /// After get_impact_analysis("Animal", depth=2):
    ///   - Dog must appear with via_relation = Some("EXTENDS")
    ///   - caller_in_same_file must appear with via_relation = Some("CALLS")
    ///
    /// The handler filter (is_inheritance_edge) must then:
    ///   - keep Dog  (EXTENDS edge -> inheritance impact)
    ///   - drop caller_in_same_file (CALLS edge + same file)
    #[test]
    fn test_via_relation_inheritance_filter() {
        use crate::graph::GraphChanges;

        let store = CozoStore::new_in_memory().unwrap();

        // Animal lives in src/animals.rs
        let mut animal = make_node("animal_id", "Animal", "CLASS", "src/animals.rs");
        animal.start_line = 1;

        // Dog also lives in src/animals.rs — same file as Animal
        let mut dog = make_node("dog_id", "Dog", "CLASS", "src/animals.rs");
        dog.start_line = 20;

        // caller_in_same_file also in src/animals.rs
        let mut caller = make_node(
            "caller_id",
            "caller_in_same_file",
            "FUNCTION",
            "src/animals.rs",
        );
        caller.start_line = 40;

        store
            .apply_changes(&GraphChanges {
                file_path: "src/animals.rs".to_string(),
                nodes: vec![animal, dog, caller],
                edges: vec![
                    make_edge("caller_id", "animal_id", EdgeRelation::Calls),
                    make_edge("dog_id", "animal_id", EdgeRelation::Extends),
                ],
            })
            .unwrap();

        let analysis = store.get_impact_analysis("Animal", 2).unwrap();

        // Dog must be present with via_relation = EXTENDS
        let dog_node = analysis
            .affected
            .iter()
            .find(|n| n.name == "Dog")
            .expect("Dog must appear in affected list");
        assert_eq!(
            dog_node.via_relation.as_deref(),
            Some("EXTENDS"),
            "Dog should be reached via EXTENDS edge"
        );

        // caller_in_same_file must be present with via_relation = CALLS
        let caller_node = analysis
            .affected
            .iter()
            .find(|n| n.name == "caller_in_same_file")
            .expect("caller_in_same_file must appear before filtering");
        assert_eq!(
            caller_node.via_relation.as_deref(),
            Some("CALLS"),
            "caller_in_same_file should be reached via CALLS edge"
        );

        // Simulate the handler filter:
        //   - is_inheritance_edge = via_relation is EXTENDS or IMPLEMENTS
        //   - drop same-file CALLS nodes
        let target_file = analysis.target_file.clone();
        let mut affected = analysis.affected.clone();
        affected.retain(|node| {
            let is_inheritance_edge = match node.via_relation.as_deref() {
                Some(rel) => rel == "EXTENDS" || rel == "IMPLEMENTS",
                None => matches!(
                    node.kind.as_str(),
                    "CLASS" | "STRUCT" | "INTERFACE" | "TRAIT"
                ),
            };
            if !target_file.is_empty() && !is_inheritance_edge {
                let same_file = node.file_path == target_file
                    || node.file_path.ends_with(&target_file)
                    || target_file.ends_with(&node.file_path);
                if same_file {
                    return false;
                }
            }
            true
        });

        assert!(
            affected.iter().any(|n| n.name == "Dog"),
            "Dog (EXTENDS) must survive the same-file filter"
        );
        assert!(
            !affected.iter().any(|n| n.name == "caller_in_same_file"),
            "caller_in_same_file (CALLS, same file) must be dropped by the filter"
        );
    }

    /// Verify that `resolve_pending_inheritance` rewrites synthetic EXTENDS target
    /// ids (`class_animal`) to the real node id of `Animal`, and that both the
    /// synthetic edge and the resolved real edge coexist in the graph.
    ///
    /// Graph setup:
    ///   - `Animal` (CLASS, zoo/animal.py) — the parent
    ///   - `Dog`    (CLASS, zoo/dog.py)    — extends Animal (different file)
    ///
    /// The graph builder emits:
    ///   `Dog --EXTENDS--> class_animal`   (synthetic target)
    ///
    /// After `resolve_pending_inheritance` we expect an additional edge:
    ///   `Dog --EXTENDS--> <real Animal node id>`
    #[test]
    fn test_resolve_pending_inheritance_rewrites_synthetic_extends() {
        let store = CozoStore::new_in_memory().unwrap();

        // Animal lives in zoo/animal.py; Dog lives in zoo/dog.py (different file).
        let animal_id = "zoo_py_class_animal";
        let dog_id = "zoo_py_class_dog";

        store
            .bulk_insert_nodes(&[
                make_node(animal_id, "Animal", "CLASS", "zoo/animal.py"),
                make_node(dog_id, "Dog", "CLASS", "zoo/dog.py"),
            ])
            .unwrap();

        // Insert the synthetic EXTENDS edge exactly as the graph builder would.
        // `target_id` is the synthetic placeholder; `target_name` holds the
        // original unmodified name ("Animal").
        let synthetic_target = "class_animal";
        store
            .bulk_insert_edges(&[GraphEdge {
                source_id: dog_id.to_string(),
                target_id: synthetic_target.to_string(),
                relation: EdgeRelation::Extends,
                target_name: Some("Animal".to_string()),
                call_line: 0,
            }])
            .unwrap();

        // Before resolution: only the synthetic edge exists.
        let before_edges = store.query_all_edges().unwrap();
        let has_synthetic_before = before_edges
            .iter()
            .any(|(s, t, rel, _)| s == dog_id && t == synthetic_target && rel == "EXTENDS");
        assert!(
            has_synthetic_before,
            "synthetic EXTENDS edge must exist before resolution"
        );

        let has_real_before = before_edges
            .iter()
            .any(|(s, t, rel, _)| s == dog_id && t == animal_id && rel == "EXTENDS");
        assert!(
            !has_real_before,
            "real EXTENDS edge must NOT exist before resolution"
        );

        // Run the resolver.
        let created = store.resolve_pending_inheritance().unwrap();
        assert_eq!(
            created, 1,
            "resolver should create exactly one real EXTENDS edge"
        );

        // After resolution: both the synthetic edge and the new real edge must exist.
        let after_edges = store.query_all_edges().unwrap();

        let has_synthetic_after = after_edges
            .iter()
            .any(|(s, t, rel, _)| s == dog_id && t == synthetic_target && rel == "EXTENDS");
        assert!(
            has_synthetic_after,
            "synthetic EXTENDS edge must still exist after resolution (fallback for unresolved refs)"
        );

        let has_real_after = after_edges
            .iter()
            .any(|(s, t, rel, _)| s == dog_id && t == animal_id && rel == "EXTENDS");
        assert!(
            has_real_after,
            "real EXTENDS edge (Dog -> Animal's real node id) must exist after resolution"
        );
    }

    /// Same scenario but for IMPLEMENTS (class implementing an interface in a
    /// different file).  Verifies that `resolve_pending_inheritance` handles
    /// the IMPLEMENTS relation in addition to EXTENDS.
    #[test]
    fn test_resolve_pending_inheritance_rewrites_synthetic_implements() {
        let store = CozoStore::new_in_memory().unwrap();

        let speakable_id = "zoo_py_interface_speakable";
        let dog_id = "zoo_py_class_dog";

        store
            .bulk_insert_nodes(&[
                make_node(speakable_id, "Speakable", "INTERFACE", "zoo/interfaces.py"),
                make_node(dog_id, "Dog", "CLASS", "zoo/dog.py"),
            ])
            .unwrap();

        let synthetic_target = "interface_speakable";
        store
            .bulk_insert_edges(&[GraphEdge {
                source_id: dog_id.to_string(),
                target_id: synthetic_target.to_string(),
                relation: EdgeRelation::Implements,
                target_name: Some("Speakable".to_string()),
                call_line: 0,
            }])
            .unwrap();

        let created = store.resolve_pending_inheritance().unwrap();
        assert_eq!(
            created, 1,
            "resolver should create exactly one real IMPLEMENTS edge"
        );

        let after_edges = store.query_all_edges().unwrap();
        let has_real = after_edges
            .iter()
            .any(|(s, t, rel, _)| s == dog_id && t == speakable_id && rel == "IMPLEMENTS");
        assert!(has_real, "real IMPLEMENTS edge must exist after resolution");

        // Synthetic edge must be preserved.
        let has_synthetic = after_edges
            .iter()
            .any(|(s, t, rel, _)| s == dog_id && t == synthetic_target && rel == "IMPLEMENTS");
        assert!(has_synthetic, "synthetic IMPLEMENTS edge must be preserved");
    }

    // ---------------------------------------------------------------------
    // Graph Memory (v0.1) tests
    // ---------------------------------------------------------------------

    #[test]
    fn test_memory_upsert_and_count() {
        let store = CozoStore::new_in_memory().unwrap();
        store
            .upsert_memory_node("mem-1", "first memory", "demo", "2026-05-19T00:00:00Z")
            .unwrap();
        store
            .upsert_memory_node("mem-2", "second memory", "demo", "2026-05-19T00:00:01Z")
            .unwrap();
        // Upsert is idempotent — same id should not duplicate.
        store
            .upsert_memory_node(
                "mem-1",
                "first memory edited",
                "demo",
                "2026-05-19T00:00:02Z",
            )
            .unwrap();
        assert_eq!(store.count_memory_nodes().unwrap(), 2);
    }

    #[test]
    fn test_memory_about_edge_resolves_by_symbol_name() {
        let store = CozoStore::new_in_memory().unwrap();
        store
            .bulk_insert_nodes(&[make_node(
                "sym-1",
                "LocalMemoryEntry",
                "STRUCT",
                "src/local_memory.rs",
            )])
            .unwrap();
        store
            .upsert_memory_node(
                "mem-1",
                "notes about LocalMemoryEntry",
                "demo",
                "2026-05-19T00:00:00Z",
            )
            .unwrap();

        let resolved = store
            .resolve_symbol_to_id("LocalMemoryEntry")
            .unwrap()
            .expect("symbol must resolve");
        store
            .add_memory_edge("mem-1", &resolved, "ABOUT", "LocalMemoryEntry")
            .unwrap();

        let hits = store.query_memories_about("LocalMemoryEntry").unwrap();
        assert_eq!(
            hits.len(),
            1,
            "exactly one memory should mention LocalMemoryEntry"
        );
        assert_eq!(hits[0].0, "mem-1");
        assert!(hits[0].1.contains("LocalMemoryEntry"));
    }

    #[test]
    fn test_memory_mentions_file_edge() {
        let store = CozoStore::new_in_memory().unwrap();
        store
            .upsert_memory_node(
                "mem-2",
                "see src/local_memory.rs for the JSONL layout",
                "demo",
                "2026-05-19T00:00:00Z",
            )
            .unwrap();
        store
            .add_memory_edge(
                "mem-2",
                "file:src/local_memory.rs",
                "MENTIONS_FILE",
                "src/local_memory.rs",
            )
            .unwrap();

        let hits = store
            .query_memories_mentioning_file("src/local_memory.rs")
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "mem-2");
    }

    #[test]
    fn test_memory_edge_is_idempotent_on_dup_insert() {
        let store = CozoStore::new_in_memory().unwrap();
        store
            .bulk_insert_nodes(&[make_node("sym-1", "Foo", "STRUCT", "src/x.rs")])
            .unwrap();
        store
            .upsert_memory_node("mem-1", "Foo notes", "demo", "2026-05-19T00:00:00Z")
            .unwrap();
        for _ in 0..3 {
            store
                .add_memory_edge("mem-1", "sym-1", "ABOUT", "Foo")
                .unwrap();
        }
        let hits = store.query_memories_about("Foo").unwrap();
        assert_eq!(
            hits.len(),
            1,
            "dedup on (source,target,relation) keeps a single edge"
        );
    }

    #[test]
    fn test_resolve_symbol_skips_ambiguous() {
        let store = CozoStore::new_in_memory().unwrap();
        store
            .bulk_insert_nodes(&[
                make_node("a", "save", "FUNCTION", "src/a.rs"),
                make_node("b", "save", "FUNCTION", "src/b.rs"),
            ])
            .unwrap();
        // Two symbols named "save" → ambiguous, importer skips linking.
        assert_eq!(store.resolve_symbol_to_id("save").unwrap(), None);
    }
}

#[cfg(test)]
mod file_index_tests {
    use super::*;

    #[test]
    fn on_disk_store_is_indexed_too() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CozoStore::new(&tmp.path().join("graph.cozo")).unwrap();
        let rows = store.run_query("::indices code_node").unwrap();
        assert!(
            format!("{:?}", rows.rows).contains("by_file"),
            "{:?}",
            rows.rows
        );
    }

    /// Edge inserts look up the file of each endpoint; that must be a key
    /// lookup, not a scan of every node, or each indexed file reads the graph.
    #[test]
    fn file_of_ids_is_a_key_lookup() {
        let store = CozoStore::new_in_memory().unwrap();
        let script = CozoStore::file_of_ids_script(["a", "b"].into_iter());
        let plan = store
            .run_query(&format!("::explain {{ {script} }}"))
            .unwrap();
        let plan = format!("{:?}", plan.rows);
        assert!(plan.contains("prefix_join"), "full scan: {plan}");
    }

    /// The narrow queries must return what filtering a full load returned, in
    /// the same order: tools take the first match.
    #[test]
    fn narrow_node_queries_match_a_filtered_full_load() {
        let store = CozoStore::new_in_memory().unwrap();
        let node = |id: &str, name: &str, kind: &str, file: &str| GraphNode {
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
        };
        store
            .bulk_insert_nodes(&[
                node("1", "saveOrder", "FUNCTION", "src/a.rs"),
                node("2", "Repo::save", "METHOD", "src/b.rs"),
                node("3", "SAVE", "STRUCT", "lib/c.rs"),
                node("4", "say \"hi\" \\ bye", "FUNCTION", "src/q.rs"),
                node("5", "src/a.rs", "FILE", "src/a.rs"),
            ])
            .unwrap();
        let all = store.query_all_nodes().unwrap();
        let filtered = |keep: &dyn Fn(&str, &str) -> bool| -> Vec<_> {
            all.iter().filter(|n| keep(&n.1, &n.3)).cloned().collect()
        };

        for q in ["save", "Save", "\"hi\" \\", "nope"] {
            assert_eq!(
                store.query_nodes_name_contains(q).unwrap(),
                filtered(&|name, _| name.contains(q)),
                "name {q:?}"
            );
            let lower = q.to_lowercase();
            assert_eq!(
                store.query_nodes_name_contains_ignore_case(q).unwrap(),
                filtered(&|name, _| name.to_lowercase().contains(&lower)),
                "any-case name {q:?}"
            );
        }
        assert_eq!(
            store.query_nodes_path_contains("src/").unwrap(),
            filtered(&|_, file| file.contains("src/"))
        );
        assert_eq!(
            store.query_file_paths(5).unwrap(),
            vec!["src/a.rs".to_string()]
        );
        let counts = store.count_nodes_by_type().unwrap();
        assert_eq!(counts.get("FUNCTION"), Some(&2));
        assert_eq!(counts.get("METHOD"), Some(&1));
        assert_eq!(counts.values().sum::<usize>(), all.len());
    }

    /// Per-file lookups must not scan every node in the graph.
    #[test]
    fn code_node_is_indexed_by_file_path() {
        let store = CozoStore::new_in_memory().unwrap();
        let rows = store.run_query("::indices code_node").unwrap();
        assert!(
            format!("{:?}", rows.rows).contains("by_file"),
            "no by_file index: {:?}",
            rows.rows
        );
    }
}
