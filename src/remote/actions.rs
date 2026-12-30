//! Project-viewport Phase 2 — whitelisted action runner.
//!
//! Reads `<project_root>/.gng/actions.json` (owner-curated), validates the
//! list, and runs one named action via `sh -c` when the dashboard asks for it.
//! Streams `action_event` frames onto the shared MPSC channel that
//! `agent::connect_and_serve` already pumps onto the WSS.
//!
//! ## Security contract (mirrors `PROJECT_VIEWPORT_PHASE2_DESIGN.md` §"Security model")
//!
//! - The action list lives on the user's own machine. The relay never injects
//!   commands — it can only ask the agent to run a name that's already in the
//!   list.
//! - We re-read the actions file on every `run_action` call so a "trusted at
//!   the time of `actions_list`, malicious by the time of `action_request`"
//!   race is impossible. The list we render to the dashboard and the list we
//!   validate against are both pulled from disk.
//! - File ≤ 64 KB, ≤ 50 actions, name regex `^[a-zA-Z0-9_-]{1,32}$`, command
//!   ≤ 4096 chars. These caps are deliberate — nobody needs a 100 KB
//!   actions.json or a name with shell metacharacters.
//! - Stdin is /dev/null. Stdout + stderr are piped, chunked at 8 KB, UTF-8
//!   lossy. 120s wall-clock timeout — same as the `exec` path.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

/// Hard cap on the size of `.gng/actions.json` we'll parse. Larger files are
/// almost certainly a mistake or an attack vector.
const MAX_ACTIONS_FILE_BYTES: u64 = 64 * 1024;
/// Hard cap on the number of actions we'll honour.
const MAX_ACTIONS: usize = 50;
/// Hard cap on the length of any single command.
const MAX_COMMAND_CHARS: usize = 4096;
/// Stream chunk size — matches the exec path so the dashboard sees uniform
/// frames regardless of which subsystem produced them.
const CHUNK_SIZE: usize = 8 * 1024;
/// Wall-clock cap on a single action run. Matches `EXEC_TIMEOUT` in `agent`.
const ACTION_TIMEOUT: Duration = Duration::from_secs(120);

/// One action as declared in `.gng/actions.json`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ActionDef {
    /// Display + lookup key. Must match `NAME_RE`.
    pub name: String,
    /// `sh -c` command. We don't parse it — the user owns it.
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Hint for the dashboard to render a confirmation step. We pass it
    /// through verbatim — the agent doesn't gate on it (the dashboard does),
    /// because a sufficiently-suspicious user can already inspect the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub danger: Option<bool>,
}

/// Errors a parser/runner can produce. Kept narrow so the calling site can
/// emit a meaningful `action_event { kind: "done", data: { error: "..." } }`
/// frame.
fn name_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^[a-zA-Z0-9_-]{1,32}$").expect("static regex"))
}

/// Resolve the actions file path under a project root.
fn actions_path(project_root: &Path) -> PathBuf {
    project_root.join(".gng").join("actions.json")
}

/// Read + validate `<project_root>/.gng/actions.json`. Returns the parsed list
/// or a human-readable error suitable for surfacing in a `done` event.
///
/// Missing file is NOT an error — we return an empty list. That's the
/// "this project hasn't opted in" case, which the dashboard renders as
/// "no actions configured" rather than "fetch failed".
pub fn read_actions(project_root: &Path) -> Result<Vec<ActionDef>, String> {
    let path = actions_path(project_root);

    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("stat {}: {}", path.display(), e)),
    };

    if meta.len() > MAX_ACTIONS_FILE_BYTES {
        return Err(format!(
            "{}: {} bytes exceeds limit of {} bytes",
            path.display(),
            meta.len(),
            MAX_ACTIONS_FILE_BYTES
        ));
    }

    let body =
        std::fs::read_to_string(&path).map_err(|e| format!("read {}: {}", path.display(), e))?;

    let raw: Vec<ActionDef> =
        serde_json::from_str(&body).map_err(|e| format!("parse {}: {}", path.display(), e))?;

    if raw.len() > MAX_ACTIONS {
        return Err(format!(
            "{}: {} actions exceeds limit of {}",
            path.display(),
            raw.len(),
            MAX_ACTIONS
        ));
    }

    // Validate every entry before returning. Reject the whole file rather
    // than silently filtering, so the user sees a clear error and fixes
    // their file instead of wondering why an action vanished.
    let re = name_re();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for action in &raw {
        if !re.is_match(&action.name) {
            return Err(format!(
                "invalid action name {:?} (must match {})",
                action.name,
                re.as_str()
            ));
        }
        if !seen.insert(&action.name) {
            return Err(format!("duplicate action name {:?}", action.name));
        }
        if action.command.is_empty() {
            return Err(format!("action {:?}: empty command", action.name));
        }
        if action.command.chars().count() > MAX_COMMAND_CHARS {
            return Err(format!(
                "action {:?}: command exceeds {} chars",
                action.name, MAX_COMMAND_CHARS
            ));
        }
    }

    Ok(raw)
}

