//! Project-viewport Phase 2 — task runner.
//!
//! Receives a `task_request { id, intent, max_steps? }` from the dashboard and
//! fulfils it by running `intent` through the `gng_run` JS sandbox. The
//! sandbox already has `gng.*` wrappers for every MCP tool, so the agent's
//! job is just to set up the sandbox with the right limits and stream events.
//!
//! ## Why JS sandbox instead of asking the model to plan?
//!
//! The design says "the agent describes the intent to the sandbox; the sandbox
//! has access to every gng MCP tool". We don't have a local LLM in `gng` — so
//! for now the intent is wrapped as a JS expression the sandbox evaluates as
//! a script. Future work (Phase 3) plugs a planner LLM in front of this; the
//! frame contract on the wire stays unchanged.
//!
//! ## Streaming contract
//!
//! Frames flow back via the same `mpsc::UnboundedSender` that the WSS agent
//! loop drains onto the WS — see `agent::connect_and_serve`. We never touch
//! the WS sink directly here, which keeps writes serialized through the
//! single owner in `agent`.
//!
//! Frame kinds (mirrors `PROJECT_VIEWPORT_PHASE2_DESIGN.md`):
//! - `progress` — coarse status (`started`, `step_capped`, etc.)
//! - `tool_call` — one frame per gng MCP tool the sandbox invokes
//! - `output` — sandbox stdout / textual result (chunked at `CHUNK_SIZE`)
//! - `done` — terminal frame with `success: bool` + summary
//!
//! ## Cancellation
//!
//! A per-task `Arc<Notify>` is parked in a registry keyed by `id`. The agent's
//! frame dispatch wakes it on `task_cancel { id }`. The dispatcher wrapper
//! checks the flag before every tool call and short-circuits with a thrown
//! JS error — the sandbox unwinds, we emit a `done { kind: "cancelled" }`,
//! and the slot is dropped from the registry.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedSender;

use crate::mcp::McpServer;

/// Hard wall-clock cap on a single task. Belt-and-suspenders next to the
/// per-call sandbox timeout — protects against a hand-crafted intent that
/// happens to dodge the interrupt handler.
const TASK_WALLCLOCK_TIMEOUT: Duration = Duration::from_secs(120);
/// Default step budget. Overridden by `max_steps` in the request but never
/// exceeded.
const DEFAULT_MAX_STEPS: usize = 50;
/// Hard ceiling on `max_steps`. The design spec caps this at 50 regardless
/// of what the request says.
const STEPS_HARD_CAP: usize = 50;
/// Chunk size for `output` frames. Matches the rest of the remote subsystem.
const OUTPUT_CHUNK_BYTES: usize = 8 * 1024;

// ── Cancellation registry ───────────────────────────────────────────────

/// Per-task cancellation handle. The dispatcher wrapper polls `flag` between
/// tool calls; the agent's `task_cancel` handler flips it via [`cancel`].
#[derive(Clone)]
struct CancelHandle {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelHandle {
    fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }
    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
    fn trigger(&self) {
        self.flag.store(true, Ordering::Relaxed);
        self.notify.notify_waiters();
    }
}

/// Global registry of in-flight tasks. Keyed by task `id` so a `task_cancel`
/// frame can find the right handle without holding a reference to the spawned
/// future. We don't share across WSS sessions intentionally — a reconnect
/// drops the registry along with the rest of the per-session state.
fn registry() -> &'static Mutex<HashMap<String, CancelHandle>> {
    static REG: OnceLock<Mutex<HashMap<String, CancelHandle>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Cancel an in-flight task. Idempotent — calling twice or after the task
/// already completed is a no-op.
pub fn cancel(id: &str) {
    if let Ok(reg) = registry().lock()
        && let Some(handle) = reg.get(id)
    {
        handle.trigger();
    }
}

fn install(id: &str) -> CancelHandle {
    let handle = CancelHandle::new();
    if let Ok(mut reg) = registry().lock() {
        reg.insert(id.to_string(), handle.clone());
    }
    handle
}

fn remove(id: &str) {
    if let Ok(mut reg) = registry().lock() {
        reg.remove(id);
    }
}

// ── Public entrypoint ───────────────────────────────────────────────────

