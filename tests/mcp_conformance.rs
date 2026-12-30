//! Conformance: does the server speak the protocol correctly on the wire?
//!
//! The unit tests cover the helpers in isolation. Only this catches the things
//! that break a client for real — a method answered with the wrong shape, a
//! response that never arrives, non-JSON on stdout, an id answered twice.

mod common;

use common::{Harness, RESPONSE};
use serde_json::json;
use std::time::Duration;

#[test]
fn the_handshake_advertises_what_the_server_can_do() {
    let h = Harness::new();
    let mut s = h.direct_session();
    let result = s.handshake()["result"].clone();

    assert!(result["protocolVersion"].is_string(), "got {result}");
    assert!(result["capabilities"]["tools"].is_object(), "got {result}");
    assert!(
        result["capabilities"]["logging"].is_object(),
        "we emit notifications/message, so logging has to be declared: {result}"
    );
    assert_eq!(result["serverInfo"]["name"], "ganglia");
}

#[test]
fn ping_is_answered() {
    // Clients use ping as a liveness probe. An error here is how a healthy
    // server gets declared dead.
    let h = Harness::new();
    let mut s = h.direct_session();
    s.handshake();
    s.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));

    let r = s.response(2, RESPONSE);
    assert!(r.get("error").is_none(), "ping must not error: {r}");
    assert_eq!(r["result"], json!({}));
}

#[test]
fn an_unimplemented_method_is_method_not_found() {
    let h = Harness::new();
    let mut s = h.direct_session();
    s.handshake();
    s.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "prompts/list" }));

    let r = s.response(2, RESPONSE);
    assert_eq!(
        r["error"]["code"], -32601,
        "clients read -32601 as 'feature absent'; -32603 reads as a broken server: {r}"
    );
}

#[test]
fn tools_are_listed() {
    let h = Harness::new();
    let mut s = h.direct_session();
    s.handshake();
    s.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));

    let r = s.response(2, RESPONSE);
    let tools = r["result"]["tools"].as_array().expect("tools array");
    assert!(!tools.is_empty());
    assert!(
        tools
            .iter()
            .all(|t| t["name"].is_string() && t["inputSchema"].is_object())
    );
}

#[test]
fn a_tool_that_ran_and_failed_is_a_result_not_an_error() {
    let h = Harness::new();
    let mut s = h.direct_session();
    s.handshake();
    // code_get without its required argument: the tool runs and reports why.
    s.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "code_get", "arguments": {} }
    }));

    let r = s.response(2, RESPONSE);
    assert!(
        r.get("error").is_none(),
        "a tool that ran and failed must not surface as an MCP error: {r}"
    );
    assert_eq!(r["result"]["isError"], true, "got {r}");
    assert_eq!(r["result"]["content"][0]["type"], "text");
}

#[test]
fn a_call_that_could_never_work_is_invalid_params() {
    let h = Harness::new();
    let mut s = h.direct_session();
    s.handshake();

    s.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "code_not_a_real_tool", "arguments": {} }
    }));
    let unknown = s.response(2, RESPONSE);
    assert_eq!(unknown["error"]["code"], -32602, "unknown tool: {unknown}");

    s.send(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {} }));
    let nameless = s.response(3, RESPONSE);
    assert_eq!(
        nameless["error"]["code"], -32602,
        "no tool name: {nameless}"
    );
}

#[test]
fn notifications_and_junk_do_not_derail_the_stream() {
    let h = Harness::new();
    let mut s = h.direct_session();
    s.handshake();

    s.send(json!({
        "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": { "requestId": 999 }
    }));
    s.send_raw("this is not json at all");
    s.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));

    // JSON-RPC answers a malformed line with a parse error carrying a null id.
    // It is produced concurrently with everything else, so wait for it rather
    // than assuming it landed first.
    let parse_error = s.wait_for(|v| v["error"]["code"] == json!(-32700), RESPONSE);
    assert_eq!(
        parse_error["id"],
        json!(null),
        "a parse error has no id to answer"
    );

    let r = s.response(2, RESPONSE);
    assert_eq!(
        r["result"],
        json!({}),
        "server must survive junk on stdin: {r}"
    );

    // Both later lines have been answered, so a reply to the notification sent
    // before them would have arrived by now. Nothing else should be pending.
    std::thread::sleep(Duration::from_millis(250));
    s.drain();
    let stray = s.stray_responses();
    assert!(
        stray.is_empty(),
        "a notification must not be answered: {stray:?}"
    );
    assert!(
        s.seen.iter().all(|v| v.get("__garbage").is_none()),
        "non-JSON on stdout corrupts the stream: {:?}",
        s.seen
    );
}

#[test]
fn every_id_gets_exactly_one_response() {
    // The invariant the whole transport rests on.
    let h = Harness::new();
    let mut s = h.direct_session();
    s.handshake();

    let ids: Vec<i64> = (10..20).collect();
    for id in &ids {
        s.send(json!({ "jsonrpc": "2.0", "id": id, "method": "ping" }));
    }
    for id in &ids {
        assert_eq!(s.response(*id, RESPONSE)["result"], json!({}), "id {id}");
    }

    let stray = s.stray_responses();
    assert!(
        stray.is_empty(),
        "an id was answered more than once: {stray:?}"
    );
}