/// Build an `actions_response` frame body suitable for sending over WSS.
pub fn actions_response_frame(id: &str, actions: &[ActionDef]) -> serde_json::Value {
    serde_json::json!({
        "type": "actions_response",
        "id": id,
        "actions": actions,
    })
}

/// Run a single named action. Streams `action_event` frames into `ws_tx`.
///
/// On unknown name (or invalid actions file) we emit a single
/// `action_event { kind: "done", data: { error: "..." } }` and return — the
/// dashboard treats this as a soft failure and shows the message.
pub async fn run_action(
    project_root: &Path,
    name: &str,
    ws_tx: UnboundedSender<serde_json::Value>,
    id: String,
) {
    // Re-read on every invocation — never trust a stale cache. The list the
    // dashboard sees and the list we validate against MUST come from the same
    // read on disk.
    let actions = match read_actions(project_root) {
        Ok(a) => a,
        Err(e) => {
            let _ = ws_tx.send(serde_json::json!({
                "type": "action_event",
                "id": id,
                "kind": "done",
                "data": { "error": format!("actions.json: {}", e) },
            }));
            return;
        }
    };

    let action = match actions.iter().find(|a| a.name == name) {
        Some(a) => a.clone(),
        None => {
            let _ = ws_tx.send(serde_json::json!({
                "type": "action_event",
                "id": id,
                "kind": "done",
                "data": { "error": "unknown action" },
            }));
            return;
        }
    };

    // `started` frame so the dashboard can flip the row into a "running" state
    // before the first chunk arrives (which can be seconds later for long
    // builds).
    let _ = ws_tx.send(serde_json::json!({
        "type": "action_event",
        "id": id,
        "kind": "started",
        "data": { "name": action.name },
    }));

    let mut child = match Command::new("sh")
        .arg("-c")
        .arg(&action.command)
        .current_dir(project_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let _ = ws_tx.send(serde_json::json!({
                "type": "action_event",
                "id": id,
                "kind": "done",
                "data": { "error": format!("spawn failed: {}", e), "code": 127 },
            }));
            return;
        }
    };

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();

    // Send a single `output` frame per chunk so the WS sees consistent shapes;
    // the dashboard concatenates by `stream` field client-side.
    let tx_for_chunks = ws_tx.clone();
    let id_for_chunks = id.clone();

    let drain = async move {
        let mut stdout_done = stdout.is_none();
        let mut stderr_done = stderr.is_none();
        loop {
            tokio::select! {
                n = read_chunk(stdout.as_mut()), if !stdout_done => {
                    match n {
                        Some(chunk) if !chunk.is_empty() => {
                            let _ = tx_for_chunks.send(serde_json::json!({
                                "type": "action_event",
                                "id": id_for_chunks,
                                "kind": "output",
                                "data": { "stream": "stdout", "chunk": chunk },
                            }));
                        }
                        _ => { stdout_done = true; }
                    }
                }
                n = read_chunk(stderr.as_mut()), if !stderr_done => {
                    match n {
                        Some(chunk) if !chunk.is_empty() => {
                            let _ = tx_for_chunks.send(serde_json::json!({
                                "type": "action_event",
                                "id": id_for_chunks,
                                "kind": "output",
                                "data": { "stream": "stderr", "chunk": chunk },
                            }));
                        }
                        _ => { stderr_done = true; }
                    }
                }
                else => break,
            }
            if stdout_done && stderr_done {
                break;
            }
        }
    };

    let timeout_result = tokio::time::timeout(ACTION_TIMEOUT, drain).await;

    let (code, timed_out) = match timeout_result {
        Ok(()) => match child.wait().await {
            Ok(status) => (status.code().unwrap_or(-1), false),
            Err(_) => (-1, false),
        },
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            (-1, true)
        }
    };

    let _ = ws_tx.send(serde_json::json!({
        "type": "action_event",
        "id": id,
        "kind": "done",
        "data": { "code": code, "timed_out": timed_out },
    }));
}

