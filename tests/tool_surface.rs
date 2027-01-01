//! By default only the tools people use are listed; everything is one setting away.

mod common;

use common::{Harness, RESPONSE};
use serde_json::{Value, json};

fn list(extra: &[(&str, &str)]) -> Vec<String> {
    let h = Harness::new();
    let mut env = vec![
        ("GL_NO_SUPERVISE", "1"),
        ("GL_NO_DAEMON", "1"),
        ("GNG_NO_TELEMETRY", "1"),
    ];
    env.extend_from_slice(extra);
    let mut s = h.session_with_env(&env);
    s.handshake();
    s.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
    let reply: Value = s.response(2, RESPONSE);
    let mut names: Vec<String> = reply["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|t| t["name"].as_str().expect("name").to_string())
        .collect();
    names.sort();
    names
}

#[test]
fn the_default_list_is_the_most_used_tools_plus_what_the_hooks_point_to() {
    assert_eq!(
        list(&[]),
        [
            "code_apply_batch",
            "code_build",
            "code_callers",
            "code_changelog",
            "code_diff_context",
            "code_exec",
            "code_files",
            "code_get",
            "code_grep",
            "code_lint",
            "code_memory",
            "code_overview",
            "code_search",
            "code_test",
            "code_toc",
            "gng_run",
        ]
    );
}

#[test]
fn full_surface_can_be_turned_back_on() {
    let names = list(&[("GL_TOOL_SURFACE", "full")]);
    assert!(names.len() > 100, "got {}", names.len());
    assert!(names.iter().any(|n| n == "code_impact"));
}
