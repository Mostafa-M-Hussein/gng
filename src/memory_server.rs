//! Self-hosted memory server speaking the MemOS protocol that gng's
//! `code_memory` cloud client already calls. Backed by the same JSONL
//! store the local fallback uses, so one binary handles both client
//! and server.
//!
//! Runs via `gng memory-server`. Default bind `127.0.0.1:8000` matches
//! the gng client's `GL_MEMOS_SELF_HOSTED=true` default of
//! `http://localhost:8000/product`. Optional bearer token via
//! `GL_MEMOS_SERVER_TOKEN` or `--token`.
//!
//! Embedding is best-effort: on save, we ask Ollama (`OLLAMA_URL` /
//! `GL_OLLAMA_EMBED_MODEL`) for a vector; if it fails we still save the
//! text with an empty embedding. On search, if the query embeds and at
//! least one entry has an embedding, we rank by cosine; otherwise we
//! fall back to substring scoring so recall still returns something.

use anyhow::Result;
use axum::{
    Extension, Json, Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;

use crate::embeddings::EmbeddingProvider;
use crate::embeddings::ollama::OllamaProvider;
use crate::local_memory::new_id;

use crate::graph_store::falkor::FalkorStore;
use crate::graph_store::jsonl::JsonlStore;
use crate::graph_store::{EngramRecord, GraphStore, SkillRec, Synapse};
use crate::llm_provider::{self, ChatMessage, LlmConfig};

#[derive(Clone)]
struct AppState {
    /// Optional shared bearer token. When `Some`, every request must match
    /// it exactly — single-tenant mode, all writes land in the same bucket.
    /// When `None`, the server runs in multi-user mode: each request's
    /// Authorization header is hashed and used as the per-user scope, so
    /// every license/account automatically gets its own isolated memory.
    token: Option<Arc<String>>,

    /// Pluggable storage backend. `JsonlStore` is the default (existing
    /// JSONL files); `FalkorStore` switches to Cypher over FalkorDB.
    store: Arc<dyn GraphStore>,
}

/// Header name `axum` parses an `Authorization` value out of.
const AUTH_HEADER: &str = "authorization";

/// Extract the credential string from an Authorization header, stripping
/// the scheme prefix that gng's client (`Token <key>`) or generic clients
/// (`Bearer <key>`) send. Returns `None` if absent.
fn extract_credential(header: Option<&str>) -> Option<&str> {
    let h = header?.trim();
    if h.is_empty() {
        return None;
    }
    Some(
        h.strip_prefix("Bearer ")
            .or_else(|| h.strip_prefix("bearer "))
            .or_else(|| h.strip_prefix("Token "))
            .or_else(|| h.strip_prefix("token "))
            .unwrap_or(h),
    )
}

/// Stable 16-hex-char digest used as the per-user scoping key. SHA256 so
/// the raw license/credential never lands in a filename on disk.
fn scope_hash(credential: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(credential.as_bytes());
    hex::encode(&digest[..8])
}

/// Per-request scope key derived by the auth middleware. Handlers prefer
/// this over whatever `user_id` is in the body so a client can't write
/// into another user's bucket by forging the field.
#[derive(Clone, Debug)]
struct Scope(Option<String>);

/// Pick the storage user_id: middleware-derived scope wins; otherwise
/// fall back to the body's claimed `user_id` (used in single-tenant
/// shared-token deployments and tests).
fn resolve_user_id(scope: &Scope, body_user_id: &str) -> String {
    scope.0.clone().unwrap_or_else(|| {
        if body_user_id.is_empty() {
            "anonymous".to_string()
        } else {
            body_user_id.to_string()
        }
    })
}

// ── Storage scoping ────────────────────────────────────────────────────

#[allow(dead_code)] // Used in tests; available for server-side memory scoping.
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

// ── Embedding (best effort) ────────────────────────────────────────────

fn try_embed(text: &str) -> (Vec<f32>, String) {
    let model =
        std::env::var("GL_OLLAMA_EMBED_MODEL").unwrap_or_else(|_| "nomic-embed-text".to_string());
    let base = std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://localhost:11434".to_string());
    let provider = OllamaProvider::new(base, model.clone());
    match provider.embed(&[text]) {
        Ok(mut vecs) => {
            let v = vecs.pop().unwrap_or_default();
            (v, model)
        }
        Err(_) => (Vec::new(), String::new()),
    }
}

// ── Request / response schemas ─────────────────────────────────────────

#[derive(Deserialize)]
struct AddBody {
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    mem_cube_id: Option<String>,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    messages: Vec<Message>,
    #[serde(default)]
    tags: Vec<String>,
    // ignored fields: session_id, async_mode, allow_knowledgebase_ids,
    // allow_public — accepted for protocol compatibility.
}

#[derive(Deserialize, Serialize)]
struct Message {
    #[serde(default)]
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct SearchBody {
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    mem_cube_id: Option<String>,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    query: String,
    #[serde(default = "default_top_k")]
    top_k: usize,
}

fn default_top_k() -> usize {
    10
}

#[derive(Deserialize)]
struct GetMemoryBody {
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    mem_cube_id: Option<String>,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default = "default_page")]
    page: i64,
    #[serde(default = "default_size")]
    size: i64,
}

fn default_page() -> i64 {
    1
}
fn default_size() -> i64 {
    10
}

#[derive(Deserialize)]
struct DeleteBody {
    #[serde(default)]
    memory_ids: Vec<String>,
    #[serde(default)]
    user_id: String,
    // Accepted for protocol compatibility (client always sends them).
    #[allow(dead_code)]
    #[serde(default)]
    mem_cube_id: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    conversation_id: Option<String>,
}

#[derive(Deserialize)]
struct GetAllBody {
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    mem_cube_id: Option<String>,
    #[serde(default)]
    conversation_id: Option<String>,
}

// gng client sends `mem_cube_id` after adapt_payload, but cloud uses
// `conversation_id`. Accept either so the server works in both modes.
fn cube_id(mem_cube_id: &Option<String>, conversation_id: &Option<String>) -> String {
    mem_cube_id
        .as_ref()
        .or(conversation_id.as_ref())
        .cloned()
        .unwrap_or_else(|| "default".to_string())
}

// ── Handlers ───────────────────────────────────────────────────────────

async fn add_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<AddBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, &body.user_id);
    let ganglion = cube_id(&body.mem_cube_id, &body.conversation_id);
    let text = body
        .messages
        .iter()
        .map(|m| m.content.clone())
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        return error_resp(StatusCode::BAD_REQUEST, "no message content");
    }

    let (embedding, embedding_model) = try_embed(&text);
    let id = new_id();
    let engram = EngramRecord {
        id: id.clone(),
        ganglion,
        text,
        tags: body.tags,
        created_at: chrono::Utc::now().to_rfc3339(),
        embedding,
        embedding_model,
    };
    match state.store.upsert_engram(&user_id, &engram) {
        Ok(_) => Json(json!({"code": 0, "data": {"task_id": id, "memory_id": id}})).into_response(),
        Err(e) => error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("upsert: {e}")),
    }
}

