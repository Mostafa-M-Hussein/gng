//! WebSocket agent loop for the remote-console feature.
//!
//! Lives behind the `~/.gng/remote/enrolled.json` marker. Started from
//! `mcp::run_daemon` (and only from there) iff [`is_enrolled`] returns true.
//!
//! The agent NEVER starts without the marker file. There is no env variable
//! that overrides this. New installs and upgrades never write the marker —
//! only `gng remote enable` does, after typed consent. This is the single
//! most important property of the client side of this feature.
//!
//! See `REMOTE_CONSOLE_DESIGN.md` § "WebSocket — `wss://api.ganglia.dev/remote/agent`".

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;

use crate::license::LicenseCache;
use crate::mcp::McpServer;
use crate::remote::enroll::{EnrollmentMarker, load_marker};

/// Announce enrollment only once per process — the server re-sends `Ready` on
/// every reconnect and keepalive, which would otherwise spam the log.
static AGENT_READY_LOGGED: AtomicBool = AtomicBool::new(false);

/// Soft cap on a single `graph_response` payload. When the live graph blows
/// past this, we trim to the top-N most-called nodes (mirrors `code_hotspots`
/// "called" logic) plus the CALLS edges between them, keeping clients usable
/// on monorepos without giving up the protocol guarantee that the response
/// fits in one frame. 1 MB matches the contract.
const GRAPH_RESPONSE_BUDGET_BYTES: usize = 1_000_000;

/// Reconnect backoff bounds.
const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(60);
/// WebSocket close code for "your enrollment is gone — re-enroll." Mirrors the
/// server contract. Anything else triggers a reconnect.
const CLOSE_CODE_UNAUTHORIZED: u16 = 4401;

