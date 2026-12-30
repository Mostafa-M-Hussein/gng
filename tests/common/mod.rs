//! Shared harness for the MCP integration suites.
//!
//! Both suites drive a real `gng mcp` process over stdio. The conformance
//! suite asks whether the server speaks the protocol correctly; the chaos
//! suite asks whether it keeps speaking it while things are being broken
//! underneath it.
#![allow(dead_code)] // each suite uses a different slice of this

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// A debug build has to index the project before it answers anything.
pub const FIRST_RESPONSE: Duration = Duration::from_secs(120);
pub const RESPONSE: Duration = Duration::from_secs(30);

/// A throwaway project plus an isolated HOME, shared by every session in one
/// test so that two sessions can be pointed at the same project on purpose.
pub struct Harness {
    project: tempfile::TempDir,
    home: tempfile::TempDir,
}

impl Harness {
    pub fn new() -> Harness {
        let project = tempfile::tempdir().expect("temp project");
        std::fs::write(
            project.path().join("lib.rs"),
            "fn main() { helper(); }\nfn helper() {}\n",
        )
        .expect("write fixture");

        // An isolated HOME keeps this off the real ~/.gng state. The server
        // refuses to start unactivated, so seed the plain-JSON license cache it
        // already knows how to read rather than adding a bypass for tests.
        let home = tempfile::tempdir().expect("temp home");
        std::fs::create_dir_all(home.path().join(".gng")).expect("temp .gng");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        std::fs::write(
            home.path().join(".gng").join("license.json"),
            format!(
                r#"{{"key":"integration","tier":"free","status":"active","cached_at":{now},"email":"","over_quota":false}}"#
            ),
        )
        .expect("seed license");

        Harness { project, home }
    }

    pub fn project(&self) -> &Path {
        self.project.path()
    }

    pub fn home(&self) -> &Path {
        self.home.path()
    }

    /// A single in-process server: no supervisor, no shared daemon. What the
    /// conformance suite wants, because it is deterministic.
    pub fn direct_session(&self) -> Session {
        self.spawn(&[("GL_NO_SUPERVISE", "1"), ("GL_NO_DAEMON", "1")])
    }

    /// A proxy talking to an auto-started daemon: the shape a real editor runs,
    /// and the only one where killing the daemon means anything.
    pub fn proxied_session(&self) -> Session {
        self.spawn(&[("GL_NO_SUPERVISE", "1")])
    }

    /// The full production shape: a supervisor that restarts the bridge under
    /// it, which in turn proxies to a daemon. This is what an editor runs.
    pub fn supervised_session(&self) -> Session {
        self.spawn(&[])
    }

    /// A proxied session with extra environment, which the auto-started daemon
    /// inherits — the only way to point the daemon at a stand-in Ollama.
    pub fn proxied_session_with_env(&self, extra: &[(&str, &str)]) -> Session {
        let mut env = vec![("GL_NO_SUPERVISE", "1")];
        env.extend_from_slice(extra);
        self.spawn(&env)
    }

    /// A proxied session whose stall watchdog fires in seconds rather than the
    /// production half-minute, so the wedge case is testable in a test's budget.
    pub fn impatient_proxied_session(&self) -> Session {
        self.spawn(&[
            ("GL_NO_SUPERVISE", "1"),
            ("GL_PROXY_STALL_SECS", "2"),
            ("GL_PROXY_PROBE_GRACE_SECS", "2"),
            ("GL_PROXY_WEDGE_SECS", "4"),
        ])
    }

    /// Spawn a session with exactly this environment on top of the defaults.
    pub fn session_with_env(&self, env: &[(&str, &str)]) -> Session {
        self.spawn(env)
    }

    fn spawn(&self, env: &[(&str, &str)]) -> Session {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gng"));
        cmd.args([
            "mcp",
            "-p",
            self.project().to_str().expect("utf8 path"),
            "--no-watch",
        ])
        .env("HOME", self.home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn gng mcp");

        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                // Anything that is not a frame would corrupt the stream, so
                // capture it rather than skipping it.
                let v = serde_json::from_str::<Value>(&line)
                    .unwrap_or_else(|_| json!({ "__garbage": line }));
                if tx.send(v).is_err() {
                    break;
                }
            }
        });

        let stdin = child.stdin.take().expect("stdin");
        Session {
            child,
            stdin,
            rx,
            seen: Vec::new(),
        }
    }

    /// Pids of the daemons this harness started, read from `~/.gng/run/*.pid`.
    pub fn daemon_pids(&self) -> Vec<i32> {
        let run = self.home().join(".gng").join("run");
        let Ok(entries) = std::fs::read_dir(&run) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "pid"))
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .filter_map(|s| s.trim().parse::<i32>().ok())
            .collect()
    }

    /// Wait for a daemon to appear and return its pid.
    pub fn wait_for_daemon(&self, wait: Duration) -> i32 {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if let Some(pid) = self.daemon_pids().first().copied() {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("no daemon pid appeared under {}", self.home().display());
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // Daemons are detached, so they outlive the sessions that started them.
        for pid in self.daemon_pids() {
            kill(pid, libc::SIGKILL);
        }
    }
}