async fn search_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<SearchBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, &body.user_id);
    let ganglion = cube_id(&body.mem_cube_id, &body.conversation_id);
    // Best-effort: embed the query so backends can do real vector recall.
    // Falls back to keyword scoring inside the store when this is empty.
    let (query_emb, _) = try_embed(&body.query);
    let hits = match state.store.vector_search(
        &user_id,
        Some(&ganglion),
        &body.query,
        &query_emb,
        body.top_k.max(1).min(50),
    ) {
        Ok(v) => v,
        Err(e) => return error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("search: {e}")),
    };

    let top: Vec<_> = hits
        .into_iter()
        .map(|(e, s)| engram_detail(&e, s))
        .collect();
    Json(json!({
        "code": 0,
        "data": {
            "memory_detail_list": top,
        }
    }))
    .into_response()
}

async fn get_memory_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<GetMemoryBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, &body.user_id);
    let ganglion = cube_id(&body.mem_cube_id, &body.conversation_id);
    let size = body.size.clamp(1, 50) as usize;
    let page = body.page.max(1) as usize;
    let offset = (page - 1) * size;
    let (rows, total) = match state
        .store
        .list_engrams(&user_id, Some(&ganglion), offset, size)
    {
        Ok(r) => r,
        Err(e) => return error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("list: {e}")),
    };
    let total_i = total as i64;
    let size_i = size as i64;
    let pages = if size_i > 0 {
        (total_i + size_i - 1) / size_i
    } else {
        0
    };
    let memory_detail_list: Vec<_> = rows.iter().map(|e| engram_detail(e, 0.0)).collect();

    Json(json!({
        "code": 0,
        "data": {
            "total": total_i,
            "pages": pages,
            "current": page as i64,
            "memory_detail_list": memory_detail_list,
        }
    }))
    .into_response()
}

async fn delete_memory_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<DeleteBody>,
) -> Response {
    if body.memory_ids.is_empty() {
        return error_resp(StatusCode::BAD_REQUEST, "memory_ids required");
    }
    let user_id = resolve_user_id(&scope, &body.user_id);
    match state.store.delete_engrams(&user_id, &body.memory_ids) {
        Ok(deleted) => Json(json!({"code": 0, "data": {"deleted": deleted}})).into_response(),
        Err(e) => error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("delete: {e}")),
    }
}

// ── Signal batch (the `gng signal` push endpoint) ──────────────────────

#[derive(Deserialize)]
struct SignalBatchBody {
    /// Optional ganglion filter — if set, every engram in `engrams` is
    /// expected to belong to it. We don't enforce; just used for response
    /// echoing.
    #[serde(default)]
    ganglion: Option<String>,
    /// Engrams to upsert (idempotent by id).
    #[serde(default)]
    engrams: Vec<EngramIn>,
    /// Engram ids to delete from the caller's scope. Cross-scope deletes
    /// silently no-op (return deleted=0).
    #[serde(default)]
    deletes: Vec<String>,
}

#[derive(Deserialize)]
struct EngramIn {
    id: String,
    #[serde(default)]
    ganglion: Option<String>,
    text: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    embedding: Vec<f32>,
    #[serde(default)]
    embedding_model: String,
    /// Optional synapses extracted from this engram by `gng smelt` on
    /// the client side. Stored in the graph backend; no-op on JSONL.
    #[serde(default)]
    synapses: Vec<SynapseIn>,
}

#[derive(Deserialize)]
struct SynapseIn {
    subject: String,
    predicate: String,
    object: String,
    #[serde(default = "default_salience")]
    salience: f32,
}

fn default_salience() -> f32 {
    1.0
}

async fn signal_batch_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<SignalBatchBody>,
) -> Response {
    // user_id is fully derived from the request scope. There's no body
    // `user_id` field here — the client has no business naming itself.
    let user_id = resolve_user_id(&scope, "");

    let mut accepted = 0usize;
    let mut deduped = 0usize;
    let mut synapses_inserted = 0usize;
    let mut max_ts = String::new();
    let mut errors: Vec<String> = Vec::new();

    for e in body.engrams {
        let ganglion = e
            .ganglion
            .clone()
            .or_else(|| body.ganglion.clone())
            .unwrap_or_else(|| "default".to_string());

        let created = e
            .created_at
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
        if created.as_str() > max_ts.as_str() {
            max_ts.clone_from(&created);
        }

        let engram = EngramRecord {
            id: e.id.clone(),
            ganglion,
            text: e.text,
            tags: e.tags,
            created_at: created,
            embedding: e.embedding,
            embedding_model: e.embedding_model,
        };
        match state.store.upsert_engram(&user_id, &engram) {
            Ok(true) => accepted += 1,
            Ok(false) => {
                deduped += 1;
                continue;
            }
            Err(err) => {
                errors.push(format!("upsert {}: {err}", engram.id));
                continue;
            }
        }

        // Synapses only ride along for newly-accepted engrams. Re-pushed
        // engrams skip the synapse insert too.
        if !e.synapses.is_empty() {
            let synapses: Vec<Synapse> = e
                .synapses
                .iter()
                .filter(|s| {
                    !s.subject.is_empty() && !s.object.is_empty() && !s.predicate.is_empty()
                })
                .map(|s| Synapse {
                    subject: s.subject.clone(),
                    predicate: s.predicate.clone(),
                    object: s.object.clone(),
                    salience: s.salience.clamp(0.0, 1.0),
                    from_engram: e.id.clone(),
                })
                .collect();
            if !synapses.is_empty() {
                match state.store.upsert_synapses(&user_id, &e.id, &synapses) {
                    Ok(n) => synapses_inserted += n,
                    Err(err) => errors.push(format!("synapses {}: {err}", e.id)),
                }
            }
        }
    }

    let deleted = if body.deletes.is_empty() {
        0
    } else {
        match state.store.delete_engrams(&user_id, &body.deletes) {
            Ok(n) => n,
            Err(err) => {
                errors.push(format!("delete: {err}"));
                0
            }
        }
    };

    let payload = json!({
        "code": if errors.is_empty() { 0 } else { -1 },
        "data": {
            "accepted": accepted,
            "deduped": deduped,
            "deleted": deleted,
            "synapses_inserted": synapses_inserted,
            "new_cursor": max_ts,
            "errors": errors,
        }
    });
    Json(payload).into_response()
}

