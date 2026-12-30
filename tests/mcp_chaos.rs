//! Chaos: does the server keep speaking the protocol while things are being
//! broken underneath it?
//!
//! The invariant under test is the one a client actually depends on: every id
//! gets exactly one response, and the session survives. A daemon dying, a
//! second editor window opening, a tool still running when the process it runs
//! in disappears — none of those are allowed to end the conversation.

mod common;

use common::{
    Harness, RESPONSE, kill, pid_alive, wait_for_child, wait_until_gone, wait_until_stopped,
};
use serde_json::json;
use std::time::{Duration, Instant};

/// Restarting a daemon means spawning a process and re-indexing, so give it
/// noticeably longer than an ordinary call.
const RECOVERY: Duration = Duration::from_secs(90);

/// Wait until a daemon other than `old` owns the socket.
fn wait_for_replacement(h: &Harness, old: i32, wait: Duration) -> i32 {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if let Some(pid) = h
            .daemon_pids()
            .into_iter()
            .find(|&p| p != old && pid_alive(p))
        {
            return pid;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("no replacement daemon appeared within {wait:?} (old was {old})");
}

#[test]
fn a_session_survives_the_daemon_being_killed() {
    let h = Harness::new();
    let mut s = h.proxied_session();
    s.handshake();

    let original = h.wait_for_daemon(RECOVERY);
    kill(original, libc::SIGKILL);

    // The proxy notices the socket close, restarts the daemon and replays the
    // handshake into it before letting traffic through again.
    let replacement = wait_for_replacement(&h, original, RECOVERY);
    assert_ne!(replacement, original);

    s.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
    let r = s.response(2, RECOVERY);
    assert_eq!(
        r["result"],
        json!({}),
        "the session must outlive the daemon that was serving it: {r}"
    );
}

#[test]
fn a_call_in_flight_when_the_daemon_dies_is_still_answered() {
    // Losing the daemon must not lose the id. A client that never hears back
    // waits forever; one that is told the call was interrupted can retry.
    let h = Harness::new();
    let mut s = h.proxied_session();
    s.handshake();

    let daemon = h.wait_for_daemon(RECOVERY);
    s.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "code_exec", "arguments": { "cmd": "sleep 20", "timeout": 60 } }
    }));

    std::thread::sleep(Duration::from_secs(2));
    kill(daemon, libc::SIGKILL);

    let r = s.response(2, RECOVERY);
    assert!(
        r.get("error").is_some() || r.get("result").is_some(),
        "an in-flight id must be resolved one way or the other: {r}"
    );
    if let Some(err) = r.get("error") {
        assert_eq!(
            err["code"], -32000,
            "an interrupted call should say so, so the caller knows to retry: {r}"
        );
    }
}

#[test]
fn two_windows_on_one_project_both_keep_working() {
    // Two editors, one project, one .gng/gng.pid between them. Neither session
    // may be disturbed by the other starting.
    //
    // Startup used to SIGTERM whatever pid it found in that file. That code was
    // in fact unreachable — run_mcp writes the current pid before
    // MCPServer::run ever reads it, so it always found itself — but the file is
    // still shared, and the PreToolUse hooks now read it to decide whether
    // denying the native tools is safe. This pins the invariant that matters.
    let h = Harness::new();
    let mut first = h.direct_session();
    first.handshake();
    let first_pid = first.pid();

    let mut second = h.direct_session();
    second.handshake();

    assert!(
        pid_alive(first_pid),
        "the first session's server died when a second one started"
    );

    first.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
    let r = first.response(2, RESPONSE);
    assert_eq!(
        r["result"],
        json!({}),
        "the first session must keep working: {r}"
    );

    second.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
    let r = second.response(2, RESPONSE);
    assert_eq!(r["result"], json!({}), "and so must the second: {r}");
}

