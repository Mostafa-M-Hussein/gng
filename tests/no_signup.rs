//! Signing up is optional: a fresh machine with no license key can run gng.

mod common;

use common::{Harness, RESPONSE};
use serde_json::json;

fn unactivated() -> Harness {
    let h = Harness::new();
    std::fs::remove_file(h.home().join(".gng").join("license.json")).expect("drop license");
    h
}

#[test]
fn mcp_serves_tools_without_a_key_and_does_not_ask_for_one() {
    let h = unactivated();
    let mut s = h.session_with_env(&[
        ("GL_NO_SUPERVISE", "1"),
        ("GL_NO_DAEMON", "1"),
        ("GNG_NO_TELEMETRY", "1"),
    ]);
    s.handshake();
    s.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "code_overview", "arguments": {} }
    }));

    let reply = s.response(2, RESPONSE);
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("text result");
    assert!(!text.contains("license key"), "got {text}");
    assert!(!text.contains("signup"), "got {text}");
}

#[test]
fn gated_commands_run_without_a_key() {
    let h = unactivated();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_gng"))
        .args(["stats"])
        .current_dir(h.project())
        .env("HOME", h.home())
        .env("GNG_NO_TELEMETRY", "1")
        .output()
        .expect("run gng stats");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("Activation required"), "got {stderr}");
    assert!(out.status.success(), "got {stderr}");
}