async fn get_all_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<GetAllBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, &body.user_id);
    let ganglion = cube_id(&body.mem_cube_id, &body.conversation_id);
    let (mut rows, _) = match state.store.list_engrams(&user_id, Some(&ganglion), 0, 500) {
        Ok(r) => r,
        Err(e) => return error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("list: {e}")),
    };
    // /get_all returns conversation order (oldest first). The store gives
    // us newest-first; flip.
    rows.reverse();

    let msgs: Vec<_> = rows
        .iter()
        .map(|e| {
            json!({
                "role": "user",
                "content": e.text,
                "create_time": parse_rfc3339_to_secs(&e.created_at),
                "memory_id": e.id,
            })
        })
        .collect();

    Json(json!({
        "code": 0,
        "data": {
            "message_detail_list": msgs,
        }
    }))
    .into_response()
}

async fn status_handler(State(state): State<AppState>) -> Response {
    Json(json!({
        "code": 0,
        "data": {
            "status": "ok",
            "queue_depth": 0,
            "version": env!("CARGO_PKG_VERSION"),
            "backend": state.store.kind(),
        }
    }))
    .into_response()
}

async fn health_handler() -> &'static str {
    "ok"
}

// ── Reinforce (versioned corrections) ──────────────────────────────────

#[derive(Deserialize)]
struct ReinforceBody {
    memory_id: String,
    /// "correct" | "supplement" | "replace" | "delete"
    #[serde(default = "default_reinforce_action")]
    action: String,
    text: String,
}

fn default_reinforce_action() -> String {
    "correct".to_string()
}

async fn reinforce_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<ReinforceBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, "");
    if body.memory_id.trim().is_empty() {
        return error_resp(StatusCode::BAD_REQUEST, "memory_id required");
    }
    if body.text.trim().is_empty() {
        return error_resp(StatusCode::BAD_REQUEST, "text required");
    }
    match state
        .store
        .reinforce(&user_id, &body.memory_id, &body.action, &body.text)
    {
        Ok(seq) => Json(json!({
            "code": 0,
            "data": {"memory_id": body.memory_id, "seq": seq, "action": body.action}
        }))
        .into_response(),
        Err(e) => {
            let msg = e.to_string();
            let code = if msg.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            error_resp(code, &format!("reinforce: {msg}"))
        }
    }
}

#[derive(Deserialize)]
struct ReinforcementsBody {
    memory_id: String,
}

async fn reinforcements_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<ReinforcementsBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, "");
    match state.store.list_reinforcements(&user_id, &body.memory_id) {
        Ok(items) => {
            let arr: Vec<_> = items
                .iter()
                .map(|r| {
                    json!({
                        "memory_id": r.memory_id,
                        "seq": r.seq,
                        "action": r.action,
                        "text": r.text,
                        "at": r.at,
                    })
                })
                .collect();
            let count = arr.len();
            Json(json!({"code": 0, "data": {"reinforcements": arr, "count": count}}))
                .into_response()
        }
        Err(e) => error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("list: {e}")),
    }
}

// ── Map (ontology) endpoints ───────────────────────────────────────────

#[derive(Deserialize)]
struct NeighborsBody {
    /// The neuron name to walk out from.
    neuron: String,
    /// Hops to walk. Clamped to 1..=5. Default 2.
    #[serde(default = "default_depth")]
    depth: u8,
}

fn default_depth() -> u8 {
    2
}

#[derive(Deserialize)]
struct PathBody {
    from: String,
    to: String,
}

async fn neighbors_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<NeighborsBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, "");
    let depth = body.depth.clamp(1, 5);
    match state.store.neighbors(&user_id, &body.neuron, depth) {
        Ok(synapses) => {
            let arr: Vec<_> = synapses.iter().map(synapse_detail).collect();
            let count = arr.len();
            Json(json!({
                "code": 0,
                "data": {
                    "neuron": body.neuron,
                    "depth": depth,
                    "synapses": arr,
                    "count": count,
                }
            }))
            .into_response()
        }
        Err(e) => error_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("neighbors: {e}"),
        ),
    }
}

async fn path_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<PathBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, "");
    match state.store.path(&user_id, &body.from, &body.to) {
        Ok(Some(synapses)) => {
            let arr: Vec<_> = synapses.iter().map(synapse_detail).collect();
            let hops = arr.len();
            Json(json!({
                "code": 0,
                "data": {
                    "from": body.from,
                    "to": body.to,
                    "path": arr,
                    "hops": hops,
                    "found": true,
                }
            }))
            .into_response()
        }
        Ok(None) => Json(json!({
            "code": 0,
            "data": {
                "from": body.from,
                "to": body.to,
                "path": [],
                "hops": 0,
                "found": false,
            }
        }))
        .into_response(),
        Err(e) => error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("path: {e}")),
    }
}

fn synapse_detail(s: &Synapse) -> Value {
    json!({
        "subject": s.subject,
        "predicate": s.predicate,
        "object": s.object,
        "salience": s.salience,
        "from_engram": s.from_engram,
    })
}

// ── Atlas (document KB) ───────────────────────────────────────────────
//
// Atlas docs are full-text artifacts (runbooks, ADRs, design notes) that
// live alongside engrams but are distinguishable so /search results stay
// focused on conversational memory. Reserved ganglion `__atlas__` is the
// only filter — no schema change. The `__atlas__` tag is added too so
// clients walking the raw engram set can spot atlas docs by tag.

/// Ganglion name reserved for atlas docs. Filtered out of regular search
/// and listed only via /atlas/* endpoints.
const ATLAS_GANGLION: &str = "__atlas__";
const ATLAS_TAG: &str = "__atlas__";

#[derive(Deserialize)]
struct AtlasUploadBody {
    title: String,
    text: String,
    #[serde(default)]
    tags: Vec<String>,
}

async fn atlas_upload_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<AtlasUploadBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, "");
    if body.title.trim().is_empty() {
        return error_resp(StatusCode::BAD_REQUEST, "title required");
    }
    if body.text.trim().is_empty() {
        return error_resp(StatusCode::BAD_REQUEST, "text required");
    }
    let (embedding, embedding_model) = try_embed(&body.text);
    let id = new_id();
    let mut tags = body.tags.clone();
    tags.push(ATLAS_TAG.to_string());
    tags.push(format!("title:{}", body.title));
    let engram = EngramRecord {
        id: id.clone(),
        ganglion: ATLAS_GANGLION.to_string(),
        text: body.text,
        tags,
        created_at: chrono::Utc::now().to_rfc3339(),
        embedding,
        embedding_model,
    };
    match state.store.upsert_engram(&user_id, &engram) {
        Ok(_) => Json(json!({
            "code": 0,
            "data": {"doc_id": id, "title": body.title}
        }))
        .into_response(),
        Err(e) => error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("upsert: {e}")),
    }
}

#[derive(Deserialize)]
struct AtlasListBody {
    #[serde(default = "default_page")]
    page: i64,
    #[serde(default = "default_size")]
    size: i64,
}