pub fn kill(pid: i32, signal: i32) {
    unsafe { libc::kill(pid, signal) };
}

/// The scheduler state letter from `/proc/<pid>/stat`, if the process exists.
pub fn pid_state(pid: i32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // "pid (comm) state ..." — comm may contain spaces and parens, so read the
    // state field from just past the last ')'.
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .next()?
        .chars()
        .next()
}

/// True when the process exists and has not already exited.
///
/// A killed child whose parent has not reaped it is a zombie, and
/// `kill(pid, 0)` still succeeds on those — signal-based liveness alone would
/// report a dead daemon as running.
pub fn pid_alive(pid: i32) -> bool {
    matches!(pid_state(pid), Some(state) if state != 'Z')
}

/// Direct children of `pid`, via /proc.
pub fn children_of(pid: i32) -> Vec<i32> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|s| s.parse().ok())
        .collect()
}

/// Wait for `pid` to have a child, and return it.
pub fn wait_for_child(pid: i32, wait: Duration) -> i32 {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if let Some(child) = children_of(pid).first().copied() {
            return child;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("pid {pid} never spawned a child");
}

/// Block until `pid` has actually exited.
///
/// Signals are asynchronous: a process sent SIGKILL keeps running briefly, and
/// a bridge that is still reading stdin will consume whatever arrives in that
/// window and take it to the grave.
pub fn wait_until_gone(pid: i32, wait: Duration) {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("pid {pid} never exited");
}

/// Block until `pid` is really stopped.
///
/// Signal delivery is asynchronous: a process that has been sent SIGSTOP can
/// still service a request or two before it actually stops, which makes any
/// test that wedges a daemon racy unless it waits for the state to change.
pub fn wait_until_stopped(pid: i32, wait: Duration) {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if pid_state(pid) == Some('T') {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("pid {pid} never stopped (state {:?})", pid_state(pid));
}

pub struct Session {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    /// Frames that arrived while we were waiting for a different one.
    pub seen: Vec<Value>,
}

impl Session {
    pub fn send(&mut self, frame: Value) {
        self.send_raw(&frame.to_string());
    }

    pub fn send_raw(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").expect("write frame");
        self.stdin.flush().expect("flush");
    }

    /// Responses arrive out of order because requests are served concurrently,
    /// so wait on the id rather than on position.
    pub fn response(&mut self, id: i64, wait: Duration) -> Value {
        self.wait_for(move |v| v["id"] == json!(id), wait)
    }

    /// Wait for the first frame matching `pred`, buffering anything else.
    pub fn wait_for(&mut self, pred: impl Fn(&Value) -> bool, wait: Duration) -> Value {
        if let Some(i) = self.seen.iter().position(|v| pred(v)) {
            return self.seen.remove(i);
        }
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(v) if pred(&v) => return v,
                Ok(v) => self.seen.push(v),
                Err(RecvTimeoutError::Timeout) => {
                    panic!("no matching frame within {wait:?}; saw {:?}", self.seen)
                }
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("server exited before answering; saw {:?}", self.seen)
                }
            }
        }
    }

    /// Drain whatever has already arrived, without waiting for more.
    pub fn drain(&mut self) {
        while let Ok(v) = self.rx.try_recv() {
            self.seen.push(v);
        }
    }

    /// Responses the server sent that nobody is waiting for.
    pub fn stray_responses(&self) -> Vec<&Value> {
        self.seen
            .iter()
            .filter(|v| v.get("result").is_some() || v.get("error").is_some())
            .collect()
    }

    pub fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    pub fn handshake(&mut self) -> Value {
        self.send(json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "clientInfo": { "name": "integration", "version": "1" }
            }
        }));
        let reply = self.response(1, FIRST_RESPONSE);
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        reply
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