#[test]
fn a_wedged_daemon_does_not_hang_the_session() {
    // A stopped daemon still holds its socket, so it passes every liveness check
    // we have: connect() succeeds and auto_start_daemon declines to replace it.
    // The proxy has to notice that nothing is coming back, kill it, and start
    // over — otherwise the call never returns and the session is gone.
    let h = Harness::new();
    let mut s = h.impatient_proxied_session();
    s.handshake();

    let daemon = h.wait_for_daemon(RECOVERY);
    kill(daemon, libc::SIGSTOP);
    // SIGSTOP is asynchronous; without this the daemon may still answer the
    // ping below and the test wedges nothing.
    wait_until_stopped(daemon, Duration::from_secs(10));

    s.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
    let r = s.response(2, RECOVERY);
    kill(daemon, libc::SIGCONT); // never leave a stopped process behind

    assert!(
        r.get("result").is_some() || r.get("error").is_some(),
        "a wedged daemon must be detected and replaced, not waited on: {r}"
    );
    // The proxy SIGKILLs it before reconnecting; signal delivery is
    // asynchronous, so wait for the exit rather than racing it. If the proxy
    // never killed it, this panics — which is the assertion that matters,
    // because a surviving daemon still owns the socket and would be
    // reconnected to forever.
    wait_until_gone(daemon, Duration::from_secs(15));
}

#[test]
fn a_session_survives_its_bridge_being_restarted() {
    // The supervisor exists to make the bridge replaceable without the client
    // noticing: the child inherits the client's pipe, so a new one picks the
    // conversation straight back up.
    //
    // This is also what makes it safe for the proxy to fail rather than exit
    // zero when it runs out of daemon restarts. Exiting zero reads as "we are
    // finished" and the supervisor breaks its loop, closing the pipe for good;
    // failing gets us replaced, which is what the client wants.
    let h = Harness::new();
    let mut s = h.supervised_session();
    s.handshake();

    let bridge = wait_for_child(s.pid(), RECOVERY);
    kill(bridge, libc::SIGKILL);
    // SIGKILL is asynchronous. A bridge still reading stdin will swallow the
    // request below and die with it.
    wait_until_gone(bridge, Duration::from_secs(10));

    s.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
    let r = s.response(2, RECOVERY);
    assert_eq!(
        r["result"],
        json!({}),
        "the supervisor must replace a dead bridge without ending the session: {r}"
    );
    assert!(
        pid_alive(s.pid()),
        "the supervisor itself must still be running"
    );
}

#[test]
fn an_id_in_flight_when_the_bridge_dies_is_answered() {
    // The reason the supervisor relays the session instead of handing the
    // client's pipe to the child: with an inherited pipe it never sees the
    // bytes, so a request the dying bridge had already read was simply lost
    // and the caller waited on it forever. Losing the work is unavoidable;
    // losing the id is not.
    let h = Harness::new();
    let mut s = h.supervised_session();
    s.handshake();
    let bridge = wait_for_child(s.pid(), RECOVERY);

    s.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "code_exec", "arguments": { "cmd": "sleep 20", "timeout": 60 } }
    }));
    std::thread::sleep(Duration::from_secs(2));
    kill(bridge, libc::SIGKILL);

    let r = s.response(2, RECOVERY);
    assert!(
        r.get("error").is_some() || r.get("result").is_some(),
        "an in-flight id must be resolved rather than abandoned: {r}"
    );
    if let Some(err) = r.get("error") {
        assert_eq!(
            err["code"], -32000,
            "an interrupted call should say so, so the caller knows to retry: {r}"
        );
    }
}

