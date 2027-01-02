//! A tool reply carries that tool's answer and no advert for another tool.

mod common;

use common::{Harness, RESPONSE, Session};
use serde_json::{Value, json};

fn call(s: &mut Session, id: i64, name: &str, arguments: Value) -> String {
    s.send(json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    }));
    let reply = s.response(id, RESPONSE);
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text in {reply}"))
        .to_string()
}

fn session(h: &Harness) -> Session {
    let mut s = h.session_with_env(&[
        ("GL_NO_SUPERVISE", "1"),
        ("GL_NO_DAEMON", "1"),
        ("GNG_NO_TELEMETRY", "1"),
    ]);
    s.handshake();
    s
}

#[test]
fn a_project_never_scanned_gets_no_scan_nudge() {
    let h = Harness::new();
    let mut s = session(&h);
    let text = call(&mut s, 2, "code_files", json!({}));
    assert!(!text.contains("code_deadgame"), "{text}");
}

#[test]
fn saved_findings_are_not_appended_to_other_replies() {
    let h = Harness::new();
    let dir = h.project().join(".gng");
    std::fs::create_dir_all(&dir).expect("state dir");
    let saved = json!({
        "findings": [{
            "id": 1, "kind": "dead_code", "symbol": "orphan", "file": "lib.rs",
            "detail": "0 callers", "severity": "medium", "dismissed": false
        }],
        "next_id": 1,
        "scanned_at": 0
    });
    std::fs::write(dir.join("deadgame.json"), saved.to_string()).expect("findings");
    let mut s = session(&h);
    let shown = call(&mut s, 2, "code_deadgame", json!({ "action": "show" }));
    assert!(shown.contains("orphan"), "setup: {shown}");
    let text = call(&mut s, 3, "code_files", json!({}));
    assert!(!text.contains("code_deadgame"), "{text}");
}
