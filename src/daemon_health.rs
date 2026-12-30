// Daemon heartbeat — writes ~/.gng/run/<hash>.health.json every 15s so
// outside observers (Claude Code statusLine, UserPromptSubmit hook, ops
// dashboards) can tell whether the MCP daemon is alive WITHOUT having
// to round-trip through the socket.
//
// Format:
// {
//   "pid":               12345,
//   "version":           "0.9.91",
//   "cwd":               "/path/to/project",
//   "started_at":        1779110800,
//   "uptime_s":          4821,
//   "last_heartbeat_at": 1779115621,
//   "last_tool_call_at": 1779115310    // null if no tool calls yet
// }
//
// Writers are atomic: write to <path>.tmp then rename. Stale files left
// behind by a crashed daemon are detectable via `now - last_heartbeat_at`
// being larger than the 15s interval + tolerance.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

pub fn health_path(project_root: &Path) -> PathBuf {
    let hash = format!(
        "{:x}",
        md5::compute(project_root.to_string_lossy().as_bytes())
    );
    let run_dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(".gng")
        .join("run");
    run_dir.join(format!("{}.health.json", &hash[..16]))
}

#[derive(Clone, Default)]
pub struct HealthSignals {
    pub last_tool_call_at: Arc<AtomicI64>,
    /// Bumped by an ordinary runtime task. Stops advancing when the runtime
    /// stops turning, which the blocking heartbeat writer cannot detect on its
    /// own — see `spawn`.
    pub last_runtime_tick_at: Arc<AtomicI64>,
    /// Bumped by a task on the request-serving runtime (see
    /// `McpServer::serve_tick`). A bridge whose ping goes unanswered reads it to
    /// tell "busy" (still ticking) from "wedged" (stopped) before it does
    /// anything drastic.
    pub last_serve_tick_at: Arc<AtomicI64>,
    /// Requests currently being handled (shared with `QuiesceState`).
    pub in_flight: Arc<AtomicU64>,
}

impl HealthSignals {
    pub fn new() -> Self {
        Self {
            last_tool_call_at: Arc::new(AtomicI64::new(0)),
            last_runtime_tick_at: Arc::new(AtomicI64::new(0)),
            last_serve_tick_at: Arc::new(AtomicI64::new(0)),
            in_flight: Arc::new(AtomicU64::new(0)),
        }
    }
    /// Call when an MCP tool was invoked — keeps the heartbeat fresh.
    #[allow(dead_code)] // Daemon health API; wired into MCP tool dispatch in a follow-up.
    pub fn mark_tool_call(&self) {
        if let Ok(d) = SystemTime::now().duration_since(UNIX_EPOCH) {
            self.last_tool_call_at
                .store(d.as_secs() as i64, Ordering::Relaxed);
        }
    }
}

#[derive(Serialize)]
struct Heartbeat<'a> {
    pid: u32,
    version: &'a str,
    cwd: String,
    started_at: i64,
    uptime_s: i64,
    last_heartbeat_at: i64,
    last_tool_call_at: Option<i64>,
    /// Proof the async runtime is still turning, as opposed to merely that the
    /// process exists. Readers treat its absence as "old daemon, assume fine".
    last_runtime_tick_at: Option<i64>,
    last_serve_tick_at: Option<i64>,
    in_flight: u64,
}

/// Spawn the heartbeat writer. Cancels when the returned `JoinHandle` is
/// dropped (best-effort — we don't track a dedicated cancel token because
/// the daemon's whole tokio runtime tears down at process exit anyway).
pub fn spawn(project_root: PathBuf, signals: HealthSignals) -> tokio::task::JoinHandle<()> {
    let path = health_path(&project_root);
    let started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let pid = std::process::id();
    let cwd = project_root.to_string_lossy().to_string();

    // A plain runtime task, deliberately: it stops advancing exactly when the
    // runtime stops turning. The blocking writer below reports it, so a daemon
    // whose serve loop is stuck — still bound, still accepting via the kernel
    // backlog, answering nothing — is distinguishable from a healthy one
    // instead of looking identical to it (observed 2026-08-30).
    {
        let tick = Arc::clone(&signals.last_runtime_tick_at);
        tokio::spawn(async move {
            loop {
                if let Ok(d) = SystemTime::now().duration_since(UNIX_EPOCH) {
                    tick.store(d.as_secs() as i64, Ordering::Relaxed);
                }
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        });
    }

    // spawn_blocking, not spawn: the heartbeat must survive runtime-worker
    // starvation. Index workers and the auto-embed pass do synchronous
    // compute/HTTP (ureq) on runtime workers; with every worker pinned, a
    // plain tokio::spawn interval never gets polled and the health file
    // freezes at started_at — hooks then declare a live daemon dead
    // (observed 2026-06-10). The blocking pool has its own threads.
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // First write fires immediately so the file is there before the
        // first 15s tick — important for the hook's freshness check on
        // session start.
        loop {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let last_tool = signals.last_tool_call_at.load(Ordering::Relaxed);
            let last_tick = signals.last_runtime_tick_at.load(Ordering::Relaxed);
            let serve_tick = signals.last_serve_tick_at.load(Ordering::Relaxed);
            let beat = Heartbeat {
                pid,
                version: env!("CARGO_PKG_VERSION"),
                cwd: cwd.clone(),
                started_at,
                uptime_s: now.saturating_sub(started_at),
                last_heartbeat_at: now,
                last_tool_call_at: if last_tool > 0 { Some(last_tool) } else { None },
                last_runtime_tick_at: if last_tick > 0 { Some(last_tick) } else { None },
                last_serve_tick_at: if serve_tick > 0 {
                    Some(serve_tick)
                } else {
                    None
                },
                in_flight: signals.in_flight.load(Ordering::Relaxed),
            };
            if let Err(e) = write_atomic(&path, &beat) {
                // Log to stderr — daemon process is supervised so this
                // surfaces in daemon.log; don't crash on a bad disk.
                eprintln!("[health] write failed: {}", e);
            }
            std::thread::sleep(std::time::Duration::from_secs(15));
        }
    })
}