/// Drive one task to completion. Spawned as its own tokio task by the agent's
/// frame dispatch so multiple tasks can run concurrently on one WSS session.
///
/// Frames are sent through `ws_tx`. The function never returns an error — any
/// failure ends up as a `done { success: false, error: ... }` frame instead,
/// which is what the dashboard relies on to clean up its UI state.
pub async fn run_task(
    mcp: Arc<McpServer>,
    ws_tx: UnboundedSender<Value>,
    id: String,
    intent: String,
    max_steps: Option<usize>,
) {
    let cap = max_steps
        .unwrap_or(DEFAULT_MAX_STEPS)
        .min(STEPS_HARD_CAP)
        .max(1);

    let handle = install(&id);

    let _ = ws_tx.send(json!({
        "type": "task_event",
        "id": id,
        "kind": "progress",
        "data": { "phase": "started", "max_steps": cap },
    }));

    // Run the sandbox on a blocking thread because rquickjs is synchronous.
    // The wrapping `tokio::time::timeout` enforces the wall-clock cap; the
    // dispatcher wrapper enforces the step cap + cancellation.
    let step_count = Arc::new(AtomicUsize::new(0));

    let mcp_for_task = mcp.clone();
    let tx_for_task = ws_tx.clone();
    let id_for_task = id.clone();
    let handle_for_task = handle.clone();
    let steps_for_task = step_count.clone();

    let task = tokio::task::spawn_blocking(move || {
        run_sandbox_blocking(
            mcp_for_task,
            tx_for_task,
            id_for_task,
            intent,
            cap,
            handle_for_task,
            steps_for_task,
        )
    });

    let outcome = tokio::time::timeout(TASK_WALLCLOCK_TIMEOUT, task).await;

    let final_frame = match outcome {
        Ok(Ok(Ok(result))) => json!({
            "type": "task_event",
            "id": id,
            "kind": "done",
            "data": {
                "success": true,
                "result": result,
                "steps": step_count.load(Ordering::Relaxed),
            },
        }),
        Ok(Ok(Err(err))) => {
            // The sandbox surfaced an error. If the user cancelled mid-run,
            // present that as the terminal state rather than as a script
            // error — it's far less surprising in the dashboard.
            if handle.is_cancelled() {
                json!({
                    "type": "task_event",
                    "id": id,
                    "kind": "done",
                    "data": {
                        "success": false,
                        "cancelled": true,
                        "steps": step_count.load(Ordering::Relaxed),
                    },
                })
            } else {
                json!({
                    "type": "task_event",
                    "id": id,
                    "kind": "done",
                    "data": {
                        "success": false,
                        "error": err,
                        "steps": step_count.load(Ordering::Relaxed),
                    },
                })
            }
        }
        Ok(Err(join_err)) => json!({
            "type": "task_event",
            "id": id,
            "kind": "done",
            "data": {
                "success": false,
                "error": format!("task panicked: {}", join_err),
                "steps": step_count.load(Ordering::Relaxed),
            },
        }),
        Err(_) => json!({
            "type": "task_event",
            "id": id,
            "kind": "done",
            "data": {
                "success": false,
                "timed_out": true,
                "error": format!("task exceeded {}s wall-clock cap", TASK_WALLCLOCK_TIMEOUT.as_secs()),
                "steps": step_count.load(Ordering::Relaxed),
            },
        }),
    };

    let _ = ws_tx.send(final_frame);
    remove(&id);
}