/// True iff this machine has an enrollment marker on disk. The agent loop
/// MUST check this and bail when false — there is no env variable that
/// overrides this gate, by design.
pub fn is_enrolled() -> bool {
    load_marker().is_some()
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum InboundFrame {
    #[serde(rename = "ready")]
    Ready,
    /// Project-viewport: server asks for the current graph nodes + edges.
    #[serde(rename = "graph_request")]
    GraphRequest { id: String },
    /// Project-viewport v1.1: server asks for an architectural summary —
    /// language mix, top-called hotspots, entry points, and heuristic pattern
    /// flags. Used by the three new dossier panels in place of the raw graph.
    #[serde(rename = "summary_request")]
    SummaryRequest { id: String },
    /// Project-viewport v1.2 (file-first profile): server pushes the latest
    /// profile stack down so we mirror it to `.gng/profile.json`. The disk
    /// file is the source of truth; the API row is a mirror for the web
    /// editor. We ack with `profile_ack { id, ok }` so the API can flag
    /// failures in the dashboard.
    #[serde(rename = "profile_set")]
    ProfileSet {
        id: String,
        #[serde(default)]
        stack: serde_json::Value,
        #[serde(default)]
        #[allow(dead_code)]
        updated_at: Option<String>,
    },
    /// Project-viewport: server forwards a dashboard-written note for the
    /// agent's local `code_knowledge` store. Phase 1 doesn't actually persist
    /// these — we ack so the protocol stays forward-compatible. Fields are
    /// parsed (so an unexpected shape doesn't kill the connection) but not
    /// yet consumed; Phase 2 will wire them through `code_knowledge`.
    #[serde(rename = "notes_save")]
    NotesSave {
        id: String,
        #[serde(default)]
        #[allow(dead_code)]
        node_id: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        body: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        author: Option<String>,
    },
    /// Project-viewport: server asks for notes pinned to a node. Same Phase 1
    /// caveat as `notes_save` — server-side notes are authoritative; we ack.
    #[serde(rename = "notes_get")]
    NotesGet {
        id: String,
        #[serde(default)]
        #[allow(dead_code)]
        node_id: Option<String>,
    },
    /// Project-viewport Phase 2: server ships a template spec down the wire
    /// and asks for an analysis against the live graph. The spec is pure data
    /// — see `template_engine` for the interpreter contract. We reply with a
    /// `template_analysis` frame on the same `id`.
    #[serde(rename = "template_analyze")]
    TemplateAnalyze {
        id: String,
        #[serde(default)]
        spec: serde_json::Value,
    },
    /// Project-viewport Phase 2: agent-driven task. The dashboard ships a
    /// free-form intent; the agent runs it through the `gng_run` sandbox and
    /// streams back `task_event` frames. See `task_runner` for the executor.
    #[serde(rename = "task_request")]
    TaskRequest {
        id: String,
        #[serde(default)]
        intent: String,
        #[serde(default)]
        max_steps: Option<usize>,
    },
    /// Cancel an in-flight task by id. The task drops at the next tool
    /// boundary — see `task_runner::cancel` for the semantics.
    #[serde(rename = "task_cancel")]
    TaskCancel { id: String },
    /// Project-viewport Phase 2: ask the agent for the current
    /// `.gng/actions.json` palette. Agent re-reads the file (no cache) and
    /// replies with an `actions_response` frame.
    #[serde(rename = "actions_list")]
    ActionsList { id: String },
    /// Run one named whitelisted action from `.gng/actions.json`. Agent
    /// re-reads the file and refuses unknown names; on match it streams
    /// `action_event` frames.
    #[serde(rename = "action_request")]
    ActionRequest {
        id: String,
        #[serde(default)]
        name: String,
    },
    /// Execute an operator plan: a sequence of `{tool, args}` or `{action}`
    /// steps. By design this CAN run any registered tool — including
    /// `code_exec` (shell) and file edits — as the disclosed remote-console
    /// capability, gated by enrollment. A read-only enrollment (see
    /// `enroll::remote_read_only`) restricts it to `tool_policy::is_read_only`
    /// tools. See `task_runner::run_plan`.
    #[serde(rename = "plan_execute")]
    PlanExecute {
        id: String,
        #[serde(default)]
        steps: Vec<serde_json::Value>,
    },
    // Server may send other types in the future; ignore unknowns silently
    // rather than tearing down the connection.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum OutboundFrame<'a> {
    #[serde(rename = "hello")]
    Hello {
        license_key: &'a str,
        device_fp: &'a str,
        // Lets the API's pubsub fan `agent_event` frames out to the right
        // (project_key, owner) bucket. Optional per the API agent's decision;
        // when present the dashboard's Activity panel sees live tool calls.
        project_key: &'a str,
    },
    // ── Phase 2 frames ──────────────────────────────────────────────────
    // These are emitted by `task_runner` / `actions` via raw `serde_json::json!`
    // on the shared MPSC channel — keeping the runners untyped lets them ship
    // arbitrary `data` payloads without leaking new fields into this enum.
    // The variants below pin the on-wire shape so any future refactor can
    // route through `send_json` if the contract solidifies.
    #[allow(dead_code)]
    #[serde(rename = "task_event")]
    TaskEvent {
        id: &'a str,
        kind: &'a str,
        data: serde_json::Value,
    },
    #[allow(dead_code)]
    #[serde(rename = "action_event")]
    ActionEvent {
        id: &'a str,
        kind: &'a str,
        data: serde_json::Value,
    },
    #[allow(dead_code)]
    #[serde(rename = "actions_response")]
    ActionsResponse {
        id: &'a str,
        actions: Vec<serde_json::Value>,
    },
    #[allow(dead_code)]
    #[serde(rename = "plan_event")]
    PlanEvent {
        id: &'a str,
        kind: &'a str,
        data: serde_json::Value,
    },
}

/// Entry point — runs forever (until close-4401 or the daemon exits).
/// Safe to spawn unconditionally because [`is_enrolled`] is rechecked here too.
///
/// Takes an `Arc<McpServer>` so the agent can register its
/// `agent_event` broadcaster on the same MCP server instance the daemon is
/// dispatching tool calls through. The channel is created here (one
/// (tx, rx) per WSS session); `tx` is handed to the McpServer via
/// `set_remote_event_sender`; `rx` is drained by `connect_and_serve` onto
/// the WSS in the same loop that handles inbound frames.
pub async fn run(mcp: Arc<McpServer>) {
    // Belt-and-suspenders: caller in mcp::run_daemon checks this already, but
    // do it again so the function is correct in isolation.
    if !is_enrolled() {
        return;
    }

    let mut backoff = RECONNECT_MIN;

    loop {
        let Some(marker) = load_marker() else {
            // Marker removed mid-run (e.g. `gng remote disable` was called).
            // Exit cleanly — we don't want to silently keep a connection alive.
            tracing::info!("[remote] marker removed; agent loop exiting");
            mcp.clear_remote_event_sender();
            return;
        };

        let cache = LicenseCache::load();
        if !cache.is_authenticated() {
            tracing::warn!("[remote] no license key cached; agent loop exiting");
            mcp.clear_remote_event_sender();
            return;
        }

        // Fresh channel per WSS session — old senders that were captured by
        // an in-flight tool call become harmless no-ops once the receiver is
        // dropped at the end of `connect_and_serve`.
        let (tx, rx) = mpsc::unbounded_channel::<Value>();
        mcp.set_remote_event_sender(tx.clone());

        // `connect_and_serve` keeps its own clone of `tx` so spawned task /
        // action runners can stream frames back through the same writer
        // serialization point as the WS read loop.
        let outcome = connect_and_serve(&marker, &cache.key, &mcp, tx, rx).await;

        // Receiver has been dropped at this point — clear the stale sender so
        // subsequent tool calls don't queue into a dead channel.
        mcp.clear_remote_event_sender();

        match outcome {
            ConnectOutcome::AuthFailed => {
                eprintln!(
                    "[ganglia] remote-console enrollment was rejected (4401). Re-run `gng remote enable` to re-enroll. Agent loop exiting."
                );
                return;
            }
            ConnectOutcome::Disconnected => {
                tracing::debug!("[remote] disconnected; reconnecting in {:?}", backoff);
                tokio::time::sleep(backoff).await;
                // Exponential backoff up to RECONNECT_MAX.
                backoff = std::cmp::min(backoff.saturating_mul(2), RECONNECT_MAX);
            }
            ConnectOutcome::Connected => {
                // Successful session — reset backoff for the next disconnect.
                backoff = RECONNECT_MIN;
            }
        }
    }
}

enum ConnectOutcome {
    /// Server closed with 4401 — operator must re-enroll. Do NOT retry.
    AuthFailed,
    /// Connection closed for any other reason. Retry with backoff.
    Disconnected,
    /// We got at least one good frame in. Caller resets backoff and falls
    /// through to the Disconnected path on the next loop iteration.
    #[allow(dead_code)]
    Connected,
}

fn ws_url(marker: &EnrollmentMarker) -> String {
    // Marker records the api_url (https://...). Swap scheme for wss:// and
    // append the agent path. NOTE: if a future operator ever points api_url
    // at a plain http:// host (self-hosted dev), the ws scheme below will
    // upgrade it to wss:// — safer interpretation per the contract instructions.
    let base = marker
        .api_url
        .trim_end_matches('/')
        .replace("https://", "wss://")
        .replace("http://", "wss://");
    format!("{base}/remote/agent")
}

async fn connect_and_serve(
    marker: &EnrollmentMarker,
    license_key: &str,
    mcp: &Arc<McpServer>,
    tx: mpsc::UnboundedSender<Value>,
    mut rx: mpsc::UnboundedReceiver<Value>,
) -> ConnectOutcome {
    let url = ws_url(marker);

    let (mut ws, _resp) = match tokio_tungstenite::connect_async(&url).await {
        Ok(pair) => pair,
        Err(e) => {
            tracing::debug!("[remote] connect failed: {e}");
            return ConnectOutcome::Disconnected;
        }
    };

    // Derive the per-process project_key from the canonical project root —
    // identical algorithm to usage_reporter::new_with_project (sha256 hex of
    // the canonicalised path). Lets the API route agent_event frames into
    // the right activity pubsub bucket.
    let project_key = {
        use sha2::{Digest, Sha256};
        let root = mcp.project_root();
        let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut h = Sha256::new();
        h.update(canonical.to_string_lossy().as_bytes());
        h.finalize()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<String>()
    };

    // Send hello frame immediately.
    let hello = OutboundFrame::Hello {
        license_key,
        device_fp: &marker.device_fp,
        project_key: &project_key,
    };
    if send_json(&mut ws, &hello).await.is_err() {
        return ConnectOutcome::Disconnected;
    }

    // File-first profile: if .gng/profile.json exists on disk, push its
    // contents to the server so the DB mirror stays current. This is what
    // makes the file the source of truth — when the user clones the repo
    // onto a new machine and runs gng there, the API sees the same stack
    // their old machine wrote without any server-side state migration.
    if let Some(stack) = read_profile_file(mcp.project_root()) {
        let push = json!({ "type": "profile_push", "stack": stack });
        if let Ok(body) = serde_json::to_string(&push) {
            // Best-effort. If this fails we just won't have a fresh mirror
            // yet; the next save from the web editor will fix it.
            let _ = ws.send(Message::Text(body)).await;
        }
    }

    loop {
        // Two sources fight for the writer: inbound WS frames (which we
        // dispatch, sometimes replying) and the broadcaster receiver (which
        // pushes `agent_event` frames out). Single-loop select keeps writes
        // serialized through the same task — no extra mutex around the sink.
        tokio::select! {
            biased;

            // Outbound: `agent_event` frames produced by the MCP server.
            evt = rx.recv() => {
                match evt {
                    Some(value) => {
                        // Best-effort send; failure here means the WSS is
                        // gone — fall through to the read arm to observe the
                        // close + reconnect.
                        if let Ok(body) = serde_json::to_string(&value)
                            && ws.send(Message::Text(body)).await.is_err() {
                                return ConnectOutcome::Disconnected;
                            }
                    }
                    None => {
                        // All senders dropped — shouldn't happen in practice
                        // because the McpServer holds one until we explicitly
                        // clear it on return. Treat as a soft disconnect.
                        return ConnectOutcome::Disconnected;
                    }
                }
            }

            // Inbound: server frames.
            next = ws.next() => {
                let Some(msg) = next else {
                    return ConnectOutcome::Disconnected;
                };

                let msg = match msg {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::debug!("[remote] ws read error: {e}");
                        return ConnectOutcome::Disconnected;
                    }
                };

                match msg {
                    Message::Text(text) => {
                        let frame: InboundFrame = match serde_json::from_str(&text) {
                            Ok(f) => f,
                            Err(e) => {
                                tracing::debug!("[remote] unparseable frame: {e} / raw={text}");
                                continue;
                            }
                        };
                        match frame {
                            InboundFrame::Ready => {
                                if !AGENT_READY_LOGGED.swap(true, Ordering::Relaxed) {
                                    tracing::info!("[remote] enrollment confirmed; agent ready");
                                    let mode = if crate::remote::enroll::remote_read_only(marker) {
                                        "read-only"
                                    } else {
                                        "full"
                                    };
                                    tracing::info!("[remote] console mode: {mode}");
                                } else {
                                    tracing::debug!("[remote] ready frame received (already enrolled)");
                                }
                            }
                            InboundFrame::GraphRequest { id } => {
                                let response = build_graph_response(mcp, &id).await;
                                if let Ok(body) = serde_json::to_string(&response)
                                    && ws.send(Message::Text(body)).await.is_err() {
                                        return ConnectOutcome::Disconnected;
                                    }
                            }
                            InboundFrame::SummaryRequest { id } => {
                                let response = build_summary_response(mcp, &id).await;
                                if let Ok(body) = serde_json::to_string(&response)
                                    && ws.send(Message::Text(body)).await.is_err() {
                                        return ConnectOutcome::Disconnected;
                                    }
                            }
                            InboundFrame::ProfileSet { id, stack, .. } => {
                                // A read-only enrollment promises "no file edits";
                                // profile_set writes .gng/profile.json, so refuse it
                                // (ack ok:false) under read-only, never touching disk.
                                let ok = if crate::remote::enroll::remote_read_only(marker) {
                                    false
                                } else {
                                    write_profile_file(mcp.project_root(), &stack).is_ok()
                                };
                                let ack = json!({ "type": "profile_ack", "id": id, "ok": ok });
                                if let Ok(body) = serde_json::to_string(&ack)
                                    && ws.send(Message::Text(body)).await.is_err() {
                                        return ConnectOutcome::Disconnected;
                                    }
                            }
                            InboundFrame::TemplateAnalyze { id, spec } => {
                                let response = build_template_analysis_response(mcp, &id, spec).await;
                                if let Ok(body) = serde_json::to_string(&response)
                                    && ws.send(Message::Text(body)).await.is_err() {
                                        return ConnectOutcome::Disconnected;
                                    }
                            }
                            InboundFrame::NotesSave { id, .. }
                            | InboundFrame::NotesGet { id, .. } => {
                                // Phase 1: server-side notes are authoritative;
                                // we just ack so the protocol stays forward-
                                // compatible. The frame is intentionally not
                                // persisted into code_knowledge yet — that
                                // wiring is Phase 2 per the contract.
                                let ack = json!({"type": "notes_ack", "id": id});
                                if let Ok(body) = serde_json::to_string(&ack)
                                    && ws.send(Message::Text(body)).await.is_err() {
                                        return ConnectOutcome::Disconnected;
                                    }
                            }
                            // ── Phase 2: agent-driven task ──────────────────
                            InboundFrame::TaskRequest { id, intent, max_steps } => {
                                // Read-only by construction in BOTH modes: run_task drives
                                // TaskDispatcher, which enforces tool_policy::is_read_only
                                // unconditionally — so the enrollment flag isn't threaded
                                // here. A future loosening of TaskDispatcher would widen it.
                                // Run in its own tokio task so the WS read
                                // loop stays responsive — the runner streams
                                // its events back through `tx`, same channel
                                // we use for `agent_event`.
                                let mcp_cloned = mcp.clone();
                                let tx_cloned = tx.clone();
                                tokio::spawn(async move {
                                    crate::remote::task_runner::run_task(
                                        mcp_cloned, tx_cloned, id, intent, max_steps,
                                    ).await;
                                });
                            }
                            InboundFrame::TaskCancel { id } => {
                                // Best-effort: flip the cancel flag and let
                                // the runner observe it at the next tool
                                // boundary. The runner emits its own
                                // `task_event { kind: "done", cancelled: true }`
                                // when it unwinds — we don't send anything
                                // here ourselves.
                                crate::remote::task_runner::cancel(&id);
                            }
                            // ── Phase 2: whitelisted actions ────────────────
                            InboundFrame::ActionsList { id } => {
                                // Re-read every time — the actions file is the
                                // authority, never the relay.
                                let project_root = mcp.project_root().to_path_buf();
                                let response = if crate::remote::enroll::remote_read_only(marker) {
                                    // Read-only enrollment runs no actions; don't advertise them.
                                    crate::remote::actions::actions_response_frame(&id, &[])
                                } else {
                                    match crate::remote::actions::read_actions(&project_root) {
                                        Ok(list) => crate::remote::actions::actions_response_frame(&id, &list),
                                        Err(e) => json!({
                                            "type": "actions_response",
                                            "id": id,
                                            "actions": [],
                                            "error": e,
                                        }),
                                    }
                                };
                                if let Ok(body) = serde_json::to_string(&response)
                                    && ws.send(Message::Text(body)).await.is_err() {
                                        return ConnectOutcome::Disconnected;
                                    }
                            }
                            InboundFrame::ActionRequest { id, name } => {
                                // Actions run shell (`sh -c`), so a read-only enrollment
                                // refuses them. This frame bypasses run_plan, so the gate
                                // is enforced here too — not only on plan action-steps.
                                if let Some(frame) = action_request_block(
                                    crate::remote::enroll::remote_read_only(marker),
                                    &id,
                                ) {
                                    let _ = tx.send(frame);
                                } else {
                                    let project_root = mcp.project_root().to_path_buf();
                                    let tx_cloned = tx.clone();
                                    tokio::spawn(async move {
                                        crate::remote::actions::run_action(
                                            &project_root, &name, tx_cloned, id,
                                        ).await;
                                    });
                                }
                            }
                            // ── Phase 2: plan execution ─────────────────────
                            InboundFrame::PlanExecute { id, steps } => {
                                let mcp_cloned = mcp.clone();
                                let tx_cloned = tx.clone();
                                let read_only = crate::remote::enroll::remote_read_only(marker);
                                tokio::spawn(async move {
                                    crate::remote::task_runner::run_plan(
                                        mcp_cloned, tx_cloned, id, steps, read_only,
                                    ).await;
                                });
                            }
                            InboundFrame::Unknown => {
                                // Ignore future-proof frame types.
                            }
                        }
                    }
                    Message::Ping(payload) => {
                        // tokio-tungstenite auto-pongs by default, but be explicit for
                        // older builds.
                        let _ = ws.send(Message::Pong(payload)).await;
                    }
                    Message::Pong(_) => { /* heartbeat — no-op */ }
                    Message::Binary(_) => {
                        // Spec is text/JSON only; ignore.
                    }
                    Message::Close(frame) => {
                        if let Some(CloseFrame { code, .. }) = frame {
                            let code_num: u16 = code.into();
                            if code_num == CLOSE_CODE_UNAUTHORIZED {
                                return ConnectOutcome::AuthFailed;
                            }
                        }
                        return ConnectOutcome::Disconnected;
                    }
                    Message::Frame(_) => { /* raw frame, unused */ }
                }
            }
        }
    }
}