/// Compact one-line status for statusLine consumers. Always returns a
/// printable string; never panics or errors. Format:
///   "gng ok vX.Y.Z"          — heartbeat fresh (≤45s)
///   "gng stale 14m"          — heartbeat exists but old (age in s/m/h)
///   "gng down"               — heartbeat file absent or unreadable
pub fn status_line(project_root: &Path) -> String {
    let path = health_path(project_root);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return "gng down".to_string();
    };
    let Ok(beat) = serde_json::from_str::<serde_json::Value>(&text) else {
        return "gng down".to_string();
    };
    let last = beat
        .get("last_heartbeat_at")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let ver = beat.get("version").and_then(|v| v.as_str()).unwrap_or("?");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let age = now.saturating_sub(last);
    if age <= 45 {
        format!("gng ok v{}", ver)
    } else {
        format!("gng stale {}", humanize_age(age))
    }
}

fn humanize_age(secs: i64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

/// Read `last_tool_call_at` from the health file on disk.
/// Returns `None` if the file is absent, unreadable, or the field is null.
pub fn read_last_tool_call_at(project_root: &Path) -> Option<i64> {
    let path = health_path(project_root);
    let text = std::fs::read_to_string(&path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("last_tool_call_at").and_then(|v| v.as_i64())
}

/// Pure decision: should the embed pass run right now?
///
/// Returns `true` when the daemon has been idle (no tool call) for at least
/// `gate_secs` seconds.  `gate_secs == 0` disables the gate (always embed).
/// `last_tool_call_at == None` means no tool was ever called → treat as idle.
pub fn should_embed_now(last_tool_call_at: Option<i64>, now_epoch: i64, gate_secs: u64) -> bool {
    if gate_secs == 0 {
        return true; // gate disabled
    }
    match last_tool_call_at {
        None => true, // no tool call ever → idle
        Some(ts) => {
            let idle_for = (now_epoch - ts).max(0) as u64;
            idle_for >= gate_secs
        }
    }
}

/// Shared idle/quiesce state for the MCP daemon. Cloned (Arc-backed) into the
/// background watcher and read by the idle monitor + request dispatcher so an
/// editor that is *attached but idle* stops driving re-indexing without the
/// daemon exiting — the graph + socket stay resident for an instant reconnect.
#[derive(Clone, Default)]
pub struct QuiesceState {
    /// True while quiesced: the watcher accumulates changed paths into `dirty`
    /// instead of parsing/indexing them.
    pub paused: Arc<AtomicBool>,
    /// Epoch seconds of the last completed tool dispatch (0 = unseeded).
    pub last_activity: Arc<AtomicI64>,
    /// Requests currently being handled — never quiesce with work in flight.
    pub in_flight: Arc<AtomicU64>,
    /// Paths changed while paused; flushed via quick_index on re-arm.
    pub dirty: Arc<Mutex<HashSet<PathBuf>>>,
}

impl QuiesceState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark the start of a request. Pairs with `leave`.
    pub fn enter(&self) {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
    }

    /// Mark the end of a request, stamping `now` (epoch secs) as last activity.
    pub fn leave(&self, now: i64) {
        self.last_activity.store(now, Ordering::SeqCst);
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }

    /// Seed `last_activity` if never set, so idleness is measured from daemon
    /// start rather than never triggering on a zero-call session.
    pub fn seed_activity(&self, now: i64) {
        let _ = self
            .last_activity
            .compare_exchange(0, now, Ordering::SeqCst, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Atomically claim the paused→active transition. Exactly one caller gets
    /// `true` (and should run the catch-up index); everyone else gets `false`.
    pub fn try_resume(&self) -> bool {
        self.paused
            .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn set_paused(&self, v: bool) {
        self.paused.store(v, Ordering::SeqCst);
    }

    /// Watcher side: record a path changed while paused.
    pub fn mark_dirty(&self, path: PathBuf) {
        if let Ok(mut d) = self.dirty.lock() {
            d.insert(path);
        }
    }

    /// Re-arm side: take and clear the accumulated dirty paths.
    pub fn take_dirty(&self) -> Vec<PathBuf> {
        match self.dirty.lock() {
            Ok(mut d) => d.drain().collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Snapshot for the idle decision.
    pub fn is_idle_for(&self, now: i64, timeout_secs: u64) -> bool {
        is_idle_for(
            self.in_flight.load(Ordering::SeqCst),
            self.last_activity.load(Ordering::SeqCst),
            now,
            timeout_secs,
        )
    }
}

/// Pure idle decision: no request in flight and at least `timeout_secs` have
/// elapsed since the last activity. `last_activity <= 0` (unseeded) is treated
/// as not-idle so callers seed it explicitly at daemon start.
pub fn is_idle_for(in_flight: u64, last_activity: i64, now: i64, timeout_secs: u64) -> bool {
    if in_flight > 0 {
        return false;
    }
    if last_activity <= 0 {
        return false;
    }
    (now - last_activity).max(0) as u64 >= timeout_secs
}

fn write_atomic(path: &Path, beat: &Heartbeat<'_>) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(beat).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_disabled_always_embeds() {
        assert!(should_embed_now(Some(1000), 1010, 0));
        assert!(should_embed_now(None, 1000, 0));
    }

    #[test]
    fn no_tool_call_treated_as_idle() {
        assert!(should_embed_now(None, 1000, 60));
    }

    #[test]
    fn idle_long_enough() {
        // Tool called 100s ago, gate is 60s → idle
        assert!(should_embed_now(Some(900), 1000, 60));
    }

    #[test]
    fn not_idle_yet() {
        // Tool called 30s ago, gate is 60s → not idle
        assert!(!should_embed_now(Some(970), 1000, 60));
    }

    #[test]
    fn exactly_at_threshold() {
        // Tool called exactly 60s ago, gate is 60s → idle (>=)
        assert!(should_embed_now(Some(940), 1000, 60));
    }

    #[test]
    fn future_tool_call_not_idle() {
        // Clock skew: last_tool_call_at > now → idle_for clamped to 0 → not idle
        assert!(!should_embed_now(Some(1010), 1000, 60));
    }

    #[test]
    fn idle_needs_zero_in_flight() {
        assert!(!is_idle_for(1, 1000, 2000, 60));
        assert!(is_idle_for(0, 1000, 2000, 60));
    }

    #[test]
    fn unseeded_activity_is_not_idle() {
        assert!(!is_idle_for(0, 0, 2000, 60));
    }

    #[test]
    fn idle_threshold_respected() {
        assert!(!is_idle_for(0, 1000, 1030, 60));
        assert!(is_idle_for(0, 1000, 1060, 60));
    }

    #[test]
    fn enter_leave_tracks_in_flight_and_activity() {
        let q = QuiesceState::new();
        q.enter();
        assert!(!q.is_idle_for(1000, 0));
        q.leave(1000);
        assert!(q.is_idle_for(1060, 60));
        assert!(!q.is_idle_for(1030, 60));
    }

    #[test]
    fn seed_activity_only_sets_once() {
        let q = QuiesceState::new();
        q.seed_activity(500);
        q.seed_activity(900);
        assert!(q.is_idle_for(560, 60));
    }

    #[test]
    fn try_resume_claims_once() {
        let q = QuiesceState::new();
        q.set_paused(true);
        assert!(q.try_resume());
        assert!(!q.try_resume());
        assert!(!q.is_paused());
    }

    #[test]
    fn try_resume_false_when_not_paused() {
        let q = QuiesceState::new();
        assert!(!q.try_resume());
    }

    #[test]
    fn dirty_set_accumulates_and_drains() {
        let q = QuiesceState::new();
        q.mark_dirty(PathBuf::from("a.rs"));
        q.mark_dirty(PathBuf::from("a.rs"));
        q.mark_dirty(PathBuf::from("b.rs"));
        let mut taken = q.take_dirty();
        taken.sort();
        assert_eq!(taken, vec![PathBuf::from("a.rs"), PathBuf::from("b.rs")]);
        assert!(q.take_dirty().is_empty());
    }
}