async fn read_chunk<R: AsyncReadExt + Unpin>(reader: Option<&mut R>) -> Option<String> {
    let r = reader?;
    let mut buf = vec![0u8; CHUNK_SIZE];
    match r.read(&mut buf).await {
        Ok(0) => None,
        Ok(n) => {
            buf.truncate(n);
            Some(String::from_utf8_lossy(&buf).into_owned())
        }
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Helper to write `.gng/actions.json` under a fresh tempdir.
    fn fixture(body: &str) -> TempDir {
        let dir = TempDir::new().expect("tempdir");
        let gng = dir.path().join(".gng");
        fs::create_dir_all(&gng).expect("mkdir .gng");
        fs::write(gng.join("actions.json"), body).expect("write actions.json");
        dir
    }

    #[test]
    fn happy_path_parses_full_action() {
        let dir = fixture(
            r#"[
            { "name": "build", "command": "cargo build", "description": "Build", "danger": false },
            { "name": "test", "command": "cargo test" }
        ]"#,
        );
        let actions = read_actions(dir.path()).expect("parse ok");
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].name, "build");
        assert_eq!(actions[0].command, "cargo build");
        assert_eq!(actions[0].description.as_deref(), Some("Build"));
        assert_eq!(actions[0].danger, Some(false));
        assert_eq!(actions[1].description, None);
        assert_eq!(actions[1].danger, None);
    }

    #[test]
    fn missing_file_returns_empty_list() {
        let dir = TempDir::new().expect("tempdir");
        // No .gng/actions.json at all — must be a clean empty list, not an
        // error, so the dashboard can render "no actions configured".
        let actions = read_actions(dir.path()).expect("missing file is OK");
        assert!(actions.is_empty());
    }

    #[test]
    fn oversized_file_is_rejected() {
        // Build a file that's > 64 KB worth of valid-looking JSON. Padding
        // with whitespace inside the array keeps it parseable but pushes
        // total size past the cap.
        let mut body = String::from("[ {\"name\": \"a\", \"command\": \"echo a\"} ");
        body.push_str(&" ".repeat(64 * 1024 + 10));
        body.push(']');
        let dir = fixture(&body);
        let err = read_actions(dir.path()).expect_err("must reject oversized");
        assert!(
            err.contains("exceeds limit"),
            "expected size error, got: {}",
            err
        );
    }

    #[test]
    fn malformed_json_is_rejected() {
        let dir = fixture("[ this isn't valid JSON ]");
        let err = read_actions(dir.path()).expect_err("must reject malformed");
        assert!(err.contains("parse"), "expected parse error, got: {}", err);
    }

    #[test]
    fn name_regex_violation_is_rejected() {
        // Space in the name → must fail the regex check.
        let dir = fixture(r#"[ { "name": "bad name", "command": "echo" } ]"#);
        let err = read_actions(dir.path()).expect_err("must reject bad name");
        assert!(
            err.contains("invalid action name"),
            "expected regex error, got: {}",
            err
        );

        // Empty name — also reject.
        let dir2 = fixture(r#"[ { "name": "", "command": "echo" } ]"#);
        let err2 = read_actions(dir2.path()).expect_err("must reject empty name");
        assert!(err2.contains("invalid action name"));

        // Shell metacharacter — also reject.
        let dir3 = fixture(r#"[ { "name": "bad;name", "command": "echo" } ]"#);
        let err3 = read_actions(dir3.path()).expect_err("must reject metachar");
        assert!(err3.contains("invalid action name"));

        // Too long — 33 chars > 32-char regex cap.
        let long = "a".repeat(33);
        let body = format!(r#"[ {{ "name": "{}", "command": "echo" }} ]"#, long);
        let dir4 = fixture(&body);
        let err4 = read_actions(dir4.path()).expect_err("must reject too long");
        assert!(err4.contains("invalid action name"));
    }

    #[test]
    fn too_many_actions_is_rejected() {
        let mut entries = Vec::new();
        for i in 0..(MAX_ACTIONS + 1) {
            entries.push(format!(r#"{{"name":"a{}","command":"echo {}"}}"#, i, i));
        }
        let body = format!("[{}]", entries.join(","));
        let dir = fixture(&body);
        let err = read_actions(dir.path()).expect_err("must reject too many");
        assert!(err.contains("exceeds limit of 50"));
    }

    #[test]
    fn duplicate_name_is_rejected() {
        let body = r#"[
            { "name": "build", "command": "echo 1" },
            { "name": "build", "command": "echo 2" }
        ]"#;
        let dir = fixture(body);
        let err = read_actions(dir.path()).expect_err("must reject dupes");
        assert!(err.contains("duplicate"));
    }

    #[test]
    fn empty_command_is_rejected() {
        let body = r#"[ { "name": "ok", "command": "" } ]"#;
        let dir = fixture(body);
        let err = read_actions(dir.path()).expect_err("must reject empty cmd");
        assert!(err.contains("empty command"));
    }

    #[test]
    fn oversized_command_is_rejected() {
        let cmd = format!("echo {}", "x".repeat(MAX_COMMAND_CHARS));
        let body = format!(r#"[ {{ "name": "a", "command": "{}" }} ]"#, cmd);
        let dir = fixture(&body);
        let err = read_actions(dir.path()).expect_err("must reject oversized cmd");
        assert!(err.contains("command exceeds"));
    }

    #[test]
    fn actions_response_frame_shape() {
        let actions = vec![ActionDef {
            name: "build".to_string(),
            command: "cargo build".to_string(),
            description: Some("Build".to_string()),
            danger: None,
        }];
        let frame = actions_response_frame("req-1", &actions);
        assert_eq!(frame["type"], "actions_response");
        assert_eq!(frame["id"], "req-1");
        assert!(frame["actions"].is_array());
        assert_eq!(frame["actions"][0]["name"], "build");
        // `danger` omitted when None — keeps the wire payload tight.
        assert!(frame["actions"][0].get("danger").is_none());
    }
}