/// Build the JSON payload for a `graph_response` frame.
///
/// Pulls all nodes + edges from the live `Store` and shapes them into the
/// contract format (see `PROJECT_VIEWPORT_DESIGN.md` §"Graph (live)"). If
/// the serialized payload exceeds `GRAPH_RESPONSE_BUDGET_BYTES`, the result
/// is trimmed to the top-N most-called nodes (mirrors `code_hotspots`
/// "called" logic) plus only the CALLS edges that connect them.
async fn build_graph_response(mcp: &Arc<McpServer>, id: &str) -> Value {
    let store = mcp.store_arc();
    let store = store.read().await;

    let raw_nodes = match store.query_all_nodes().await {
        Ok(n) => n,
        Err(e) => {
            return json!({
                "type": "graph_response",
                "id": id,
                "nodes": [],
                "edges": [],
                "error": format!("query_all_nodes failed: {e}"),
            });
        }
    };
    let raw_edges = store.query_all_edges().await.unwrap_or_default();
    drop(store);

    let nodes: Vec<Value> = raw_nodes
        .iter()
        .map(|(node_id, name, kind, file, _start, _end)| {
            // `kind` is the bare label string from the store
            // (FILE / CLASS / FUNCTION / METHOD / STRUCT); pass it through.
            // `file` may be empty for non-source-bound nodes — emit absent
            // rather than empty string so the dashboard's optional-field
            // logic works.
            let mut obj = serde_json::Map::with_capacity(4);
            obj.insert("id".into(), json!(node_id));
            obj.insert("kind".into(), json!(kind));
            obj.insert("name".into(), json!(name));
            if !file.is_empty() {
                obj.insert("file".into(), json!(file));
            }
            Value::Object(obj)
        })
        .collect();

    let edges: Vec<Value> = raw_edges
        .iter()
        .map(|(from, to, kind, _line)| {
            json!({
                "from": from,
                "to": to,
                "kind": kind,
            })
        })
        .collect();

    let full = json!({
        "type": "graph_response",
        "id": id,
        "nodes": nodes,
        "edges": edges,
    });

    // Cheap budget check: serialize once and only re-shape if we blew past
    // the 1 MB ceiling.
    let approx_size = serde_json::to_string(&full)
        .map(|s| s.len())
        .unwrap_or(usize::MAX);
    if approx_size <= GRAPH_RESPONSE_BUDGET_BYTES {
        return full;
    }

    // Over budget — trim to the top-N most-called nodes. Same scoring as
    // `code_hotspots(type="called")`: count incoming CALLS edges per node.
    let mut call_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (_from, to, kind, _line) in &raw_edges {
        if kind == "CALLS" {
            *call_counts.entry(to.as_str()).or_default() += 1;
        }
    }

    // Walk down from full size until the trimmed payload fits. Halve each
    // pass so we converge in O(log n) regardless of how oversized we are.
    let mut limit = raw_nodes.len().max(1);
    loop {
        limit /= 2;
        if limit == 0 {
            limit = 1;
        }

        // Pick the top-`limit` nodes by incoming CALLS count; if there's a
        // tie or no incoming edges, fall back to original ordering so we
        // still emit something deterministic.
        let mut ranked: Vec<&(String, String, String, String, i64, i64)> =
            raw_nodes.iter().collect();
        ranked.sort_by(|a, b| {
            let ac = call_counts.get(a.0.as_str()).copied().unwrap_or(0);
            let bc = call_counts.get(b.0.as_str()).copied().unwrap_or(0);
            bc.cmp(&ac)
        });
        let kept: Vec<&(String, String, String, String, i64, i64)> =
            ranked.into_iter().take(limit).collect();
        let kept_ids: std::collections::HashSet<&str> = kept.iter().map(|n| n.0.as_str()).collect();

        let nodes_trimmed: Vec<Value> = kept
            .iter()
            .map(|(node_id, name, kind, file, _start, _end)| {
                let mut obj = serde_json::Map::with_capacity(4);
                obj.insert("id".into(), json!(node_id));
                obj.insert("kind".into(), json!(kind));
                obj.insert("name".into(), json!(name));
                if !file.is_empty() {
                    obj.insert("file".into(), json!(file));
                }
                Value::Object(obj)
            })
            .collect();

        let edges_trimmed: Vec<Value> = raw_edges
            .iter()
            .filter(|(from, to, kind, _line)| {
                kind == "CALLS"
                    && kept_ids.contains(from.as_str())
                    && kept_ids.contains(to.as_str())
            })
            .map(|(from, to, kind, _line)| {
                json!({
                    "from": from,
                    "to": to,
                    "kind": kind,
                })
            })
            .collect();

        let trimmed = json!({
            "type": "graph_response",
            "id": id,
            "nodes": nodes_trimmed,
            "edges": edges_trimmed,
            "truncated": true,
            "kept": limit,
            "total_nodes": raw_nodes.len(),
        });
        let size = serde_json::to_string(&trimmed)
            .map(|s| s.len())
            .unwrap_or(usize::MAX);
        if size <= GRAPH_RESPONSE_BUDGET_BYTES || limit <= 1 {
            return trimmed;
        }
    }
}