/// Synchronous body of the task — runs the QuickJS sandbox with a custom
/// dispatcher that emits `tool_call` events, enforces the step cap, and
/// honours cancellation.
fn run_sandbox_blocking(
    mcp: Arc<McpServer>,
    ws_tx: UnboundedSender<Value>,
    id: String,
    intent: String,
    max_steps: usize,
    cancel: CancelHandle,
    step_count: Arc<AtomicUsize>,
) -> Result<String, String> {
    let runtime_handle = tokio::runtime::Handle::current();

    let dispatcher = Arc::new(TaskDispatcher {
        mcp,
        runtime: runtime_handle,
        ws_tx: ws_tx.clone(),
        id: id.clone(),
        cancel: cancel.clone(),
        step_count: step_count.clone(),
        max_steps,
    });

    let preamble = crate::code_mode::preamble::generate();

    // The intent is wrapped so the user-supplied string is parsed as a JS
    // body and the implicit return value flows back to us. This matches the
    // gng_run contract.
    let wrapped = wrap_intent(&intent);

    let limits = crate::code_mode::SandboxLimits::default();
    let result = crate::code_mode::run_sandboxed(&wrapped, &preamble, dispatcher, limits)
        .map_err(|e| format!("sandbox: {}", e))?;

    // Stream the final result back in OUTPUT_CHUNK_BYTES-sized chunks so a
    // huge JSON blob doesn't fall on the dashboard as one giant frame.
    for chunk in chunk_string(&result, OUTPUT_CHUNK_BYTES) {
        let _ = ws_tx.send(json!({
            "type": "task_event",
            "id": id,
            "kind": "output",
            "data": { "chunk": chunk },
        }));
    }

    Ok(result)
}

/// Build the JS the sandbox actually evaluates from a free-form intent.
///
/// We don't try to parse the intent — for v1 the dashboard is expected to
/// send valid JS (or a planner output that's already valid JS). When the
/// intent doesn't start with anything that looks like JS, we fall back to
/// stuffing it into a `gng.intent` string the future planner LLM can read.
fn wrap_intent(intent: &str) -> String {
    let trimmed = intent.trim();
    // Heuristic: if the intent reads like JS (contains a `gng.` reference,
    // a `return`, or any of the common JS tokens) execute it directly.
    // Otherwise expose it as `globalThis.intent` so a script can read it,
    // and fall back to a default "describe the project" probe that exercises
    // the tool surface without doing anything destructive.
    let looks_like_js = trimmed.contains("gng.")
        || trimmed.contains("return ")
        || trimmed.contains("const ")
        || trimmed.contains("let ");

    if looks_like_js {
        intent.to_string()
    } else {
        // Default planning probe — the agent reads the overview + hotspots so
        // the dashboard has SOMETHING to render for a plain-English request.
        // This is the conservative fallback; Phase 3 plugs a real planner in.
        format!(
            r#"
            globalThis.intent = {intent_json};
            const overview = gng.code.overview();
            const hotspots = gng.code.hotspots({{ type: "called", limit: 5 }});
            return {{ intent: globalThis.intent, overview, hotspots }};
        "#,
            intent_json = serde_json::to_string(intent).unwrap_or_else(|_| "\"\"".to_string()),
        )
    }
}

/// Split a string into chunks of at most `max` bytes, honouring UTF-8 char
/// boundaries so the dashboard never sees a half-character.
fn chunk_string(s: &str, max: usize) -> Vec<String> {
    if s.len() <= max {
        return vec![s.to_string()];
    }
    let mut out = Vec::new();
    let mut start = 0;
    let bytes = s.as_bytes();
    while start < bytes.len() {
        let mut end = (start + max).min(bytes.len());
        // Walk backwards to the previous char boundary if `end` landed mid-char.
        while end < bytes.len() && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
            end -= 1;
        }
        out.push(s[start..end].to_string());
        start = end;
    }
    out
}

// ── Sandbox dispatcher ──────────────────────────────────────────────────

struct TaskDispatcher {
    mcp: Arc<McpServer>,
    runtime: tokio::runtime::Handle,
    ws_tx: UnboundedSender<Value>,
    id: String,
    cancel: CancelHandle,
    step_count: Arc<AtomicUsize>,
    max_steps: usize,
}