#[test]
fn a_hung_ollama_does_not_wedge_the_daemon() {
    // Blocking HTTP on the runtime's own workers is how a daemon dies without
    // dying: memory save called Ollama synchronously from inside a spawned
    // request handler, and the serve runtime has four workers. Four concurrent
    // saves against an Ollama that accepts but never answers pinned all four.
    // The accept loop runs on the block_on thread, so it kept accepting — which
    // is why connect() succeeded, every liveness check passed, and nothing was
    // ever serviced.
    let blackhole = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stand-in ollama");
    let addr = blackhole.local_addr().expect("addr");
    std::thread::spawn(move || {
        for conn in blackhole.incoming() {
            // Accept and hold: never write a byte back.
            std::mem::forget(conn);
        }
    });

    let h = Harness::new();
    let url = format!("http://{addr}");
    let mut s = h.proxied_session_with_env(&[("OLLAMA_URL", &url)]);
    s.handshake();

    // Comfortably more than the four workers the serve runtime has.
    for id in 10..18 {
        s.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {
                "name": "code_memory",
                "arguments": { "action": "save", "text": format!("wedge probe {id}") }
            }
        }));
    }
    std::thread::sleep(Duration::from_secs(3));

    s.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
    let r = s.response(2, Duration::from_secs(25));
    assert_eq!(
        r["result"],
        json!({}),
        "a slow Ollama must not stop the daemon answering everything else: {r}"
    );
}

// The recurring mid-session drop: every session on a folder shares one
// daemon, build/test/lint used to pin its few runtime workers, the proxy's
// ping went unanswered and the daemon was SIGKILLed under all of them.
#[test]
fn many_sessions_building_at_once_do_not_take_the_daemon_down() {
    let h = Harness::new();
    std::fs::write(h.project().join("Makefile"), "build:\n\tsleep 8\n").unwrap();
    // One at a time: sessions spawned in the same instant race on the seeded
    // license cache in the shared temp HOME, which is not what this tests.
    let mut sessions = Vec::new();
    for _ in 0..6 {
        let mut s = h.impatient_proxied_session();
        s.handshake();
        sessions.push(s);
    }
    let daemon = h.wait_for_daemon(RECOVERY);

    for s in &mut sessions {
        s.send(json!({
            "jsonrpc": "2.0", "id": 10, "method": "tools/call",
            "params": { "name": "code_build", "arguments": {} }
        }));
    }
    std::thread::sleep(Duration::from_secs(3));

    sessions[0].send(json!({ "jsonrpc": "2.0", "id": 11, "method": "ping" }));
    let r = sessions[0].response(11, Duration::from_secs(5));
    assert_eq!(
        r["result"],
        json!({}),
        "a ping must answer while every session builds: {r}"
    );

    for (i, s) in sessions.iter_mut().enumerate() {
        let r = s.response(10, RECOVERY);
        assert!(
            r.get("result").is_some() && !r.to_string().contains("daemon restarted"),
            "session {i}'s build was cut off: {r}"
        );
    }
    assert!(pid_alive(daemon), "the shared daemon was killed");
    assert_eq!(
        h.daemon_pids(),
        vec![daemon],
        "the shared daemon was replaced"
    );
}

/// Bridges that probe quickly but only replace a daemon after a long silence
/// with no sign of life — the production rule, compressed into a test budget.
const PATIENT_PROBES: &[(&str, &str)] = &[
    ("GL_NO_SUPERVISE", "1"),
    ("GL_PROXY_STALL_SECS", "2"),
    ("GL_PROXY_PROBE_GRACE_SECS", "2"),
    ("GL_PROXY_WEDGE_SECS", "60"),
];

fn exec_call(id: i64, cmd: &str) -> serde_json::Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": "code_exec", "arguments": { "cmd": cmd, "timeout": 60 } }
    })
}

fn assert_answered_ok(r: &serde_json::Value, what: &str) {
    assert!(
        r.get("error").is_none() && r["result"]["isError"] != json!(true),
        "{what} should complete, not be interrupted: {r}"
    );
}