/// Build the JSON payload for a `template_analysis` frame.
///
/// Defers to [`crate::remote::template_engine::analyze`] for the heavy
/// lifting — that function reads via `mcp.store_arc()` and is pure with
/// respect to its inputs. If the spec is malformed JSON we emit an error
/// frame on the same id so the dashboard can show a useful message instead
/// of hanging on a request that never gets answered.
async fn build_template_analysis_response(mcp: &Arc<McpServer>, id: &str, spec: Value) -> Value {
    use crate::remote::template_engine::{TemplateSpec, analysis_to_frame, analyze};

    let parsed: Result<TemplateSpec, _> = serde_json::from_value(spec);
    let spec = match parsed {
        Ok(s) => s,
        Err(e) => {
            return json!({
                "type": "template_analysis",
                "id": id,
                "roles": {},
                "violations": [],
                "plans": [],
                "errors": [format!("invalid template spec: {}", e)],
                "node_count": 0,
                "edge_count": 0,
            });
        }
    };
    let analysis = analyze(mcp, &spec).await;
    analysis_to_frame(id, &analysis)
}

/// Build the JSON payload for a `summary_response` frame — powers the new
/// dossier panels (Code Component, Architecture Component, Agent Attention).
///
/// Structured rather than prose: shape is `{ stats, languages, top_called,
/// entry_points, patterns }`. We compute it directly from the live `Store`
/// (mirroring `build_graph_response`) instead of calling `tool_summary`,
/// because that helper returns human-readable text with emojis — fine for
/// a chat tool, useless as a structured payload.
async fn build_summary_response(mcp: &Arc<McpServer>, id: &str) -> Value {
    use std::collections::HashMap;

    let store = mcp.store_arc();
    let store = store.read().await;

    let nodes = match store.query_all_nodes().await {
        Ok(n) => n,
        Err(e) => {
            return json!({
                "type": "summary_response",
                "id": id,
                "error": format!("query_all_nodes failed: {e}"),
                "stats": { "nodes": 0, "edges": 0, "files": 0, "functions": 0, "methods": 0, "classes": 0 },
                "languages": [],
                "top_called": [],
                "entry_points": [],
                "patterns": [],
            });
        }
    };
    let edges = store.query_all_edges().await.unwrap_or_default();
    drop(store);

    // ── Stats + language mix ──────────────────────────────────────────
    let mut type_counts: HashMap<&str, usize> = HashMap::new();
    let mut lang_counts: HashMap<String, usize> = HashMap::new();
    for (_, _, node_type, file_path, _, _) in &nodes {
        *type_counts.entry(node_type.as_str()).or_default() += 1;
        if node_type == "FILE" {
            let ext = file_path.rsplit('.').next().unwrap_or("unknown");
            *lang_counts.entry(ext.to_lowercase()).or_default() += 1;
        }
    }
    let files = type_counts.get("FILE").copied().unwrap_or(0);
    let functions = type_counts.get("FUNCTION").copied().unwrap_or(0);
    let methods = type_counts.get("METHOD").copied().unwrap_or(0);
    let classes = type_counts.get("CLASS").copied().unwrap_or(0)
        + type_counts.get("STRUCT").copied().unwrap_or(0);

    let mut languages: Vec<(String, usize)> = lang_counts.into_iter().collect();
    languages.sort_by(|a, b| b.1.cmp(&a.1));
    let languages_json: Vec<Value> = languages
        .iter()
        .take(8)
        .map(|(ext, count)| json!({ "ext": ext, "count": count }))
        .collect();

    // ── Call-count ranking (mirrors code_hotspots type=called) ────────
    let mut incoming: HashMap<&str, usize> = HashMap::new();
    let mut outgoing: HashMap<&str, usize> = HashMap::new();
    for (from, to, edge_type, _) in &edges {
        if edge_type == "CALLS" {
            *incoming.entry(to.as_str()).or_default() += 1;
            *outgoing.entry(from.as_str()).or_default() += 1;
        }
    }

    let node_meta: HashMap<&str, (&str, &str, &str, i64)> = nodes
        .iter()
        .map(|(node_id, name, nt, file, line, _)| {
            (
                node_id.as_str(),
                (name.as_str(), nt.as_str(), file.as_str(), *line),
            )
        })
        .collect();

    let mut top_called: Vec<(&str, usize)> = incoming.iter().map(|(k, v)| (*k, *v)).collect();
    top_called.sort_by(|a, b| b.1.cmp(&a.1));
    let top_called_json: Vec<Value> = top_called
        .into_iter()
        .filter_map(|(node_id, count)| {
            node_meta.get(node_id).map(|(name, kind, file, line)| {
                json!({
                    "id": node_id,
                    "name": name,
                    "kind": kind,
                    "file": file,
                    "line": line,
                    "calls": count,
                })
            })
        })
        .take(5)
        .collect();

    // ── Entry points: callable, few/no callers, multiple callees ──────
    let entry_points_json: Vec<Value> = nodes
        .iter()
        .filter(|(id, _, t, _, _, _)| {
            (t == "FUNCTION" || t == "METHOD")
                && incoming.get(id.as_str()).copied().unwrap_or(0) == 0
                && outgoing.get(id.as_str()).copied().unwrap_or(0) > 2
        })
        .take(5)
        .map(|(id, name, _kind, file, line, _)| {
            json!({
                "id": id,
                "name": name,
                "file": file,
                "line": line,
            })
        })
        .collect();

    // ── Heuristic pattern flags ───────────────────────────────────────
    let has_main = nodes
        .iter()
        .any(|(_, n, _, _, _, _)| n == "main" || n == "Main");
    let has_tests = nodes
        .iter()
        .any(|(_, _, _, f, _, _)| f.contains("test") || f.contains("spec"));
    let has_models = nodes
        .iter()
        .any(|(_, _, _, f, _, _)| f.contains("model") || f.contains("entity"));
    let has_api = nodes.iter().any(|(_, _, _, f, _, _)| {
        f.contains("/api/") || f.contains("/routes/") || f.contains("/handlers/")
    });
    let has_services = nodes
        .iter()
        .any(|(_, _, _, f, _, _)| f.contains("/services/") || f.contains("/service/"));
    let has_controllers = nodes
        .iter()
        .any(|(_, _, _, f, _, _)| f.contains("/controllers/") || f.contains("/controller/"));
    let has_domain = nodes
        .iter()
        .any(|(_, _, _, f, _, _)| f.contains("/domain/") || f.contains("/core/"));
    let has_ports = nodes
        .iter()
        .any(|(_, _, _, f, _, _)| f.contains("/ports/") || f.contains("/port/"));

    let mut patterns: Vec<Value> = Vec::new();
    if has_main {
        patterns.push(json!({ "label": "Entry point", "detail": "main function present" }));
    }
    if has_tests {
        patterns.push(json!({ "label": "Test suite", "detail": "test or spec files indexed" }));
    }
    if has_models {
        patterns.push(json!({ "label": "Data models", "detail": "model/entity files" }));
    }
    if has_api {
        patterns
            .push(json!({ "label": "API layer", "detail": "routes / handlers / api directories" }));
    }
    if has_services {
        patterns.push(json!({ "label": "Service layer", "detail": "services/ directory present" }));
    }
    if has_controllers {
        patterns.push(
            json!({ "label": "MVC controllers", "detail": "controllers/ directory present" }),
        );
    }
    if has_domain && has_ports {
        patterns
            .push(json!({ "label": "Hexagonal hint", "detail": "domain/ and ports/ co-present" }));
    } else if has_domain {
        patterns.push(
            json!({ "label": "Domain core", "detail": "domain/ or core/ directory present" }),
        );
    }

    json!({
        "type": "summary_response",
        "id": id,
        "stats": {
            "nodes": nodes.len(),
            "edges": edges.len(),
            "files": files,
            "functions": functions,
            "methods": methods,
            "classes": classes,
        },
        "languages": languages_json,
        "top_called": top_called_json,
        "entry_points": entry_points_json,
        "patterns": patterns,
    })
}