impl crate::code_mode::ToolDispatcher for TaskDispatcher {
    fn dispatch_blocking(&self, tool_name: &str, args_json: &str) -> Result<String, String> {
        // Cancellation: check at the tool boundary so the JS unwinds cleanly.
        if self.cancel.is_cancelled() {
            return Err("task cancelled".to_string());
        }

        // Step cap. Bump first so the counter is correct even if dispatch
        // errors out — the dashboard cares about "how many tools did we try".
        let n = self.step_count.fetch_add(1, Ordering::Relaxed) + 1;
        if n > self.max_steps {
            let _ = self.ws_tx.send(json!({
                "type": "task_event",
                "id": self.id,
                "kind": "progress",
                "data": {
                    "phase": "step_capped",
                    "max_steps": self.max_steps,
                },
            }));
            return Err(format!("step cap {} exceeded", self.max_steps));
        }

        // Recursive `gng_run` is rejected at the sandbox bridge level; mirror
        // that here so a malicious sandbox can't bypass it.
        if tool_name == "gng_run" {
            return Err("gng_run cannot be called from inside a task".to_string());
        }

        // Fail-closed: remote agent tasks drive the SAME sandbox as gng_run with
        // attacker-controllable `intent` JS, so the identical read-only boundary
        // applies — only allowlisted read tools, never a mutating/side-effecting/
        // unknown tool. (Mirrors CodeModeBridge::dispatch_blocking.)
        if !crate::tool_policy::is_read_only(tool_name) {
            return Err(format!(
                "{tool_name} is not available inside a task (code-mode is read-only); \
                 it changes state and must be run as a user-approved native tool."
            ));
        }

        let args: Value =
            serde_json::from_str(args_json).map_err(|e| format!("invalid args JSON: {}", e))?;

        // Emit a `tool_call` event BEFORE the actual call so the dashboard
        // shows it as in-flight while the tool runs.
        let _ = self.ws_tx.send(json!({
            "type": "task_event",
            "id": self.id,
            "kind": "tool_call",
            "data": {
                "step": n,
                "name": tool_name,
                "args": args,
            },
        }));

        let server = self.mcp.clone();
        let tool_name_owned = tool_name.to_string();
        // We intentionally don't replicate the `PRO_TOOLS` gate here — the
        // `gng_run` path already enforces it via `tool_gng_run` for direct
        // callers, and tasks dispatched from the dashboard run on the same
        // license tier as the local agent. If a tool the task wants is Pro-
        // only on a free license, `dispatch_raw_tool` itself will surface
        // the error through the normal handler return path.
        let raw = self
            .runtime
            .block_on(async move { server.dispatch_raw_tool(&tool_name_owned, &args).await })?;

        // JSON-encode so the JS wrapper can JSON.parse — same shape as the
        // CodeModeBridge contract.
        let encoded = match serde_json::from_str::<Value>(&raw) {
            Ok(v) if !v.is_string() => raw,
            _ => serde_json::to_string(&raw).unwrap_or_else(|_| "\"<encoding error>\"".to_string()),
        };
        Ok(encoded)
    }
}

// ── Plan executor ───────────────────────────────────────────────────────

