//! Consulting a second, locally-installed AI agent for an opinion.
//!
//! The consulted agent answers; it never writes to the repository. See
//! `docs/superpowers/specs/2026-09-23-agent-consultation-design.md`.

use std::path::{Path, PathBuf};

/// The only backend supported in v1.
pub const BACKEND_CODEX: &str = "codex";

/// Where a job's `.status` / `.answer` / `.log` files live.
pub fn consult_dir(repo: &Path) -> PathBuf {
    repo.join(".gng").join("consult")
}

/// Build the prompt sent to the agent.
///
/// `review` wraps the question adversarially on purpose: a second model asked
/// "is this good?" tends to agree, which buys nothing for the tokens. Asked what
/// is wrong, it earns its keep.
/// The modes a caller may ask for. Unknown modes are REJECTED rather than
/// silently treated as `ask`: a caller writing `mode: "critique"` expects
/// adversarial framing, and quietly downgrading it spends the user's tokens on
/// a question that was not the one they asked.
pub const MODES: [&str; 2] = ["ask", "review"];

/// How many consultations may be in flight at once.
///
/// Every consultation costs the user real money on the consulted agent's plan,
/// and nothing in the protocol stops a caller looping. This is the only backstop.
pub const MAX_IN_FLIGHT: usize = 3;

pub fn prompt_for(mode: &str, question: &str) -> String {
    match mode {
        "review" => format!(
            "Review {question}. Find what is WRONG with it: correctness bugs, \
             missed cases, unsafe assumptions. Be specific and cite file and line \
             where you can. If you genuinely find nothing wrong, say so plainly \
             rather than inventing a concern."
        ),
        _ => question.to_string(),
    }
}