#[test]
fn long_blocking_calls_do_not_get_the_shared_daemon_restarted() {
    // Observed on a box with five editor sessions sharing one daemon: every
    // long call (a build, a test run, a push) failed ~40s in with "gng daemon
    // restarted", along with every other session's in-flight call. Handlers
    // that block their thread pinned the serve runtime's few workers, the
    // bridge's ping went unanswered, and the bridge SIGKILLed the daemon.
    let h = Harness::new();
    std::fs::write(h.project().join("Makefile"), "build:\n\tsleep 10\n").expect("Makefile");
    let mut busy = h.session_with_env(PATIENT_PROBES);
    busy.handshake();
    let mut other = h.session_with_env(PATIENT_PROBES);
    other.handshake();
    let daemon = h.wait_for_daemon(RECOVERY);

    // More synchronous builds than the serve runtime has workers.
    for id in 10..16 {
        busy.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": "code_build", "arguments": { "toolchain": "make", "lint": false } }
        }));
    }
    busy.send(exec_call(20, "sleep 10; echo done"));

    // Meanwhile another session keeps working, and is answered promptly.
    for id in 30..36 {
        std::thread::sleep(Duration::from_secs(1));
        let started = Instant::now();
        other.send(json!({ "jsonrpc": "2.0", "id": id, "method": "ping" }));
        let r = other.response(id, RESPONSE);
        assert_eq!(r["result"], json!({}), "ping {id}: {r}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "a short call waited {:?} behind long ones",
            started.elapsed()
        );
    }

    for id in (10..16).chain([20]) {
        let r = busy.response(id, Duration::from_secs(60));
        assert_answered_ok(&r, &format!("long call {id}"));
    }
    assert!(pid_alive(daemon), "the daemon must not have been replaced");
    assert_eq!(h.daemon_pids(), vec![daemon]);
}

#[test]
fn a_daemon_frozen_for_a_while_is_left_running() {
    // A loaded box (swap, a big build) can freeze a healthy daemon for longer
    // than the probe grace. That is not a wedge: replacing it would interrupt
    // every session for nothing. The call in flight must simply finish late.
    let h = Harness::new();
    let mut s = h.session_with_env(PATIENT_PROBES);
    s.handshake();
    let daemon = h.wait_for_daemon(RECOVERY);

    s.send(exec_call(2, "sleep 6; echo done"));
    std::thread::sleep(Duration::from_millis(500));
    kill(daemon, libc::SIGSTOP);
    wait_until_stopped(daemon, Duration::from_secs(10));
    // Well past stall + grace (4s), well short of the wedge ceiling.
    std::thread::sleep(Duration::from_secs(10));
    kill(daemon, libc::SIGCONT);

    let r = s.response(2, Duration::from_secs(60));
    assert_answered_ok(&r, "the call in flight across the freeze");
    assert!(
        pid_alive(daemon),
        "a frozen-then-thawed daemon must not be killed"
    );
}

#[test]
fn bridges_that_all_see_a_wedge_replace_the_daemon_once() {
    // Every session sharing a daemon notices a wedge at about the same time.
    // Each used to kill "the daemon in the pid file" — which, for whoever came
    // second, was the replacement the first had just started.
    let h = Harness::new();
    // One at a time: sessions spawned in the same instant race on the seeded
    // license cache in the shared temp HOME, which is not what this tests.
    let mut sessions = Vec::new();
    for _ in 0..3 {
        let mut s = h.impatient_proxied_session();
        s.handshake();
        sessions.push(s);
    }
    let original = h.wait_for_daemon(RECOVERY);
    kill(original, libc::SIGSTOP);
    wait_until_stopped(original, Duration::from_secs(10));

    for s in &mut sessions {
        s.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
    }
    for s in &mut sessions {
        let r = s.response(2, RECOVERY);
        assert!(r.get("result").is_some() || r.get("error").is_some(), "{r}");
    }
    kill(original, libc::SIGCONT);
    wait_until_gone(original, Duration::from_secs(15));

    let replacement = wait_for_replacement(&h, original, RECOVERY);
    // Give every bridge time to finish its own reaction to the wedge.
    std::thread::sleep(Duration::from_secs(8));
    assert!(
        pid_alive(replacement),
        "a bridge killed the replacement daemon another bridge had started"
    );
    for s in &mut sessions {
        s.send(json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }));
        let r = s.response(3, RECOVERY);
        assert_eq!(r["result"], json!({}), "{r}");
    }
    assert!(pid_alive(replacement));
}