async fn atlas_list_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<AtlasListBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, "");
    let size = body.size.clamp(1, 50) as usize;
    let page = body.page.max(1) as usize;
    let offset = (page - 1) * size;
    let (rows, total) = match state
        .store
        .list_engrams(&user_id, Some(ATLAS_GANGLION), offset, size)
    {
        Ok(r) => r,
        Err(e) => return error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("list: {e}")),
    };
    let total_i = total as i64;
    let size_i = size as i64;
    let pages = if size_i > 0 {
        (total_i + size_i - 1) / size_i
    } else {
        0
    };
    let docs: Vec<_> = rows.iter().map(atlas_doc_detail).collect();
    Json(json!({
        "code": 0,
        "data": {
            "total": total_i,
            "pages": pages,
            "current": page as i64,
            "docs": docs,
        }
    }))
    .into_response()
}

#[derive(Deserialize)]
struct AtlasSearchBody {
    query: String,
    #[serde(default = "default_top_k")]
    top_k: usize,
}

async fn atlas_search_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<AtlasSearchBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, "");
    if body.query.trim().is_empty() {
        return error_resp(StatusCode::BAD_REQUEST, "query required");
    }
    let (query_emb, _) = try_embed(&body.query);
    let hits = match state.store.vector_search(
        &user_id,
        Some(ATLAS_GANGLION),
        &body.query,
        &query_emb,
        body.top_k.clamp(1, 50),
    ) {
        Ok(v) => v,
        Err(e) => return error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("search: {e}")),
    };
    let docs: Vec<_> = hits
        .iter()
        .map(|(e, s)| {
            let mut detail = atlas_doc_detail(e);
            if let Some(obj) = detail.as_object_mut() {
                obj.insert("score".to_string(), json!(*s));
            }
            detail
        })
        .collect();
    Json(json!({"code": 0, "data": {"docs": docs}})).into_response()
}

#[derive(Deserialize)]
struct AtlasGetBody {
    doc_id: String,
}

async fn atlas_get_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<AtlasGetBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, "");
    if body.doc_id.trim().is_empty() {
        return error_resp(StatusCode::BAD_REQUEST, "doc_id required");
    }
    match state.store.find_engram(&user_id, &body.doc_id) {
        Ok(Some(e)) if e.ganglion == ATLAS_GANGLION => {
            let mut detail = atlas_doc_detail(&e);
            if let Some(obj) = detail.as_object_mut() {
                obj.insert("text".to_string(), json!(e.text));
            }
            Json(json!({"code": 0, "data": detail})).into_response()
        }
        Ok(_) => error_resp(StatusCode::NOT_FOUND, "doc not found"),
        Err(e) => error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("get: {e}")),
    }
}

fn atlas_doc_detail(e: &EngramRecord) -> Value {
    // Title is the first tag of shape `title:<...>` — the upload handler
    // always adds one, so a missing title means a malformed doc.
    let title = e
        .tags
        .iter()
        .find_map(|t| t.strip_prefix("title:"))
        .unwrap_or("");
    let user_tags: Vec<&String> = e
        .tags
        .iter()
        .filter(|t| !t.starts_with("title:") && t.as_str() != ATLAS_TAG)
        .collect();
    json!({
        "doc_id": e.id,
        "title": title,
        "tags": user_tags,
        "create_time": parse_rfc3339_to_secs(&e.created_at),
        "preview": e.text.chars().take(200).collect::<String>(),
    })
}

// ── Skill KG (stack → recommended skills) ─────────────────────────────

#[derive(Deserialize)]
struct SkillLoadBody {
    recommendations: Vec<SkillRecIn>,
}

#[derive(Deserialize)]
struct SkillRecIn {
    stack: String,
    skill: String,
    #[serde(default)]
    note: String,
    #[serde(default = "default_skill_weight")]
    weight: f32,
}

fn default_skill_weight() -> f32 {
    0.5
}

async fn skills_load_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<SkillLoadBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, "");
    if body.recommendations.is_empty() {
        return error_resp(StatusCode::BAD_REQUEST, "recommendations required");
    }
    let recs: Vec<SkillRec> = body
        .recommendations
        .into_iter()
        .filter(|r| !r.stack.trim().is_empty() && !r.skill.trim().is_empty())
        .map(|r| SkillRec {
            stack: r.stack,
            skill: r.skill,
            note: r.note,
            weight: r.weight,
            at: String::new(),
        })
        .collect();
    if recs.is_empty() {
        return error_resp(StatusCode::BAD_REQUEST, "no valid recommendations");
    }
    match state.store.load_skills(&user_id, &recs) {
        Ok(n) => Json(json!({"code": 0, "data": {"loaded": n}})).into_response(),
        Err(e) => error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("load: {e}")),
    }
}

#[derive(Deserialize)]
struct SkillRecommendBody {
    stack: String,
    #[serde(default = "default_top_k")]
    top_k: usize,
}

async fn skills_recommend_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<SkillRecommendBody>,
) -> Response {
    let user_id = resolve_user_id(&scope, "");
    if body.stack.trim().is_empty() {
        return error_resp(StatusCode::BAD_REQUEST, "stack required");
    }
    match state
        .store
        .recommend_skills(&user_id, &body.stack, body.top_k.clamp(1, 50))
    {
        Ok(recs) => {
            let arr: Vec<_> = recs
                .iter()
                .map(|r| {
                    json!({
                        "stack": r.stack,
                        "skill": r.skill,
                        "note": r.note,
                        "weight": r.weight,
                        "at": r.at,
                    })
                })
                .collect();
            let count = arr.len();
            Json(json!({"code": 0, "data": {"stack": body.stack, "recommendations": arr, "count": count}}))
                .into_response()
        }
        Err(e) => error_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("recommend: {e}"),
        ),
    }
}

// ── Think (retrieval + LLM) ────────────────────────────────────────────

#[derive(Deserialize)]
struct ThinkBody {
    query: String,
    /// Optional ganglion filter for retrieval.
    #[serde(default)]
    ganglion: Option<String>,
    /// Top engrams to retrieve. Clamped to 1..=20. Default 5.
    #[serde(default = "default_think_top_k")]
    top_k: usize,
    /// Synapse hops to walk from identifiers in the query. Clamped to 0..=3.
    /// 0 disables graph traversal. Default 1.
    #[serde(default = "default_think_depth")]
    depth: u8,
    /// Optional override for the system prompt. Most callers leave this off.
    #[serde(default)]
    system: Option<String>,
}

fn default_think_top_k() -> usize {
    5
}
fn default_think_depth() -> u8 {
    1
}