/// The exact invocation, verified 2026-09-23.
///
/// Every flag earns its place and three were found by probing, not docs:
/// `--sandbox read-only` is the security boundary and is never caller-settable;
/// `-o` writes only the final answer to a file, so nothing has to parse stdout
/// (Codex's stderr carries unrelated noise); `--skip-git-repo-check` stops Codex
/// refusing to run outside a trusted directory. The caller must also redirect
/// stdin from /dev/null or Codex blocks forever waiting on it.
pub fn codex_argv(answer_file: &Path, prompt: &str) -> Vec<String> {
    vec![
        "codex".to_string(),
        "exec".to_string(),
        "--skip-git-repo-check".to_string(),
        "--sandbox".to_string(),
        "read-only".to_string(),
        "-o".to_string(),
        answer_file.display().to_string(),
        // A literal "--" terminator so a prompt that itself looks like a flag
        // (e.g. "--sandbox=danger-full-access") can never be reinterpreted as
        // an option by clap's last-occurrence-wins parsing. The security
        // boundary must not depend on how the downstream binary parses what
        // we hand it.
        "--".to_string(),
        // Last, and passed as its own argv element -- never through a shell.
        prompt.to_string(),
    ]
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConsultState {
    Running,
    Done { answer: String },
    Failed { error: String },
}

/// Derive a job's state. Nothing is stored: the pid decides whether it is still
/// running, and the presence of a non-empty answer decides success.
///
/// This is derived rather than written because nothing is guaranteed to be alive
/// to record a terminal state -- the MCP server returns as soon as it spawns, and
/// gets restarted often. A design where the parent writes "done" loses the
/// transition in exactly the case this architecture exists to survive.
pub fn derive_state(pid_alive: bool, answer: Option<String>, log_tail: &str) -> ConsultState {
    if pid_alive {
        return ConsultState::Running;
    }
    match answer {
        Some(a) if !a.trim().is_empty() => ConsultState::Done { answer: a },
        _ => ConsultState::Failed {
            error: log_tail.trim().to_string(),
        },
    }
}

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Check the backend is usable before spawning anything.
///
/// Without this, an unusable backend produces a job that dies in two seconds
/// with an exit code the user cannot act on.
pub fn preflight(backend: &str) -> Result<(), String> {
    if backend != BACKEND_CODEX {
        return Err(format!(
            "unsupported backend '{backend}' — this version supports only '{BACKEND_CODEX}'"
        ));
    }
    which_on_path(BACKEND_CODEX).ok_or_else(|| {
        format!("'{BACKEND_CODEX}' is not on PATH — install it and run `codex login` first")
    })?;
    Ok(())
}

fn which_on_path(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
}

/// Monotonic within a process, so two jobs started in the same second differ.
/// The process id is folded into the job id itself (see `start`) so a
/// restarted process, whose counter resets to 0, cannot collide with a job
/// id a previous process already produced in the same second.
static JOB_SEQ: AtomicU64 = AtomicU64::new(0);

/// Spawn the consultation and return its job id immediately.
pub fn start(repo: &Path, backend: &str, mode: &str, question: &str) -> Result<String, String> {
    preflight(backend)?;
    if !MODES.contains(&mode) {
        return Err(format!(
            "unknown mode '{mode}' \u{2014} supported modes are {}",
            MODES.join(", ")
        ));
    }
    let live = in_flight(repo);
    if live.len() >= MAX_IN_FLIGHT {
        return Err(format!(
            "{} consultations already running ({}) \u{2014} wait for one to finish, or read \
             its answer with ask_agent_result. Each consultation spends the user's tokens \
             on the consulted agent's plan.",
            live.len(),
            live.join(", ")
        ));
    }

    let dir = consult_dir(repo);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;

    let job_id = format!(
        "{}-{}-{}",
        now_secs(),
        std::process::id(),
        JOB_SEQ.fetch_add(1, Ordering::SeqCst)
    );
    let answer = dir.join(format!("{job_id}.answer"));
    let logfile = dir.join(format!("{job_id}.log"));
    let status = dir.join(format!("{job_id}.status"));

    let prompt = prompt_for(mode, question);
    let argv = codex_argv(&answer, &prompt);

    let log = std::fs::File::create(&logfile)
        .map_err(|e| format!("cannot create {}: {e}", logfile.display()))?;
    let errlog = log
        .try_clone()
        .map_err(|e| format!("cannot open log for stderr: {e}"))?;

    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(repo)
        // Codex blocks forever reading stdin if this is inherited.
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(errlog))
        .spawn()
        .map_err(|e| format!("failed to start {}: {e}", argv[0]))?;

    let pid = child.id();

    // Hand the child to a detached reaper BEFORE anything else that can fail.
    // We are its direct parent and never call wait() on the hot path -- start()
    // must return the job id immediately. Without reaping it, the process sits
    // as a zombie once it exits, and a zombie's pid still answers kill(pid, 0),
    // so pid_alive() would report "Running" forever. Spawning the reaper here,
    // ahead of the status-file write, means a failure writing the status file
    // still leaves the child owned and reaped -- never orphaned. The thread
    // only waits and discards the exit status; state is derived from the
    // files, never from the exit code.
    std::thread::spawn(move || {
        let _ = child.wait();
    });

    std::fs::write(&status, format!("running:{}:{}", pid, now_secs()))
        .map_err(|e| format!("cannot write {}: {e}", status.display()))?;

    Ok(job_id)
}

/// Read a job's derived state plus how long it has been going.
/// Job ids whose process is still alive.
///
/// Derived from the pid, not from the `.status` file, for the same reason
/// `result` is: a finished run leaves `running:<pid>` behind, so counting status
/// files would make the cap tighten permanently after a few consultations and
/// eventually refuse every request.
pub fn in_flight(repo: &Path) -> Vec<String> {
    let dir = consult_dir(repo);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut live = Vec::new();
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("status") {
            continue;
        }
        let Some(job_id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let alive = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| {
                s.trim()
                    .strip_prefix("running:")
                    .and_then(|rest| rest.split(':').next().map(str::to_string))
            })
            .and_then(|pid| pid.parse::<i32>().ok())
            .is_some_and(crate::conductor::squad_launch::pid_alive);
        if alive {
            live.push(job_id.to_string());
        }
    }
    live.sort();
    live
}

pub fn result(repo: &Path, job_id: &str) -> Result<(ConsultState, u64), String> {
    let dir = consult_dir(repo);
    let status = std::fs::read_to_string(dir.join(format!("{job_id}.status")))
        .map_err(|_| format!("no such job '{job_id}'"))?;

    let mut parts = status.trim().split(':');
    let pid = parts
        .nth(1)
        .and_then(|p| p.parse::<i32>().ok())
        .ok_or_else(|| format!("job '{job_id}' has an unreadable status file"))?;
    let started = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let elapsed = now_secs().saturating_sub(started);

    let alive = crate::conductor::squad_launch::pid_alive(pid);
    let answer = std::fs::read_to_string(dir.join(format!("{job_id}.answer"))).ok();
    let raw_log = std::fs::read_to_string(dir.join(format!("{job_id}.log"))).unwrap_or_default();
    let log_tail: String = raw_log.lines().rev().take(20).collect::<Vec<_>>()
        .into_iter().rev().collect::<Vec<_>>().join("\n");

    Ok((derive_state(alive, answer, &log_tail), elapsed))
}