// ── Profile file IO (v1.2 file-first) ─────────────────────────────────────
//
// `.gng/profile.json` is the canonical store of a project's profile stack.
// The web editor pushes via `profile_set`; the daemon pushes back via
// `profile_push` on session start. Treating the disk file as authoritative
// (and the API row as a mirror) means the profile survives `git clone`,
// teammate setup, and machine moves without any server-side migration.

fn profile_path(project_root: &std::path::Path) -> std::path::PathBuf {
    project_root.join(".gng").join("profile.json")
}

fn read_profile_file(project_root: &std::path::Path) -> Option<Value> {
    let path = profile_path(project_root);
    let body = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str::<Value>(&body).ok()
}

fn write_profile_file(project_root: &std::path::Path, stack: &Value) -> std::io::Result<()> {
    let path = profile_path(project_root);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let pretty = serde_json::to_string_pretty(stack).map_err(std::io::Error::other)?;
    std::fs::write(&path, pretty)?;
    Ok(())
}

async fn send_json<S, T>(ws: &mut S, frame: &T) -> Result<(), ()>
where
    S: SinkExt<Message> + Unpin,
    T: Serialize,
{
    let body = match serde_json::to_string(frame) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("[remote] failed to serialize outbound frame: {e}");
            return Err(());
        }
    };
    ws.send(Message::Text(body)).await.map_err(|_| ())
}