/// Walk a `steps[]` array sequentially, calling each tool/action in turn.
///
/// Each step must be a JSON object with EITHER:
/// - `{ "tool": "code_X", "args": {...} }`  → dispatched via `mcp.dispatch_raw_tool`
/// - `{ "action": "name" }`                  → looked up in `.gng/actions.json` and run via `actions::run_action`
///
/// Any other shape produces a `step_done { error: "..." }` frame and skips
/// to the next step — we don't abort the whole plan, because partial progress
/// is still useful to surface in the dashboard.
pub async fn run_plan(
    mcp: Arc<McpServer>,
    ws_tx: UnboundedSender<Value>,
    id: String,
    steps: Vec<Value>,
    read_only: bool,
) {
    let _ = ws_tx.send(json!({
        "type": "plan_event",
        "id": id,
        "kind": "step_start",
        "data": { "total_steps": steps.len() },
    }));

    let project_root = mcp.project_root().to_path_buf();

    let mut any_error = false;
    for (idx, step) in steps.iter().enumerate() {
        // Per-step `step_start` so the dashboard can highlight the active row.
        let _ = ws_tx.send(json!({
            "type": "plan_event",
            "id": id,
            "kind": "step_start",
            "data": { "step": idx, "spec": step },
        }));

        // Least-privilege: a read-only enrollment may run only read MCP tools —
        // never a mutating tool and never a (side-effecting) local action. An
        // action step has no "tool" key, so it is blocked here too.
        if read_only {
            let allowed = step
                .get("tool")
                .and_then(Value::as_str)
                .map(crate::tool_policy::is_read_only)
                .unwrap_or(false);
            if !allowed {
                let _ = ws_tx.send(json!({
                    "type": "plan_event",
                    "id": id,
                    "kind": "step_done",
                    "data": {
                        "step": idx,
                        "ok": false,
                        "error": "blocked: remote console is read-only (set up via `gng remote enable --read-only`)",
                    },
                }));
                any_error = true;
                continue;
            }
        }

        if let Some(tool) = step.get("tool").and_then(Value::as_str) {
            let args = step.get("args").cloned().unwrap_or_else(|| json!({}));
            match mcp.dispatch_raw_tool(tool, &args).await {
                Ok(raw) => {
                    for chunk in chunk_string(&raw, OUTPUT_CHUNK_BYTES) {
                        let _ = ws_tx.send(json!({
                            "type": "plan_event",
                            "id": id,
                            "kind": "output",
                            "data": { "step": idx, "chunk": chunk },
                        }));
                    }
                    let _ = ws_tx.send(json!({
                        "type": "plan_event",
                        "id": id,
                        "kind": "step_done",
                        "data": { "step": idx, "ok": true },
                    }));
                }
                Err(e) => {
                    any_error = true;
                    let _ = ws_tx.send(json!({
                        "type": "plan_event",
                        "id": id,
                        "kind": "step_done",
                        "data": { "step": idx, "ok": false, "error": e },
                    }));
                }
            }
        } else if let Some(name) = step.get("action").and_then(Value::as_str) {
            // Reuse the actions runner — it emits its own `action_event`
            // frames, but the dashboard's plan view also wants `plan_event`
            // boundaries. We translate by running `run_action` on a side
            // channel and forwarding chunks as `plan_event`s.
            let (proxy_tx, mut proxy_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
            let project_root_for_action = project_root.clone();
            let name_for_action = name.to_string();
            let action_id = format!("{}-step-{}", id, idx);
            let forwarder = tokio::spawn(async move {
                crate::remote::actions::run_action(
                    &project_root_for_action,
                    &name_for_action,
                    proxy_tx,
                    action_id,
                )
                .await;
            });

            let mut ok = true;
            while let Some(frame) = proxy_rx.recv().await {
                let kind = frame.get("kind").and_then(Value::as_str).unwrap_or("");
                let data = frame.get("data").cloned().unwrap_or_else(|| json!({}));
                match kind {
                    "output" => {
                        let _ = ws_tx.send(json!({
                            "type": "plan_event",
                            "id": id,
                            "kind": "output",
                            "data": {
                                "step": idx,
                                "stream": data.get("stream").cloned().unwrap_or_else(|| json!("stdout")),
                                "chunk": data.get("chunk").cloned().unwrap_or_else(|| json!("")),
                            },
                        }));
                    }
                    "done" => {
                        // `code != 0` or any reported `error` field flips this step to failed.
                        let exit_code = data.get("code").and_then(Value::as_i64).unwrap_or(0);
                        let timed_out = data
                            .get("timed_out")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let err = data.get("error").and_then(Value::as_str).map(String::from);
                        if exit_code != 0 || timed_out || err.is_some() {
                            ok = false;
                            any_error = true;
                        }
                        let _ = ws_tx.send(json!({
                            "type": "plan_event",
                            "id": id,
                            "kind": "step_done",
                            "data": {
                                "step": idx,
                                "ok": ok,
                                "code": exit_code,
                                "timed_out": timed_out,
                                "error": err,
                            },
                        }));
                    }
                    // `started` doesn't have a 1:1 plan_event — skip.
                    _ => {}
                }
            }
            // Tidy up the spawn handle so a never-firing actions runner can't
            // leak threads on shutdown.
            let _ = forwarder.await;
        } else {
            any_error = true;
            let _ = ws_tx.send(json!({
                "type": "plan_event",
                "id": id,
                "kind": "step_done",
                "data": {
                    "step": idx,
                    "ok": false,
                    "error": "plan step must be {tool, args} or {action} — refusing raw shell"
                },
            }));
        }
    }

    let _ = ws_tx.send(json!({
        "type": "plan_event",
        "id": id,
        "kind": "done",
        "data": { "ok": !any_error, "steps": steps.len() },
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Value>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(v) = rx.try_recv() {
            out.push(v);
        }
        out
    }

    fn step_errors_containing<'a>(frames: &'a [Value], needle: &str) -> Vec<&'a Value> {
        frames
            .iter()
            .filter(|f| {
                f.get("kind").and_then(Value::as_str) == Some("step_done")
                    && f.get("data")
                        .and_then(|d| d.get("error"))
                        .and_then(Value::as_str)
                        .map(|e| e.contains(needle))
                        .unwrap_or(false)
            })
            .collect()
    }

    #[tokio::test]
    async fn run_plan_read_only_blocks_mutating_and_actions() {
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let mcp = std::sync::Arc::new(crate::mcp::McpServer::new(
            crate::backend::Store::Cozo(cozo),
            std::env::temp_dir(),
        ));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let steps = vec![
            json!({ "tool": "code_apply_batch", "args": { "edits": [] } }),
            json!({ "action": "anything" }),
            // code_overview returns Ok even on an empty store, so it exercises the allow path
            json!({ "tool": "code_overview", "args": {} }),
        ];
        run_plan(mcp, tx, "p1".to_string(), steps, true).await;
        let frames = drain(&mut rx).await;
        assert_eq!(
            step_errors_containing(&frames, "read-only").len(),
            2,
            "mutating tool + action must be blocked in read-only mode: {frames:?}"
        );
        assert!(
            frames.iter().any(
                |f| f.get("kind").and_then(Value::as_str) == Some("step_done")
                    && f.get("data")
                        .and_then(|d| d.get("ok"))
                        .and_then(Value::as_bool)
                        == Some(true)
            ),
            "read tool must run in read-only mode: {frames:?}"
        );
    }

    #[tokio::test]
    async fn task_dispatcher_blocks_non_read_tools() {
        use crate::code_mode::ToolDispatcher;
        // The remote task path runs the same sandbox as gng_run; the read-only
        // gate must apply here too. The gate returns before block_on, so a
        // mutating tool is refused without dispatching.
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let mcp = std::sync::Arc::new(crate::mcp::McpServer::new(
            crate::backend::Store::Cozo(cozo),
            std::env::temp_dir(),
        ));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let dispatcher = TaskDispatcher {
            mcp,
            runtime: tokio::runtime::Handle::current(),
            ws_tx: tx,
            id: "test-task".to_string(),
            cancel: CancelHandle::new(),
            step_count: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            max_steps: 10,
        };
        let err = dispatcher
            .dispatch_blocking("code_apply_batch", "{}")
            .expect_err("a mutating tool must be refused on the remote task path");
        assert!(
            err.contains("code-mode is read-only"),
            "expected the read-only gate message, got: {err}"
        );
    }

    #[test]
    fn chunk_string_handles_small_input() {
        let chunks = chunk_string("hello", 8 * 1024);
        assert_eq!(chunks, vec!["hello".to_string()]);
    }

    #[test]
    fn chunk_string_splits_on_char_boundary() {
        // Build a string that's just over 4 bytes (the chunk size we'll use
        // here) AND contains a multi-byte char straddling the boundary. Use
        // "héllo" — `é` is 2 bytes (U+00E9 → 0xC3 0xA9).
        let s = "héllo";
        // bytes: h(1) é(2) l(1) l(1) o(1) = 6
        let chunks = chunk_string(s, 3);
        // Joining the chunks must reproduce the original string; no chunk
        // may contain an invalid UTF-8 sequence.
        let joined: String = chunks.join("");
        assert_eq!(joined, s);
        for c in &chunks {
            assert!(std::str::from_utf8(c.as_bytes()).is_ok());
        }
    }

    #[test]
    fn wrap_intent_detects_js() {
        let js = "return gng.code.overview();";
        let wrapped = wrap_intent(js);
        assert_eq!(wrapped.trim(), js);
    }

    #[test]
    fn wrap_intent_falls_back_to_probe() {
        let intent = "tell me about this project";
        let wrapped = wrap_intent(intent);
        assert!(wrapped.contains("gng.code.overview()"));
        assert!(wrapped.contains("globalThis.intent"));
        // Intent must be embedded as a valid JSON string so it survives
        // unusual characters.
        assert!(wrapped.contains("tell me about this project"));
    }

    #[test]
    fn cancel_registry_round_trip() {
        let handle = install("test-task-1");
        assert!(!handle.is_cancelled());
        cancel("test-task-1");
        assert!(handle.is_cancelled());
        remove("test-task-1");
        // After removal a second cancel is a silent no-op (no panic).
        cancel("test-task-1");
    }
}
