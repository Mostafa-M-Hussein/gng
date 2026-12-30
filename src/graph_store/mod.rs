//! `GraphStore` — backend-agnostic interface for the engram store.
//!
//! Two implementations live in this module:
//!
//! - [`jsonl::JsonlStore`] — the default. Wraps the same JSONL primitives
//!   `local_memory` and `memory_server` already use. Vector search via
//!   in-process cosine. No graph operations — `neighbors` / `path` return
//!   empty so JSONL deployments degrade gracefully without erroring.
//!
//! - [`falkor::FalkorStore`] — talks to FalkorDB (Redis-protocol) over
//!   localhost via `redis-rs`. Cypher MERGE for engrams, neurons, synapses;
//!   vector search via FalkorDB's vector index. This is the cortex.
//!
//! Both implement [`GraphStore`], so handlers don't care which is wired
//! at startup — picked via the `--backend` flag on `gng memory-server`.

pub mod falkor;
pub mod jsonl;

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// A saved engram in storage-neutral form. `embedding` may be empty when
/// the client couldn't reach Ollama at save time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EngramRecord {
    pub id: String,
    pub ganglion: String,
    pub text: String,
    pub tags: Vec<String>,
    pub created_at: String,
    #[serde(default)]
    pub embedding: Vec<f32>,
    #[serde(default)]
    pub embedding_model: String,
}

/// A typed link in the knowledge graph. `subject` and `object` are
/// neuron names; `predicate` is the relation (e.g. `validates`, `calls`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Synapse {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub salience: f32,
    /// The engram this synapse was extracted from.
    pub from_engram: String,
}

/// A versioned correction attached to an engram. We never mutate the
/// original — each reinforcement is a new fact with a monotonic `seq`.
/// `action` is one of: "correct" | "supplement" | "replace" | "delete".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Reinforcement {
    pub memory_id: String,
    pub seq: u32,
    pub action: String,
    pub text: String,
    pub at: String,
}

/// A "if your stack is X, consider skill Y" recommendation. Loaded in bulk
/// from a curated seed file or pushed by users from their own playbooks.
/// `weight` is 0.0..=1.0 — higher ranks earlier in recommend results.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillRec {
    pub stack: String,
    pub skill: String,
    pub note: String,
    pub weight: f32,
    pub at: String,
}

/// Storage-neutral interface. All methods take a `scope` (per-user
/// namespace prefix) so a single physical backend can host many tenants.
pub trait GraphStore: Send + Sync {
    /// Upsert by id. Returns true if new, false if already existed.
    fn upsert_engram(&self, scope: &str, engram: &EngramRecord) -> Result<bool>;

    /// Find by id within the scope.
    fn find_engram(&self, scope: &str, id: &str) -> Result<Option<EngramRecord>>;

    /// Paginated list. If `ganglion` is `Some`, restricts to that
    /// ganglion. Returns `(rows, total_for_filter)` so callers can
    /// render pagers.
    fn list_engrams(
        &self,
        scope: &str,
        ganglion: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<EngramRecord>, usize)>;

    /// Delete by id. Returns number actually removed (may be less than
    /// `ids.len()` if some weren't owned by the scope).
    fn delete_engrams(&self, scope: &str, ids: &[String]) -> Result<usize>;

    /// Hybrid search. `query_embedding` is the query vector; backends
    /// rank by cosine and may layer keyword or graph hops on top.
    /// `ganglion` filter is optional.
    fn vector_search(
        &self,
        scope: &str,
        ganglion: Option<&str>,
        query: &str,
        query_embedding: &[f32],
        k: usize,
    ) -> Result<Vec<(EngramRecord, f32)>>;

    /// Insert synapses + ensure the INNERVATES edges from the source
    /// engram to each neuron exist. `engram_id` must already exist in
    /// the store. Returns number of synapses inserted (may dedupe).
    fn upsert_synapses(&self, scope: &str, engram_id: &str, synapses: &[Synapse]) -> Result<usize>;

    /// Walk N hops out from `neuron`. Graph backends return matching
    /// synapses; JSONL returns an empty vec.
    fn neighbors(&self, scope: &str, neuron: &str, depth: u8) -> Result<Vec<Synapse>>;

    /// Shortest synaptic path between two neurons. Graph backends
    /// return the chain; JSONL returns None.
    fn path(&self, scope: &str, from: &str, to: &str) -> Result<Option<Vec<Synapse>>>;

    /// Append a correction. Returns the assigned monotonic seq number.
    /// Never mutates the original engram; the audit trail lives alongside.
    fn reinforce(&self, scope: &str, memory_id: &str, action: &str, text: &str) -> Result<u32>;

    /// All reinforcements attached to an engram, ordered by seq ascending.
    fn list_reinforcements(&self, scope: &str, memory_id: &str) -> Result<Vec<Reinforcement>>;

    /// Bulk-load `(stack, skill)` recommendations. Idempotent: same triple
    /// with a higher weight wins. Returns number of records persisted.
    fn load_skills(&self, scope: &str, recs: &[SkillRec]) -> Result<usize>;

    /// Top-K skills recommended for a stack tag, ranked by weight desc.
    /// Empty when the stack is unknown.
    fn recommend_skills(&self, scope: &str, stack: &str, k: usize) -> Result<Vec<SkillRec>>;

    /// What kind of backend this is. Used in `/scheduler/status` so
    /// clients can confirm the wiring.
    fn kind(&self) -> &'static str;
}
