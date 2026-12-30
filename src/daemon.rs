use std::path::{Path, PathBuf};

/// Compute the Unix socket path for a given project root.
/// Uses the first 16 hex chars of MD5(project_root) so paths stay short.
pub fn socket_path(project_root: &Path) -> PathBuf {
    let hash = format!(
        "{:x}",
        md5::compute(project_root.to_string_lossy().as_bytes())
    );
    let run_dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(".gng")
        .join("run");
    run_dir.join(format!("{}.sock", &hash[..16]))
}

/// Return true if a daemon is listening on sock_path right now.
pub fn is_alive(sock_path: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(sock_path).is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = sock_path;
        false
    }
}

/// Path to the per-project daemon lockfile (sibling of the socket).
pub fn lock_path(project_root: &Path) -> PathBuf {
    socket_path(project_root).with_extension("lock")
}

/// Try to take the exclusive per-project daemon lock without blocking.
///
/// On success the returned file handle *owns* the lock — the caller must keep
/// it alive for the daemon's whole lifetime. The kernel releases the lock
/// automatically when the handle is dropped or the process exits (even on a
/// crash — unlike a PID file, which can be left stale).
///
/// `Ok(None)` means another daemon already holds the lock: this process is a
/// duplicate from a startup race and should exit. `Err` is reserved for a real
/// filesystem failure creating the lockfile.
#[cfg(unix)]
pub fn try_acquire_lock(lock_path: &Path) -> std::io::Result<Option<std::fs::File>> {
    use std::os::unix::io::AsRawFd;
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(lock_path)?;
    // LOCK_EX | LOCK_NB: exclusive, and fail fast instead of blocking. flock is
    // bound to the open file description, so the lock is atomic — there is no
    // check-then-act window for a second daemon to slip through.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Some(file));
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        // EWOULDBLOCK (== EAGAIN on Linux): the lock is held by a live daemon.
        Some(libc::EWOULDBLOCK) => Ok(None),
        _ => Err(err),
    }
}

/// Path to the per-project *restart* lock (sibling of the socket).
///
/// Several `gng mcp` bridges share one daemon. When it stops answering, every
/// one of them notices at about the same moment, and each used to kill and
/// respawn it on its own — so the second bridge to act killed the daemon the
/// first had just started. Whoever holds this lock is the only one allowed to
/// take a daemon down; the rest wait for the socket to come back.
pub fn restart_lock_path(project_root: &Path) -> PathBuf {
    socket_path(project_root).with_extension("restart.lock")
}

/// Pid recorded by the daemon that currently owns the socket path.
pub fn read_pid_file(sock_path: &Path) -> Option<u32> {
    std::fs::read_to_string(sock_path.with_extension("pid"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// True while some process holds the per-project daemon lock, i.e. a daemon is
/// running or starting (it takes the lock before it binds the socket).
///
/// This, not a failed `connect`, is the test for "is a daemon there". A busy
/// daemon can refuse a connect for a moment (full accept backlog), and treating
/// that as death used to unlink the socket of a live daemon: it kept the lock,
/// nothing could replace it, and every session fell back to a standalone server
/// re-indexing the project against the same store.
#[cfg(unix)]
pub fn lock_is_held(project_root: &Path) -> bool {
    matches!(try_acquire_lock(&lock_path(project_root)), Ok(None))
}

/// Scheduler state of a process, as far as liveness decisions care.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcState {
    /// No such process, or a zombie waiting to be reaped.
    Gone,
    /// Stopped (SIGSTOP / traced): it cannot be making progress.
    Stopped,
    Running,
}

#[cfg(unix)]
pub fn proc_state(pid: u32) -> ProcState {
    if pid == 0 || unsafe { libc::kill(pid as i32, 0) } != 0 {
        return ProcState::Gone;
    }
    // "pid (comm) S ..." — comm may contain spaces and parens, so read the
    // state from just past the last ')'. Absent /proc: all we know is it exists.
    let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(')')?
                .1
                .split_whitespace()
                .next()?
                .chars()
                .next()
        });
    match state {
        Some('Z') | Some('X') | Some('x') => ProcState::Gone,
        Some('T') | Some('t') => ProcState::Stopped,
        _ => ProcState::Running,
    }
}

/// What the daemon reports about itself in `<hash>.health.json`. Written from
/// threads that keep running while request handlers are busy, so it can tell a
/// busy daemon from a wedged one when a ping goes unanswered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Vitals {
    pub pid: u32,
    pub last_heartbeat_at: i64,
    /// Bumped by a task on the request-serving runtime. Absent on daemons that
    /// predate it.
    pub last_serve_tick_at: Option<i64>,
    pub in_flight: Option<u64>,
}

pub fn read_vitals(project_root: &Path) -> Option<Vitals> {
    let text = std::fs::read_to_string(crate::daemon_health::health_path(project_root)).ok()?;
    parse_vitals(&text)
}