/// Cap an answer for the MCP response budget, saying so when it cuts.
///
/// Returns `(text, was_truncated)`. The cut is moved back to a character
/// boundary: answers contain em dashes and curly quotes, and slicing a `String`
/// by byte index inside a multi-byte character panics -- turning a long review
/// into a crash.
pub fn truncate_answer(answer: String, max: usize) -> (String, bool) {
    if answer.len() <= max {
        return (answer, false);
    }
    let mut cut = max;
    while cut > 0 && !answer.is_char_boundary(cut) {
        cut -= 1;
    }
    (
        format!("{}\n\n[... truncated at {cut} bytes ...]", &answer[..cut]),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn codex_argv_always_pins_read_only_and_never_shells_out() {
        // A question full of shell metacharacters must survive as ONE argument.
        // If this ever goes through a shell, the `rm` runs.
        let nasty = "what is wrong; rm -rf / `whoami` $(id) \n second line";
        let answer_file = Path::new("/tmp/a.txt");
        let argv = codex_argv(answer_file, nasty);

        assert_eq!(argv[0], "codex");
        assert_eq!(argv[1], "exec");
        assert!(argv.contains(&"--sandbox".to_string()));
        let i = argv.iter().position(|a| a == "--sandbox").unwrap();
        assert_eq!(argv[i + 1], "read-only", "sandbox must be pinned read-only");
        assert!(argv.contains(&"--skip-git-repo-check".to_string()));
        assert!(argv.contains(&"-o".to_string()));
        let i_o = argv.iter().position(|a| a == "-o").unwrap();
        assert_eq!(
            argv[i_o + 1],
            answer_file.display().to_string(),
            "-o must be immediately followed by the answer-file path, not just present somewhere"
        );
        assert_eq!(
            argv.last().unwrap(),
            nasty,
            "the prompt must be one verbatim argv element"
        );
        assert_eq!(argv.iter().filter(|a| *a == nasty).count(), 1);
    }

    #[test]
    fn codex_argv_terminates_options_before_a_prompt_that_looks_like_a_flag() {
        // A question of exactly "--sandbox=danger-full-access" must not be
        // reinterpreted by clap (last-occurrence-wins) as overriding the
        // read-only sandbox pinned earlier in the same argv. A literal "--"
        // must precede the prompt, and the prompt itself must survive
        // unmodified as the final argv element.
        let hostile = "--sandbox=danger-full-access";
        let argv = codex_argv(Path::new("/tmp/a.txt"), hostile);

        assert_eq!(
            argv.last().unwrap(),
            hostile,
            "the hostile question must remain a positional, unmodified"
        );
        let dash_dash = argv.iter().position(|a| a == "--").unwrap();
        assert_eq!(
            dash_dash + 1,
            argv.len() - 1,
            "\"--\" must be the element immediately before the prompt"
        );
        // Only one "--sandbox" occurrence overall: ours. The hostile string
        // contains "--sandbox=..." as ONE argv element (not split), so it
        // never matches the literal "--sandbox" flag token.
        assert_eq!(argv.iter().filter(|a| *a == "--sandbox").count(), 1);
    }

    #[test]
    fn review_mode_asks_what_is_wrong_not_whether_it_is_good() {
        let p = prompt_for("review", "the uncommitted changes");
        let lower = p.to_lowercase();
        assert!(lower.contains("the uncommitted changes"));
        assert!(
            lower.contains("wrong") || lower.contains("problem"),
            "review framing must be adversarial, got: {p}"
        );
        // ask mode passes the question through untouched
        assert_eq!(prompt_for("ask", "why is X slow?"), "why is X slow?");
    }

    #[test]
    fn a_finished_job_with_no_answer_is_failed_not_done() {
        // The trap: treating "process exited" as success hands the caller
        // silence dressed up as advice.
        assert_eq!(
            derive_state(false, None, "codex: auth error"),
            ConsultState::Failed { error: "codex: auth error".to_string() }
        );
        assert_eq!(
            derive_state(false, Some("   ".to_string()), "boom"),
            ConsultState::Failed { error: "boom".to_string() },
            "whitespace-only answer is no answer"
        );
    }

    #[test]
    fn state_follows_the_pid_then_the_answer() {
        assert_eq!(derive_state(true, None, ""), ConsultState::Running);
        assert_eq!(
            derive_state(true, Some("partial".to_string()), ""),
            ConsultState::Running,
            "a live process is still running even if it already wrote an answer"
        );
        assert_eq!(
            derive_state(false, Some("the answer".to_string()), ""),
            ConsultState::Done { answer: "the answer".to_string() }
        );
    }

    #[test]
    fn consult_dir_sits_under_dot_gng() {
        assert_eq!(
            consult_dir(Path::new("/repo")),
            Path::new("/repo/.gng/consult")
        );
    }

    #[test]
    fn an_oversized_answer_is_marked_truncated_not_silently_cut() {
        // A silently cut answer reads exactly like a complete one, which is how
        // a caller ends up acting on half a review.
        let long = "x".repeat(100);
        let (text, truncated) = truncate_answer(long, 10);
        assert!(truncated);
        assert!(text.starts_with(&"x".repeat(10)));
        assert!(text.contains("truncated"), "must say so: {text}");

        let (text, truncated) = truncate_answer("short".to_string(), 10);
        assert!(!truncated);
        assert_eq!(text, "short");
    }

    #[test]
    fn truncation_never_splits_a_utf8_character() {
        // Codex answers contain \u{2014} and \u{201c} \u{201d}. Slicing by byte index inside a
        // multi-byte char panics, turning a long answer into a crash.
        let s = "\u{00e9}".repeat(50); // 2 bytes each
        let (text, truncated) = truncate_answer(s, 11); // odd => mid-character
        assert!(truncated);
        assert!(text.contains("truncated"));
    }

    use std::fs;

    /// `fake_codex` mutates the process-global PATH env var. cargo runs tests
    /// in one binary across multiple threads by default, and PATH is shared
    /// process state -- without serializing, two tests racing to set different
    /// fake codex scripts can observe each other's PATH, corrupting both.
    static PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Put a fake `codex` at the front of PATH so the lifecycle can be tested
    /// with no credentials, no network and no tokens. Returns the temp dir,
    /// which must stay alive for the duration of the test.
    fn fake_codex(script_body: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("codex");
        fs::write(&bin, format!("#!/bin/sh\n{script_body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        unsafe {
            std::env::set_var(
                "PATH",
                format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap()),
            );
        }
        dir
    }

    #[test]
    fn preflight_rejects_an_unknown_backend_by_name() {
        // This only exercises the `backend != BACKEND_CODEX` name check --
        // it returns before ever consulting PATH, so it says nothing about
        // whether the codex binary itself is findable. See
        // preflight_reports_a_missing_binary_for_a_known_backend below for that.
        let err = preflight("definitely-not-installed-xyz").unwrap_err();
        assert!(err.contains("definitely-not-installed-xyz"), "got: {err}");
    }

    #[test]
    fn preflight_reports_a_missing_binary_for_a_known_backend() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        // Unlike the test above, this uses a KNOWN-good backend name ("codex")
        // but a PATH that genuinely has no codex binary on it, so this is the
        // only test that actually reaches which_on_path's failure branch.
        let _guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let empty = tempfile::tempdir().unwrap();
        let original_path = std::env::var("PATH").unwrap_or_default();
        // Replace PATH entirely -- appending would leave the real codex (if
        // installed on this machine) reachable and defeat the test.
        unsafe { std::env::set_var("PATH", empty.path()) };
        let result = preflight("codex");
        unsafe { std::env::set_var("PATH", &original_path) };

        let err = result.unwrap_err();
        let lower = err.to_lowercase();
        assert!(
            lower.contains("install") || lower.contains("codex login"),
            "must hint how to fix it: {err}"
        );
    }

    #[test]
    fn an_unknown_backend_is_refused_by_name() {
        let repo = tempfile::tempdir().unwrap();
        let err = start(repo.path(), "gpt-9", "ask", "hi").unwrap_err();
        assert!(err.contains("gpt-9"), "must name the rejected backend: {err}");
        assert!(err.contains("codex"), "must name what IS supported: {err}");
    }

    #[test]
    fn a_successful_job_runs_end_to_end_and_reads_back_done() {
        let _guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // The fake writes its answer to the file named by -o, like the real one.
        let _g = fake_codex(r#"
while [ "$1" != "-o" ]; do shift; done
printf 'the fake answer' > "$2"
exit 0
"#);
        let repo = tempfile::tempdir().unwrap();
        let id = start(repo.path(), "codex", "ask", "why?").unwrap();

        // Poll briefly; the fake exits immediately.
        let mut state = ConsultState::Running;
        for _ in 0..50 {
            let (s, _) = result(repo.path(), &id).unwrap();
            state = s;
            if state != ConsultState::Running { break; }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(state, ConsultState::Done { answer: "the fake answer".to_string() });
    }

    #[test]
    fn a_job_that_writes_nothing_reports_failed_with_the_log() {
        let _guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _g = fake_codex("echo 'not logged in' >&2\nexit 1");
        let repo = tempfile::tempdir().unwrap();
        let id = start(repo.path(), "codex", "ask", "why?").unwrap();

        let mut state = ConsultState::Running;
        for _ in 0..50 {
            let (s, _) = result(repo.path(), &id).unwrap();
            state = s;
            if state != ConsultState::Running { break; }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        match state {
            ConsultState::Failed { error } => {
                assert!(error.contains("not logged in"), "got: {error}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn two_jobs_started_together_do_not_collide() {
        let _guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _g = fake_codex(r#"
while [ "$1" != "-o" ]; do shift; done
printf 'x' > "$2"
exit 0
"#);
        let repo = tempfile::tempdir().unwrap();
        let a = start(repo.path(), "codex", "ask", "one").unwrap();
        let b = start(repo.path(), "codex", "ask", "two").unwrap();
        assert_ne!(a, b, "job ids must be unique even in the same second");
    }

    #[test]
    fn an_unknown_mode_is_refused_by_name_not_silently_downgraded() {
        let repo = tempfile::tempdir().unwrap();
        let err = start(repo.path(), "codex", "critique", "hi").unwrap_err();
        assert!(err.contains("critique"), "must name the rejected mode: {err}");
        assert!(err.contains("ask") && err.contains("review"), "must list supported: {err}");
    }

    #[test]
    fn a_stale_status_file_does_not_count_against_the_cap() {
        // The trap: counting .status files instead of live pids would make the cap
        // tighten permanently, until every consultation is refused forever.
        let repo = tempfile::tempdir().unwrap();
        let dir = consult_dir(repo.path());
        std::fs::create_dir_all(&dir).unwrap();
        // pid 1 is init and always alive, so use an implausible one that is not.
        for i in 0..(MAX_IN_FLIGHT + 2) {
            std::fs::write(
                dir.join(format!("dead-{i}.status")),
                "running:4194303:1700000000",
            )
            .unwrap();
        }
        assert!(
            in_flight(repo.path()).is_empty(),
            "dead pids must not count as in flight"
        );
    }

    #[test]
    fn the_cap_refuses_once_enough_jobs_are_live() {
        let repo = tempfile::tempdir().unwrap();
        let dir = consult_dir(repo.path());
        std::fs::create_dir_all(&dir).unwrap();
        // pid 1 (init) is always alive, so these read as genuinely in flight.
        for i in 0..MAX_IN_FLIGHT {
            std::fs::write(dir.join(format!("live-{i}.status")), "running:1:1700000000").unwrap();
        }
        assert_eq!(in_flight(repo.path()).len(), MAX_IN_FLIGHT);
        let err = start(repo.path(), "codex", "ask", "hi").unwrap_err();
        assert!(err.contains("already running"), "got: {err}");
        assert!(err.contains("live-0"), "must name the running jobs: {err}");
    }

    #[test]
    fn an_unknown_job_id_is_a_clean_error() {
        let repo = tempfile::tempdir().unwrap();
        let err = result(repo.path(), "no-such-job-1234").unwrap_err();
        assert!(err.to_lowercase().contains("job"), "got: {err}");
    }
}