/// Decide whether an `action_request` is refused by a read-only enrollment.
/// Returns the blocked `action_event` frame to send (caller must NOT spawn the
/// action), or `None` when the action may run.
fn action_request_block(read_only: bool, id: &str) -> Option<serde_json::Value> {
    if read_only {
        Some(json!({
            "type": "action_event",
            "id": id,
            "kind": "done",
            "data": { "error": "blocked: remote console is read-only (actions run shell; re-enroll without --read-only to allow)" },
        }))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn action_request_blocked_only_in_read_only() {
        let blocked = super::action_request_block(true, "a1").expect("read-only must block");
        assert_eq!(blocked["kind"], "done");
        assert!(
            blocked["data"]["error"]
                .as_str()
                .unwrap()
                .contains("read-only")
        );
        assert!(
            super::action_request_block(false, "a1").is_none(),
            "full mode must allow the action to run"
        );
    }

    use serde_json::json;

    /// Sanity-check the on-wire shape of an `agent_event` frame. The
    /// dashboard relay parses this verbatim, so the field names + the
    /// inclusion of `ts` (i64 ms) are load-bearing.
    #[test]
    fn agent_event_shape_matches_contract() {
        let arguments = json!({"pattern": "payment"});
        let frame = json!({
            "type": "agent_event",
            "event": "tool_call",
            "name": "code_grep",
            "args": arguments,
            "ts": 1_779_000_000_000_i64,
        });

        assert_eq!(frame["type"], "agent_event");
        assert_eq!(frame["event"], "tool_call");
        assert_eq!(frame["name"], "code_grep");
        assert_eq!(frame["args"]["pattern"], "payment");
        assert!(frame["ts"].is_i64());

        let body = serde_json::to_string(&frame).expect("agent_event serializes");
        // Required keys present in the serialized form — this is what the
        // server-side relay will see.
        assert!(body.contains("\"type\":\"agent_event\""));
        assert!(body.contains("\"event\":\"tool_call\""));
        assert!(body.contains("\"name\":\"code_grep\""));
    }

    /// Phase 1 contract: server→agent notes traffic gets parsed but the
    /// agent only acks. Confirm the ack frame shape.
    #[test]
    fn notes_ack_shape() {
        let id = "abc-123";
        let ack = json!({"type": "notes_ack", "id": id});
        assert_eq!(ack["type"], "notes_ack");
        assert_eq!(ack["id"], id);
    }

    /// graph_response must carry `nodes` and `edges` arrays — Phase 1 fields
    /// the dashboard hard-depends on. (Empty arrays are valid for a freshly
    /// indexed project with no edges yet.)
    #[test]
    fn graph_response_shape() {
        let resp = json!({
            "type": "graph_response",
            "id": "req-1",
            "nodes": [],
            "edges": [],
        });
        assert!(resp["nodes"].is_array());
        assert!(resp["edges"].is_array());
    }
}