pub fn parse_vitals(text: &str) -> Option<Vitals> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    Some(Vitals {
        pid: v.get("pid")?.as_u64()? as u32,
        last_heartbeat_at: v.get("last_heartbeat_at")?.as_i64()?,
        last_serve_tick_at: v.get("last_serve_tick_at").and_then(|t| t.as_i64()),
        in_flight: v.get("in_flight").and_then(|t| t.as_u64()),
    })
}

/// How old a heartbeat / serve tick may be and still count as "running". The
/// heartbeat is written every 15s; this rides out a few missed beats.
pub const VITALS_FRESH_SECS: i64 = 60;

/// Verdict on a daemon whose ping has gone unanswered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// The process is gone; reconnect (and start a new one), nothing to kill.
    Gone,
    /// Alive and serving: heartbeat and serve loop are both ticking. The ping is
    /// late because the box is loaded, not because the daemon is stuck. Never
    /// kill this — it would interrupt every session's in-flight calls.
    Busy,
    /// Not enough evidence either way yet. Keep waiting.
    Unsure,
    /// Silent past the ceiling with no sign of life. Replace it.
    Wedged,
}

/// Decide what an unanswered ping means, from evidence that does not depend on
/// the daemon answering requests.
///
/// `vitals` must belong to `pid` (the process on the other end of the socket);
/// a health file written by some other daemon says nothing about this one.
pub fn judge_liveness(
    state: ProcState,
    vitals: Option<&Vitals>,
    pid: Option<u32>,
    now: i64,
    unanswered_for: std::time::Duration,
    ceiling: std::time::Duration,
) -> Liveness {
    if state == ProcState::Gone {
        return Liveness::Gone;
    }
    let fresh = |t: i64| now - t <= VITALS_FRESH_SECS;
    // A stopped process is not "busy", whatever its last heartbeat says.
    if state == ProcState::Running
        && let Some(v) = vitals
        && pid.is_none_or(|p| p == v.pid)
        && fresh(v.last_heartbeat_at)
        && v.last_serve_tick_at.is_none_or(fresh)
    {
        return Liveness::Busy;
    }
    if unanswered_for >= ceiling {
        Liveness::Wedged
    } else {
        Liveness::Unsure
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn lock_path_is_sibling_of_socket() {
        let p = Path::new("/some/project/root");
        assert_eq!(lock_path(p), socket_path(p).with_extension("lock"));
    }

    #[test]
    fn unlinking_a_held_lock_lets_a_second_holder_in() {
        // Regression guard for the duplicate-daemon bug. The MCP preflight used
        // to see `Ok(None)` (lock HELD by a daemon still starting up), read it
        // as "stale", and delete the file. Unlinking does not release an flock:
        // the next open creates a DIFFERENT inode which locks independently, so
        // two daemons each believed they owned the project. On a 2,606-file repo
        // seven accumulated, all writing the same store.
        let dir = std::env::temp_dir().join(format!("gng-unlink-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("daemon.lock");
        let _ = std::fs::remove_file(&lock);

        let held = try_acquire_lock(&lock)
            .unwrap()
            .expect("first acquire wins");
        assert!(
            try_acquire_lock(&lock).unwrap().is_none(),
            "while held, a second acquire must report contention"
        );

        std::fs::remove_file(&lock).unwrap();
        assert!(
            try_acquire_lock(&lock).unwrap().is_some(),
            "unlink+recreate yields a second holder while the first still holds \
             the lock -- exactly the state the preflight must never create"
        );

        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_is_exclusive_then_released_on_drop() {
        let dir = std::env::temp_dir().join(format!("gng-lock-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("daemon.lock");
        let _ = std::fs::remove_file(&lock);

        // The first acquire wins the lock.
        let guard = try_acquire_lock(&lock).unwrap();
        assert!(guard.is_some(), "first acquire should win the lock");

        // A second acquire while the first guard is held must report
        // contention — this is exactly the racing duplicate `_serve`.
        // flock treats independent open file descriptions separately, so
        // this holds even within the same process.
        assert!(
            try_acquire_lock(&lock).unwrap().is_none(),
            "second acquire should see the lock held"
        );

        // Dropping the guard releases the lock (the daemon exiting).
        drop(guard);
        assert!(
            try_acquire_lock(&lock).unwrap().is_some(),
            "acquire should succeed once the lock is released"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── liveness judgement: when may a bridge take the shared daemon down? ──

    const NOW: i64 = 1_000_000;
    const CEILING: std::time::Duration = std::time::Duration::from_secs(300);

    fn vitals(pid: u32, hb_age: i64, serve_age: Option<i64>) -> Vitals {
        Vitals {
            pid,
            last_heartbeat_at: NOW - hb_age,
            last_serve_tick_at: serve_age.map(|a| NOW - a),
            in_flight: Some(3),
        }
    }

    fn secs(n: u64) -> std::time::Duration {
        std::time::Duration::from_secs(n)
    }

    #[test]
    fn a_busy_daemon_is_never_judged_wedged() {
        // The bug: a ping stuck behind long calls got a live daemon SIGKILLed
        // 40s into the first long call, interrupting every session. As long as
        // its heartbeat and serve loop tick, no amount of silence condemns it.
        let v = vitals(42, 5, Some(3));
        for unanswered in [secs(10), secs(299), secs(300), secs(3600)] {
            assert_eq!(
                judge_liveness(
                    ProcState::Running,
                    Some(&v),
                    Some(42),
                    NOW,
                    unanswered,
                    CEILING
                ),
                Liveness::Busy
            );
        }
    }

    #[test]
    fn a_dead_process_is_gone_not_wedged() {
        let v = vitals(42, 5, Some(3));
        assert_eq!(
            judge_liveness(ProcState::Gone, Some(&v), Some(42), NOW, secs(1), CEILING),
            Liveness::Gone
        );
    }

    #[test]
    fn no_evidence_waits_for_the_ceiling_before_replacing() {
        // Heartbeat stale (box swapping, process frozen): wait, don't kill.
        let v = vitals(42, 600, Some(600));
        assert_eq!(
            judge_liveness(
                ProcState::Running,
                Some(&v),
                Some(42),
                NOW,
                secs(30),
                CEILING
            ),
            Liveness::Unsure
        );
        assert_eq!(
            judge_liveness(
                ProcState::Running,
                Some(&v),
                Some(42),
                NOW,
                CEILING,
                CEILING
            ),
            Liveness::Wedged
        );
        // No health file at all (old daemon): same rule.
        assert_eq!(
            judge_liveness(ProcState::Running, None, Some(42), NOW, secs(30), CEILING),
            Liveness::Unsure
        );
    }

    #[test]
    fn a_stalled_serve_loop_is_not_busy_even_with_a_fresh_heartbeat() {
        // The heartbeat thread outlives a deadlocked serve loop; the serve tick
        // does not. That is the one case worth replacing — after the ceiling.
        let v = vitals(42, 5, Some(400));
        assert_eq!(
            judge_liveness(
                ProcState::Running,
                Some(&v),
                Some(42),
                NOW,
                secs(30),
                CEILING
            ),
            Liveness::Unsure
        );
        assert_eq!(
            judge_liveness(
                ProcState::Running,
                Some(&v),
                Some(42),
                NOW,
                CEILING,
                CEILING
            ),
            Liveness::Wedged
        );
    }

    #[test]
    fn a_stopped_process_is_not_busy() {
        let v = vitals(42, 1, Some(1));
        assert_eq!(
            judge_liveness(
                ProcState::Stopped,
                Some(&v),
                Some(42),
                NOW,
                secs(30),
                CEILING
            ),
            Liveness::Unsure
        );
    }

    #[test]
    fn another_daemons_health_file_proves_nothing() {
        // After a restart the health file belongs to the replacement; it says
        // nothing about the process on the other end of our socket.
        let v = vitals(99, 1, Some(1));
        assert_eq!(
            judge_liveness(
                ProcState::Running,
                Some(&v),
                Some(42),
                NOW,
                secs(30),
                CEILING
            ),
            Liveness::Unsure
        );
    }

    #[test]
    fn health_files_from_older_daemons_still_parse() {
        let old =
            r#"{"pid":7,"version":"0.9.209","last_heartbeat_at":123,"last_runtime_tick_at":120}"#;
        assert_eq!(
            parse_vitals(old),
            Some(Vitals {
                pid: 7,
                last_heartbeat_at: 123,
                last_serve_tick_at: None,
                in_flight: None
            })
        );
        let new = r#"{"pid":7,"last_heartbeat_at":123,"last_serve_tick_at":121,"in_flight":2}"#;
        let v = parse_vitals(new).unwrap();
        assert_eq!((v.last_serve_tick_at, v.in_flight), (Some(121), Some(2)));
        assert_eq!(parse_vitals("not json"), None);
    }

    #[test]
    fn proc_state_sees_running_stopped_and_gone() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        assert_eq!(proc_state(pid), ProcState::Running);
        unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while proc_state(pid) != ProcState::Stopped && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(proc_state(pid), ProcState::Stopped);
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        let _ = child.wait();
        assert_eq!(proc_state(pid), ProcState::Gone);
    }

    #[test]
    fn restart_lock_admits_one_bridge_at_a_time() {
        let p = Path::new("/gng-test/restart-lock").join(std::process::id().to_string());
        let lock = restart_lock_path(&p);
        assert_ne!(lock, lock_path(&p), "must not share the daemon's own lock");
        let first = try_acquire_lock(&lock).unwrap();
        assert!(first.is_some());
        assert!(try_acquire_lock(&lock).unwrap().is_none());
        drop(first);
        assert!(try_acquire_lock(&lock).unwrap().is_some());
        let _ = std::fs::remove_file(&lock);
    }
}