async fn think_handler(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<ThinkBody>,
) -> Response {
    if body.query.trim().is_empty() {
        return error_resp(StatusCode::BAD_REQUEST, "query required");
    }
    let cfg = match LlmConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            return error_resp(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("LLM not configured: {e}"),
            );
        }
    };

    let user_id = resolve_user_id(&scope, "");
    let top_k = body.top_k.clamp(1, 20);
    let depth = body.depth.min(3);

    // Retrieval — same path search_handler takes. Embedding is best-effort.
    let (query_emb, _) = try_embed(&body.query);
    let hits = match state.store.vector_search(
        &user_id,
        body.ganglion.as_deref(),
        &body.query,
        &query_emb,
        top_k,
    ) {
        Ok(v) => v,
        Err(e) => return error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("search: {e}")),
    };

    // Graph hop: pull synapses around any identifier-flavored token in the
    // query. Cheap and side-effect-free — FalkorStore returns real edges;
    // JsonlStore returns an empty vec, so /think still works on both.
    let mut synapses_used: Vec<Synapse> = Vec::new();
    if depth > 0 {
        let mut seen: std::collections::HashSet<(String, String, String)> =
            std::collections::HashSet::new();
        for tok in extract_identifier_tokens(&body.query) {
            match state.store.neighbors(&user_id, &tok, depth) {
                Ok(syns) => {
                    for s in syns {
                        let key = (s.subject.clone(), s.predicate.clone(), s.object.clone());
                        if seen.insert(key) {
                            synapses_used.push(s);
                        }
                    }
                }
                Err(_) => {
                    // Graph backend hiccup is non-fatal — retrieval alone is
                    // already useful. Log via stderr; don't fail the request.
                    eprintln!("think: neighbors({tok}) failed — continuing");
                }
            }
        }
    }

    // Prompt assembly. Citations are inline `[E:<id>]` markers so the model
    // can point at sources without us inventing a new format the LLM has to
    // be taught.
    let system = body.system.unwrap_or_else(|| {
        "You answer using only the provided memory excerpts and synapses. \
         Cite supporting engrams with [E:<id>]. If the excerpts don't answer \
         the question, say so plainly."
            .to_string()
    });

    let mut context = String::new();
    for (e, score) in &hits {
        context.push_str(&format!(
            "[E:{}] (score={:.3}, ganglion={})\n{}\n\n",
            e.id, score, e.ganglion, e.text
        ));
    }
    if !synapses_used.is_empty() {
        context.push_str("Synapses:\n");
        for s in &synapses_used {
            context.push_str(&format!(
                "- {} -[{}]-> {} (from E:{}, salience={:.2})\n",
                s.subject, s.predicate, s.object, s.from_engram, s.salience
            ));
        }
        context.push('\n');
    }
    if context.is_empty() {
        context.push_str("(no engrams retrieved)\n\n");
    }

    let user_msg = format!("{context}Question: {}", body.query);
    let messages = vec![
        ChatMessage {
            role: "system".into(),
            content: system,
        },
        ChatMessage {
            role: "user".into(),
            content: user_msg,
        },
    ];

    // ureq is sync — run on the blocking pool so we don't stall the axum
    // worker. Clone cfg/messages into the closure.
    let result = tokio::task::spawn_blocking(move || llm_provider::chat(&cfg, &messages)).await;

    let chat_resp = match result {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return error_resp(StatusCode::BAD_GATEWAY, &format!("LLM call failed: {e}")),
        Err(e) => return error_resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("LLM task: {e}")),
    };

    let citations: Vec<_> = hits
        .iter()
        .map(|(e, s)| {
            json!({
                "engram_id": e.id,
                "text": e.text,
                "score": s,
                "ganglion": e.ganglion,
            })
        })
        .collect();
    let synapses_json: Vec<_> = synapses_used.iter().map(synapse_detail).collect();

    let usage_json = chat_resp.usage.as_ref().map(|u| {
        json!({
            "prompt_tokens": u.prompt_tokens,
            "completion_tokens": u.completion_tokens,
            "total_tokens": u.total_tokens,
        })
    });

    Json(json!({
        "code": 0,
        "data": {
            "answer": chat_resp.content,
            "model": chat_resp.model,
            "citations": citations,
            "synapses_used": synapses_json,
            "usage": usage_json,
        }
    }))
    .into_response()
}

/// Pull identifier-ish tokens out of a free-text query so we can ask the
/// graph "what do you know about X?". Matches camelCase, snake_case, and
/// dotted/colon-separated names — the same shapes the synapse extractor
/// considers neuron-like. Plain English words are intentionally excluded
/// to keep graph hops focused.
fn extract_identifier_tokens(s: &str) -> Vec<String> {
    use std::collections::HashSet;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    // Same shape used in synapse_extractor — letters/digits/_, plus . : ::
    // separators for dotted module paths.
    let re = regex::Regex::new(r"[A-Za-z_][A-Za-z0-9_]*(?:[.:][A-Za-z_][A-Za-z0-9_]*)*").unwrap();
    for m in re.find_iter(s) {
        let t = m.as_str();
        // Must look like an identifier, not just an English word — at least
        // one uppercase letter after pos 0, or contains _/./: separators.
        let is_identifierish = t.contains('_')
            || t.contains('.')
            || t.contains(':')
            || t.chars()
                .enumerate()
                .any(|(i, c)| i > 0 && c.is_ascii_uppercase());
        if is_identifierish && t.len() >= 3 && seen.insert(t.to_string()) {
            out.push(t.to_string());
        }
    }
    out
}

// ── Helpers ────────────────────────────────────────────────────────────

fn engram_detail(e: &EngramRecord, score: f32) -> Value {
    json!({
        "id": e.id,
        "memory_id": e.id,
        "memory": e.text,
        "content": e.text,
        "tags": e.tags,
        "ganglion": e.ganglion,
        "create_time": parse_rfc3339_to_secs(&e.created_at),
        "score": score,
    })
}

fn parse_rfc3339_to_secs(s: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|d| d.timestamp())
        .unwrap_or(0)
}

fn error_resp(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({"code": -1, "message": msg}))).into_response()
}

// ── Auth middleware ────────────────────────────────────────────────────

async fn auth_middleware(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let auth_value = req
        .headers()
        .get(AUTH_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let credential = extract_credential(auth_value.as_deref());

    let scope = match state.token.as_deref() {
        // Single-tenant: every request must present the exact shared token.
        // All writes land in one bucket; scope falls through to body user_id.
        Some(expected) => {
            if credential != Some(expected) {
                return Err(StatusCode::UNAUTHORIZED);
            }
            Scope(None)
        }
        // Multi-user: whatever credential was presented becomes the bucket
        // key (after hashing). No credential = anonymous + body user_id —
        // useful for loopback testing, harmless on a private bind.
        None => Scope(credential.map(scope_hash)),
    };

    req.extensions_mut().insert(scope);
    Ok(next.run(req).await)
}

// ── Entry point ────────────────────────────────────────────────────────

/// Backend selector parsed from `--backend` on the CLI.
#[derive(Debug, Clone)]
pub enum Backend {
    /// JSONL on disk. Default — no extra services required.
    Jsonl,
    /// FalkorDB via Redis protocol. Format: `falkor:redis://host:port/`
    /// or just `falkor` (defaults to `redis://127.0.0.1:6381/`).
    Falkor(String),
}

impl Backend {
    pub fn parse(spec: &str) -> Result<Self> {
        let s = spec.trim().to_lowercase();
        if s.is_empty() || s == "jsonl" || s == "local" {
            return Ok(Backend::Jsonl);
        }
        if let Some(url) = s.strip_prefix("falkor:") {
            return Ok(Backend::Falkor(url.to_string()));
        }
        if s == "falkor" || s == "cortex" {
            return Ok(Backend::Falkor("redis://127.0.0.1:6381/".to_string()));
        }
        anyhow::bail!(
            "unknown backend '{}'. expected: jsonl | falkor | falkor:<url>",
            spec
        );
    }

    fn build(self) -> Result<Arc<dyn GraphStore>> {
        match self {
            Backend::Jsonl => Ok(Arc::new(JsonlStore::new())),
            Backend::Falkor(url) => Ok(Arc::new(FalkorStore::connect(&url)?)),
        }
    }
}

pub async fn serve(bind: &str, port: u16, token: Option<String>, backend: Backend) -> Result<()> {
    let store = backend.build()?;
    eprintln!("backend: {}", store.kind());
    let state = AppState {
        token: token.map(Arc::new),
        store,
    };

    let app = build_router(state);

    let addr: SocketAddr = format!("{bind}:{port}").parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    eprintln!("gng memory-server listening on http://{addr}/product");
    axum::serve(listener, app).await?;
    Ok(())
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/product/add", post(add_handler))
        .route("/product/search", post(search_handler))
        .route("/product/get_memory", post(get_memory_handler))
        .route("/product/delete_memory", post(delete_memory_handler))
        .route("/product/get_all", post(get_all_handler))
        .route("/product/scheduler/status", post(status_handler))
        .route("/signal/batch", post(signal_batch_handler))
        .route("/map/neighbors", post(neighbors_handler))
        .route("/map/path", post(path_handler))
        .route("/reinforce", post(reinforce_handler))
        .route("/reinforce/list", post(reinforcements_handler))
        .route("/think", post(think_handler))
        .route("/atlas/upload", post(atlas_upload_handler))
        .route("/atlas/list", post(atlas_list_handler))
        .route("/atlas/search", post(atlas_search_handler))
        .route("/atlas/get", post(atlas_get_handler))
        .route("/skills/load", post(skills_load_handler))
        .route("/skills/recommend", post(skills_recommend_handler))
        .route("/health", get(health_handler))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state)
}

// ── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    // Tests share process-global state (env vars, a static store); make_app()/env_lock()
    // return a serialization MutexGuard intentionally held across .await to run tests one
    // at a time. await_holding_lock is the desired behavior here, not a bug.
    #![allow(clippy::await_holding_lock)]
    use super::*;
    use axum::http::{Request as HttpRequest, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    /// Bundles the shared HOME mutex guard together with a HOME-restoring
    /// guard. Field order matters: `_home` drops first (restoring HOME),
    /// then `_lock` drops (releasing the mutex) — so the next test to
    /// acquire the lock always sees a correctly-restored HOME.
    #[allow(dead_code)]
    struct HomeTestGuard(
        crate::local_memory::HomeGuard,
        std::sync::MutexGuard<'static, ()>,
    );

    /// Test rig — returns (guard, app). Hold the guard for the whole test
    /// so concurrent tests in this module AND in other modules can't
    /// clobber the shared HOME env var while we use it.
    fn make_app(token: Option<&str>) -> (HomeTestGuard, Router) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let guard = crate::local_memory::home_lock();
        let home_guard = crate::local_memory::guard_home();
        let tmp = std::env::temp_dir().join(format!(
            "gng_memory_server_test_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = std::fs::create_dir_all(&tmp);
        // SAFETY: HOME mutation is gated by `guard`, which the caller holds
        // for the whole test body.
        unsafe {
            std::env::set_var("HOME", &tmp);
        }

        let state = AppState {
            token: token.map(|s| Arc::new(s.to_string())),
            store: Arc::new(JsonlStore::new()),
        };
        (HomeTestGuard(home_guard, guard), build_router(state))
    }

    async fn post_json(
        app: &Router,
        path: &str,
        body: Value,
        auth: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut req = HttpRequest::builder()
            .uri(path)
            .method("POST")
            .header("content-type", "application/json");
        if let Some(t) = auth {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let req = req.body(axum::body::Body::from(body.to_string())).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, parsed)
    }

    #[tokio::test]
    async fn add_then_get_all_round_trips() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_guard, app) = make_app(None);
        let (status, _) = post_json(
            &app,
            "/product/add",
            json!({
                "user_id": "u1",
                "mem_cube_id": "p1",
                "messages": [{"role": "user", "content": "hello world"}],
                "tags": ["greeting"],
            }),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, resp) = post_json(
            &app,
            "/product/get_all",
            json!({
                "user_id": "u1",
                "mem_cube_id": "p1",
            }),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let msgs = resp.pointer("/data/message_detail_list").unwrap();
        assert_eq!(msgs.as_array().unwrap().len(), 1);
        assert_eq!(msgs[0]["content"], "hello world");
    }

    #[tokio::test]
    async fn search_falls_back_to_keyword_when_no_embed() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_guard, app) = make_app(None);
        for line in [
            "alpha bravo charlie",
            "delta echo foxtrot",
            "alpha hotel india",
        ] {
            let (st, _) = post_json(
                &app,
                "/product/add",
                json!({
                    "user_id": "u2", "mem_cube_id": "p2",
                    "messages": [{"role": "user", "content": line}],
                }),
                None,
            )
            .await;
            assert_eq!(st, StatusCode::OK);
        }
        let (st, resp) = post_json(
            &app,
            "/product/search",
            json!({
                "user_id": "u2", "mem_cube_id": "p2",
                "query": "alpha", "top_k": 5,
            }),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let hits = resp
            .pointer("/data/memory_detail_list")
            .unwrap()
            .as_array()
            .unwrap();
        // Both lines containing "alpha" should outrank the one that doesn't.
        assert!(hits.len() >= 2);
        for h in hits.iter().take(2) {
            assert!(
                h["content"].as_str().unwrap().contains("alpha"),
                "expected alpha in top results, got: {}",
                h["content"]
            );
        }
    }

    #[tokio::test]
    async fn delete_removes_entry() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_guard, app) = make_app(None);
        let (_, resp) = post_json(
            &app,
            "/product/add",
            json!({
                "user_id": "u3", "mem_cube_id": "p3",
                "messages": [{"role": "user", "content": "delete me"}],
            }),
            None,
        )
        .await;
        let id = resp
            .pointer("/data/memory_id")
            .unwrap()
            .as_str()
            .unwrap()
            .to_string();

        let (st, _) = post_json(
            &app,
            "/product/delete_memory",
            json!({
                "memory_ids": [id], "user_id": "u3", "mem_cube_id": "p3",
            }),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (_, resp) = post_json(
            &app,
            "/product/get_all",
            json!({
                "user_id": "u3", "mem_cube_id": "p3",
            }),
            None,
        )
        .await;
        let msgs = resp
            .pointer("/data/message_detail_list")
            .unwrap()
            .as_array()
            .unwrap();
        assert!(
            msgs.is_empty(),
            "expected empty after delete, got {} entries",
            msgs.len()
        );
    }

    #[tokio::test]
    async fn auth_required_when_token_set() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_guard, app) = make_app(Some("secret"));
        // Missing auth: 401
        let (st, _) = post_json(&app, "/product/scheduler/status", json!({}), None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        // Wrong token: 401
        let (st, _) = post_json(&app, "/product/scheduler/status", json!({}), Some("wrong")).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        // Correct token: 200
        let (st, _) = post_json(&app, "/product/scheduler/status", json!({}), Some("secret")).await;
        assert_eq!(st, StatusCode::OK);
    }

    #[tokio::test]
    async fn auth_accepts_token_scheme() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_guard, app) = make_app(Some("secret"));
        // gng client uses `Authorization: Token <key>`; accept it too.
        let req = HttpRequest::builder()
            .uri("/product/scheduler/status")
            .method("POST")
            .header("content-type", "application/json")
            .header("authorization", "Token secret")
            .body(axum::body::Body::from("{}"))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn keyword_score_promoted_to_textscore() {
        // Cross-check: the scorer now lives in crate::textscore; this call
        // site keeps working unchanged after the promotion.
        assert!(crate::textscore::keyword_score("alpha bravo", "alpha") > 0.0);
        assert!((crate::textscore::keyword_score("alpha bravo", "alpha bravo") - 1.0).abs() < 1e-6);
        assert_eq!(crate::textscore::keyword_score("", ""), 0.0);
    }

    #[test]
    fn sanitize_strips_slashes() {
        assert_eq!(sanitize("foo/bar"), "foo_bar");
        assert_eq!(sanitize("a.b"), "a_b");
        assert_eq!(sanitize("ok-name_1"), "ok-name_1");
    }

    #[tokio::test]
    async fn multiuser_mode_isolates_by_auth() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        // No --token set → multi-user mode. Two different bearer tokens
        // (representing two licenses) should land in separate buckets even
        // when they send identical user_id + mem_cube_id in the body.
        let (_guard, app) = make_app(None);
        let body = json!({
            "user_id": "shared-claim",
            "mem_cube_id": "p",
            "messages": [{"role": "user", "content": "alice secret"}],
        });
        let (st, _) = post_json(&app, "/product/add", body.clone(), Some("alice-license")).await;
        assert_eq!(st, StatusCode::OK);

        let body = json!({
            "user_id": "shared-claim",
            "mem_cube_id": "p",
            "messages": [{"role": "user", "content": "bob secret"}],
        });
        let (st, _) = post_json(&app, "/product/add", body, Some("bob-license")).await;
        assert_eq!(st, StatusCode::OK);

        // Alice sees only Alice's memory.
        let (_, resp) = post_json(
            &app,
            "/product/get_all",
            json!({
                "user_id": "shared-claim", "mem_cube_id": "p",
            }),
            Some("alice-license"),
        )
        .await;
        let msgs = resp
            .pointer("/data/message_detail_list")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["content"], "alice secret");

        // Bob sees only Bob's.
        let (_, resp) = post_json(
            &app,
            "/product/get_all",
            json!({
                "user_id": "shared-claim", "mem_cube_id": "p",
            }),
            Some("bob-license"),
        )
        .await;
        let msgs = resp
            .pointer("/data/message_detail_list")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["content"], "bob secret");
    }

    #[tokio::test]
    async fn shared_token_mode_uses_body_user_id() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        // With --token set, the server is single-tenant for auth but still
        // honors body.user_id for bucketing — two callers with the SAME shared
        // token but different user_ids still get isolated buckets.
        let (_guard, app) = make_app(Some("shared"));
        let (st, _) = post_json(
            &app,
            "/product/add",
            json!({
                "user_id": "tenant-a", "mem_cube_id": "p",
                "messages": [{"role": "user", "content": "msg from a"}],
            }),
            Some("shared"),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (_, resp) = post_json(
            &app,
            "/product/get_all",
            json!({
                "user_id": "tenant-b", "mem_cube_id": "p",
            }),
            Some("shared"),
        )
        .await;
        let msgs = resp
            .pointer("/data/message_detail_list")
            .unwrap()
            .as_array()
            .unwrap();
        assert!(msgs.is_empty(), "tenant-b should not see tenant-a's data");
    }

    #[test]
    fn extract_credential_strips_schemes() {
        assert_eq!(extract_credential(Some("Bearer abc")), Some("abc"));
        assert_eq!(extract_credential(Some("Token xyz")), Some("xyz"));
        assert_eq!(extract_credential(Some("bearer LOW")), Some("LOW"));
        assert_eq!(
            extract_credential(Some("plain-no-scheme")),
            Some("plain-no-scheme")
        );
        assert_eq!(extract_credential(Some("")), None);
        assert_eq!(extract_credential(None), None);
    }

    #[test]
    fn scope_hash_is_stable_and_short() {
        let a = scope_hash("alice-key");
        let b = scope_hash("alice-key");
        let c = scope_hash("bob-key");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn extract_identifier_tokens_picks_code_shapes() {
        let q = "Does verifyStripeSignature use STRIPE_WEBHOOK_SECRET in stripe.events?";
        let toks = extract_identifier_tokens(q);
        // camelCase + SCREAMING_SNAKE + dotted module path — all kept.
        assert!(toks.iter().any(|t| t == "verifyStripeSignature"));
        assert!(toks.iter().any(|t| t == "STRIPE_WEBHOOK_SECRET"));
        assert!(toks.iter().any(|t| t == "stripe.events"));
        // Plain English ("Does", "use", "in") must be filtered out.
        assert!(!toks.iter().any(|t| t == "Does" || t == "use" || t == "in"));
    }

    #[test]
    fn extract_identifier_tokens_dedupes() {
        let toks = extract_identifier_tokens("foo_bar uses foo_bar and foo_bar");
        assert_eq!(toks.iter().filter(|t| *t == "foo_bar").count(), 1);
    }

    #[tokio::test]
    async fn think_returns_503_when_llm_not_configured() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _env = crate::llm_provider::env_lock();
        // SAFETY: env_lock above + home_lock inside make_app serialize this.
        unsafe {
            std::env::remove_var("GL_LLM_BASE_URL");
            std::env::remove_var("GL_LLM_API_KEY");
            std::env::remove_var("GL_LLM_MODEL");
        }
        let (_guard, app) = make_app(None);
        let (status, body) = post_json(&app, "/think", json!({"query": "hello"}), None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["code"], -1);
    }

    #[tokio::test]
    async fn atlas_round_trip_upload_list_search_get() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_guard, app) = make_app(None);
        // Upload two docs in the same scope.
        let (s1, b1) = post_json(
            &app,
            "/atlas/upload",
            json!({"title": "Runbook: deploy", "text": "Steps to deploy the memory server", "tags": ["ops"]}),
            Some("alice-key"),
        )
        .await;
        assert_eq!(s1, StatusCode::OK);
        let doc1 = b1["data"]["doc_id"].as_str().unwrap().to_string();
        let (_s2, b2) = post_json(
            &app,
            "/atlas/upload",
            json!({"title": "ADR-7: scoping", "text": "Use SHA256 of credential as user scope"}),
            Some("alice-key"),
        )
        .await;
        let doc2 = b2["data"]["doc_id"].as_str().unwrap().to_string();

        // List returns both with titles surfaced (not hidden in tags).
        let (sl, bl) = post_json(&app, "/atlas/list", json!({}), Some("alice-key")).await;
        assert_eq!(sl, StatusCode::OK);
        assert_eq!(bl["data"]["total"], 2);
        let titles: Vec<String> = bl["data"]["docs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["title"].as_str().unwrap().to_string())
            .collect();
        assert!(titles.contains(&"Runbook: deploy".to_string()));
        assert!(titles.contains(&"ADR-7: scoping".to_string()));
        // user_tags must not leak the reserved `__atlas__` marker.
        for d in bl["data"]["docs"].as_array().unwrap() {
            let tags = d["tags"].as_array().unwrap();
            assert!(!tags.iter().any(|t| t.as_str() == Some("__atlas__")));
            assert!(
                !tags
                    .iter()
                    .any(|t| t.as_str().unwrap_or("").starts_with("title:"))
            );
        }

        // Search hits the matching doc — keyword fallback is sufficient,
        // ollama isn't running in tests.
        let (ss, bs) = post_json(
            &app,
            "/atlas/search",
            json!({"query": "deploy memory server", "top_k": 5}),
            Some("alice-key"),
        )
        .await;
        assert_eq!(ss, StatusCode::OK);
        let top_id = bs["data"]["docs"][0]["doc_id"].as_str().unwrap();
        assert_eq!(top_id, doc1);

        // Get returns full text (preview shown elsewhere).
        let (sg, bg) = post_json(
            &app,
            "/atlas/get",
            json!({"doc_id": doc2}),
            Some("alice-key"),
        )
        .await;
        assert_eq!(sg, StatusCode::OK);
        assert_eq!(bg["data"]["title"], "ADR-7: scoping");
        assert!(
            bg["data"]["text"]
                .as_str()
                .unwrap()
                .contains("SHA256 of credential")
        );
    }

    #[tokio::test]
    async fn atlas_does_not_leak_to_regular_search() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_guard, app) = make_app(None);
        // Upload atlas doc.
        post_json(
            &app,
            "/atlas/upload",
            json!({"title": "Runbook", "text": "deploy stripe webhook fence"}),
            Some("alice-key"),
        )
        .await;
        // Add a regular memory with overlapping content.
        post_json(
            &app,
            "/product/add",
            json!({"messages":[{"role":"user","content":"stripe webhook fence triggered"}], "mem_cube_id":"stripe-ops"}),
            Some("alice-key"),
        )
        .await;
        // Regular /product/search on the stripe-ops ganglion must not see
        // the atlas doc — atlas lives in its own reserved ganglion.
        let (_, body) = post_json(
            &app,
            "/product/search",
            json!({"query": "stripe webhook fence", "mem_cube_id": "stripe-ops"}),
            Some("alice-key"),
        )
        .await;
        let hits = body["data"]["memory_detail_list"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "atlas leaked into regular search: {hits:?}");
        assert!(hits[0]["content"].as_str().unwrap().contains("triggered"));
    }

    #[tokio::test]
    async fn atlas_get_404_for_unknown_doc() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_guard, app) = make_app(None);
        let (status, _) = post_json(
            &app,
            "/atlas/get",
            json!({"doc_id": "nope"}),
            Some("alice-key"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn skills_load_then_recommend_round_trips() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_guard, app) = make_app(None);
        let (status, body) = post_json(
            &app,
            "/skills/load",
            json!({"recommendations":[
                {"stack":"astro","skill":"use-content-collections","note":"colocate","weight":0.9},
                {"stack":"astro","skill":"use-island-architecture","note":"defer-hydration","weight":0.7},
                {"stack":"next","skill":"use-app-router","note":"server-first","weight":0.85}
            ]}),
            Some("alice-key"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["loaded"], 3);

        let (rs, rb) = post_json(
            &app,
            "/skills/recommend",
            json!({"stack":"astro", "top_k": 5}),
            Some("alice-key"),
        )
        .await;
        assert_eq!(rs, StatusCode::OK);
        let recs = rb["data"]["recommendations"].as_array().unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0]["skill"], "use-content-collections");
        assert_eq!(recs[1]["skill"], "use-island-architecture");
        assert_eq!(rb["data"]["count"], 2);
    }

    #[tokio::test]
    async fn skills_recommend_unknown_stack_returns_empty() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_guard, app) = make_app(None);
        let (status, body) = post_json(
            &app,
            "/skills/recommend",
            json!({"stack":"never-heard-of-this"}),
            Some("alice-key"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["count"], 0);
    }

    #[tokio::test]
    async fn skills_load_rejects_empty_payload() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_guard, app) = make_app(None);
        let (status, _) = post_json(
            &app,
            "/skills/load",
            json!({"recommendations": []}),
            Some("alice-key"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn atlas_upload_requires_title_and_text() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let (_guard, app) = make_app(None);
        let (s1, _) = post_json(
            &app,
            "/atlas/upload",
            json!({"title":"", "text":"x"}),
            Some("alice"),
        )
        .await;
        assert_eq!(s1, StatusCode::BAD_REQUEST);
        let (s2, _) = post_json(
            &app,
            "/atlas/upload",
            json!({"title":"x", "text":""}),
            Some("alice"),
        )
        .await;
        assert_eq!(s2, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn think_rejects_empty_query() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _env = crate::llm_provider::env_lock();
        unsafe {
            std::env::set_var("GL_LLM_BASE_URL", "http://127.0.0.1:1");
        }
        let (_guard, app) = make_app(None);
        let (status, body) = post_json(&app, "/think", json!({"query": "   "}), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "query required");
        unsafe {
            std::env::remove_var("GL_LLM_BASE_URL");
        }
    }
}
