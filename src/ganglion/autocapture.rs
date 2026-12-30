use crate::ganglion::Ganglion;
use anyhow::Result;
use std::path::Path;

use crate::ganglion::book::{BookMeta, assemble};
use crate::ganglion::{journal, markers, read_all, timeline, transcript};

#[derive(Debug, Clone)]
pub struct StopPayload {
    pub session_id: String,
    pub transcript_path: String,
}

pub fn parse_stop_payload(stdin_json: &str) -> StopPayload {
    let v: serde_json::Value = serde_json::from_str(stdin_json).unwrap_or(serde_json::Value::Null);
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    StopPayload {
        session_id: get("session_id"),
        transcript_path: get("transcript_path"),
    }
}

fn git_head(repo: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The subject line of HEAD's commit — a human-grounded feature name for auto-capture.
fn head_commit_subject(repo: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["log", "-1", "--format=%s"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// True if HEAD differs from the most recent Ganglion's head_ref (the dedup gate).
pub fn head_advanced(repo: &Path) -> bool {
    let Some(head) = git_head(repo) else {
        return false;
    };
    match timeline(read_all(repo).unwrap_or_default()).first() {
        Some(last) if !last.head_ref.is_empty() => last.head_ref != head,
        _ => true,
    }
}

/// Orchestrate an auto-capture. Returns Ok(None) when gated out (no new commits).
pub async fn auto_capture(
    repo: &Path,
    payload: &StopPayload,
    provider: &dyn crate::llm::TextProvider,
    now: &str,
) -> Result<Option<Ganglion>> {
    if !head_advanced(repo) {
        return Ok(None);
    }
    let preface = if payload.transcript_path.is_empty() {
        String::new()
    } else {
        let text = transcript::parse_transcript(
            Path::new(&payload.transcript_path),
            transcript::DEFAULT_TRANSCRIPT_CAP,
        );
        transcript::summarize_session(provider, &text)
    };
    let cli_chapters = journal::drain_session(repo, &payload.session_id).unwrap_or_default();
    // Inline #GG: markers (opt-in via GL_GANGLION_MARKERS) — best-effort: any scan
    // failure (not a git repo, unresolvable range, etc.) falls back to cli_chapters
    // alone, never breaks the capture. base_ref/head_ref mirror capture()'s own
    // derivation (via the shared crate::ganglion::base_ref_head_ref helper), so a
    // lifted marker can never be re-lifted into a later capture's book.
    let chapters = if markers::markers_enabled() {
        let (base_ref, head_ref) = crate::ganglion::base_ref_head_ref(repo);
        let marker_chapters = markers::to_chapters(markers::scan_range(
            repo,
            &base_ref,
            &head_ref,
            markers::DEFAULT_MARKER_CAP,
        ));
        markers::merge_chapters(cli_chapters, marker_chapters)
    } else {
        cli_chapters
    };
    if preface.is_empty() && chapters.is_empty() {
        return Ok(None); // nothing to record
    }
    let book = assemble(
        &chapters,
        &preface,
        &BookMeta {
            name: "session".into(),
        },
    );
    let name = head_commit_subject(repo);
    let g = crate::ganglion::capture::capture(
        repo,
        name.clone(),
        name.clone(),
        provider,
        now,
        vec![],
        vec![],
        None,
        Some(book),
    )
    .await?;
    let _ = journal::clear_session(repo, &payload.session_id);
    Ok(Some(g))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(repo: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        sh(p, &["init", "-q"]);
        sh(p, &["config", "user.email", "t@t"]);
        sh(p, &["config", "user.name", "t"]);
        std::fs::write(p.join("a.txt"), "1").unwrap();
        sh(p, &["add", "."]);
        sh(p, &["commit", "-q", "-m", "c1"]);
        dir
    }

    #[test]
    fn head_advanced_true_when_no_prior_ganglion() {
        let dir = init_repo();
        assert!(head_advanced(dir.path()));
    }

    #[test]
    fn head_advanced_false_when_head_matches_last_ganglion() {
        let dir = init_repo();
        let head = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        let g = Ganglion {
            id: "gg_1".into(),
            name: "x".into(),
            summary: String::new(),
            created_at: "t".into(),
            base_ref: String::new(),
            branch: "ganglion/x".into(),
            head_ref: head,
            symbols: vec![],
            parent: None,
            intent: None,
            include_files: vec![],
            exclude_symbols: vec![],
            notes: None,
            state: crate::ganglion::State::Present,
        };
        crate::ganglion::write_descriptor(dir.path(), &g).unwrap();
        assert!(!head_advanced(dir.path()));
    }

    #[test]
    fn parse_stop_payload_reads_fields() {
        let p = parse_stop_payload(r#"{"session_id":"sid9","transcript_path":"/t/x.jsonl"}"#);
        assert_eq!(p.session_id, "sid9");
        assert_eq!(p.transcript_path, "/t/x.jsonl");
    }

    #[tokio::test]
    async fn auto_capture_names_from_commit_subject_not_llm() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let dir = init_repo();
        let _home = crate::local_memory::home_lock();
        let _home_guard = crate::local_memory::guard_home();
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        let repo = dir.path();
        std::fs::write(repo.join("pay.txt"), "x").unwrap();
        sh(repo, &["add", "."]);
        sh(repo, &["commit", "-q", "-m", "implement payment retry"]);
        crate::ganglion::journal::append_chapter(
            repo,
            "sidN",
            "why retry",
            vec![],
            None,
            "2026-07-02T10:00:00Z",
        )
        .unwrap();
        let payload = StopPayload {
            session_id: "sidN".into(),
            transcript_path: String::new(),
        };
        let g = auto_capture(repo, &payload, &FakeProvider, "2026-07-02T10:01:00Z")
            .await
            .unwrap()
            .expect("captured");
        assert_eq!(
            g.name, "implement payment retry",
            "name must come from the commit subject, not the LLM"
        );
        assert_eq!(
            g.summary, "implement payment retry",
            "summary must be grounded in the commit subject, not the LLM"
        );
        assert!(
            g.branch.contains("payment-retry"),
            "branch should slug the grounded name, got {}",
            g.branch
        );
    }

    struct FakeProvider;
    impl crate::llm::TextProvider for FakeProvider {
        fn generate(&self, _s: &str, _u: &str, _m: usize) -> anyhow::Result<String> {
            Ok("NAME: book feature\nSUMMARY: adds books\n- decided sidecar journal".into())
        }
        fn model_id(&self) -> &str {
            "fake"
        }
    }

    #[tokio::test]
    async fn chapters_flow_into_captured_book() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let dir = init_repo();
        let _home = crate::local_memory::home_lock();
        let _home_guard = crate::local_memory::guard_home();
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        let repo = dir.path();
        // advance HEAD beyond any (nonexistent) prior ganglion
        std::fs::write(repo.join("b.txt"), "2").unwrap();
        sh(repo, &["add", "."]);
        sh(repo, &["commit", "-q", "-m", "c2"]);

        crate::ganglion::journal::append_chapter(
            repo,
            "sidX",
            "Chose sidecar journal over inline markers.",
            vec![],
            None,
            "2026-07-02T10:00:00Z",
        )
        .unwrap();

        let payload = StopPayload {
            session_id: "sidX".into(),
            transcript_path: String::new(),
        };
        let g = auto_capture(repo, &payload, &FakeProvider, "2026-07-02T10:10:00Z")
            .await
            .unwrap()
            .expect("should capture");

        let notes = g.notes.expect("book in notes");
        assert!(notes.contains("Chose sidecar journal"));
        let parsed = crate::ganglion::book::parse(&notes);
        assert_eq!(parsed.chapters.len(), 1);

        // second run with HEAD unchanged is a no-op (dedup)
        let g2 = auto_capture(repo, &payload, &FakeProvider, "2026-07-02T10:11:00Z")
            .await
            .unwrap();
        assert!(g2.is_none(), "unchanged HEAD must not re-capture");
    }

    #[tokio::test]
    async fn second_capture_excludes_prior_chapters() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let dir = init_repo();
        let _home = crate::local_memory::home_lock();
        let _home_guard = crate::local_memory::guard_home();
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        let repo = dir.path();
        std::fs::write(repo.join("f1.txt"), "1").unwrap();
        sh(repo, &["add", "."]);
        sh(repo, &["commit", "-q", "-m", "c1"]);
        crate::ganglion::journal::append_chapter(
            repo,
            "sidY",
            "CHAPTER-ONE-alpha",
            vec![],
            None,
            "2026-07-02T10:00:00Z",
        )
        .unwrap();
        let payload = StopPayload {
            session_id: "sidY".into(),
            transcript_path: String::new(),
        };
        let g1 = auto_capture(repo, &payload, &FakeProvider, "2026-07-02T10:01:00Z")
            .await
            .unwrap()
            .expect("g1");
        assert!(g1.notes.as_ref().unwrap().contains("CHAPTER-ONE-alpha"));
        // journal cleared after a successful capture
        assert!(
            crate::ganglion::journal::drain_session(repo, "sidY")
                .unwrap()
                .is_empty(),
            "journal must be cleared after capture"
        );
        // new commit advances HEAD; a NEW chapter is added
        std::fs::write(repo.join("f2.txt"), "2").unwrap();
        sh(repo, &["add", "."]);
        sh(repo, &["commit", "-q", "-m", "c2"]);
        crate::ganglion::journal::append_chapter(
            repo,
            "sidY",
            "CHAPTER-TWO-beta",
            vec![],
            None,
            "2026-07-02T10:02:00Z",
        )
        .unwrap();
        let g2 = auto_capture(repo, &payload, &FakeProvider, "2026-07-02T10:03:00Z")
            .await
            .unwrap()
            .expect("g2");
        let n2 = g2.notes.as_ref().unwrap();
        assert!(
            n2.contains("CHAPTER-TWO-beta"),
            "g2 must carry its own chapter"
        );
        assert!(
            !n2.contains("CHAPTER-ONE-alpha"),
            "g2 must NOT re-embed prior chapters"
        );
    }

    struct PanicProvider;
    impl crate::llm::TextProvider for PanicProvider {
        fn generate(&self, _s: &str, _u: &str, _m: usize) -> anyhow::Result<String> {
            panic!("LLM must not be called when name+summary are grounded");
        }
        fn model_id(&self) -> &str {
            "panic"
        }
    }

    #[tokio::test]
    async fn auto_capture_skips_llm_when_grounded() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let dir = init_repo();
        let _home = crate::local_memory::home_lock();
        let _home_guard = crate::local_memory::guard_home();
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        let repo = dir.path();
        std::fs::write(repo.join("g.txt"), "1").unwrap();
        sh(repo, &["add", "."]);
        sh(repo, &["commit", "-q", "-m", "add caching layer"]);
        crate::ganglion::journal::append_chapter(
            repo,
            "sidP",
            "why cache",
            vec![],
            None,
            "2026-07-02T10:00:00Z",
        )
        .unwrap();
        let payload = StopPayload {
            session_id: "sidP".into(),
            transcript_path: String::new(),
        };
        // transcript_path empty -> no preface LLM call; grounded name+summary -> no capture() LLM call.
        let g = auto_capture(repo, &payload, &PanicProvider, "2026-07-02T10:01:00Z")
            .await
            .unwrap()
            .expect("captured");
        assert_eq!(g.name, "add caching layer");
        assert_eq!(g.summary, "add caching layer");
    }

    fn prior_ganglion_at(repo: &Path, head_ref: &str, created_at: &str) {
        let g = Ganglion {
            id: "gg_prior".into(),
            name: "prior".into(),
            summary: String::new(),
            created_at: created_at.into(),
            base_ref: String::new(),
            branch: "ganglion/prior".into(),
            head_ref: head_ref.into(),
            symbols: vec![],
            parent: None,
            intent: None,
            include_files: vec![],
            exclude_symbols: vec![],
            notes: None,
            state: crate::ganglion::State::Present,
        };
        crate::ganglion::write_descriptor(repo, &g).unwrap();
    }

    #[tokio::test]
    async fn auto_capture_lifts_inline_marker_when_markers_enabled() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let dir = init_repo();
        let _home = crate::local_memory::home_lock();
        let _home_guard = crate::local_memory::guard_home();
        unsafe {
            std::env::set_var("HOME", dir.path());
            std::env::set_var("GL_GANGLION_MARKERS", "1");
        }
        let repo = dir.path();
        // A prior Ganglion pins base_ref to the first commit, so the marker added
        // in the second commit actually falls inside the scanned base..head range
        // (mirrors how capture()'s own base_ref chaining works incrementally).
        let first_head = git_head(repo).unwrap();
        prior_ganglion_at(repo, &first_head, "2026-07-02T09:00:00Z");
        std::fs::write(
            repo.join("g.rs"),
            "fn main() {}\n// #GG: chose inline markers over a sidecar journal\n",
        )
        .unwrap();
        sh(repo, &["add", "."]);
        sh(repo, &["commit", "-q", "-m", "add inline marker"]);
        let payload = StopPayload {
            session_id: "sidM".into(),
            transcript_path: String::new(),
        };

        let g = auto_capture(repo, &payload, &PanicProvider, "2026-07-02T10:01:00Z")
            .await
            .unwrap()
            .expect("captured");
        let notes = g.notes.clone().unwrap_or_default();
        unsafe {
            std::env::remove_var("GL_GANGLION_MARKERS");
        }
        assert!(
            notes.contains("chose inline markers over a sidecar journal"),
            "book notes must contain the lifted marker text: {notes}"
        );
    }

    #[tokio::test]
    async fn auto_capture_markers_disabled_by_default_no_scan() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let dir = init_repo();
        let _home = crate::local_memory::home_lock();
        let _home_guard = crate::local_memory::guard_home();
        unsafe {
            std::env::set_var("HOME", dir.path());
            std::env::remove_var("GL_GANGLION_MARKERS");
        }
        let repo = dir.path();
        let first_head = git_head(repo).unwrap();
        prior_ganglion_at(repo, &first_head, "2026-07-02T09:00:00Z");
        std::fs::write(
            repo.join("g.rs"),
            "fn main() {}\n// #GG: this marker must not be lifted when the gate is off\n",
        )
        .unwrap();
        sh(repo, &["add", "."]);
        sh(repo, &["commit", "-q", "-m", "add inline marker, gate off"]);
        crate::ganglion::journal::append_chapter(
            repo,
            "sidN",
            "an ordinary cli chapter",
            vec![],
            None,
            "2026-07-02T10:00:00Z",
        )
        .unwrap();
        let payload = StopPayload {
            session_id: "sidN".into(),
            transcript_path: String::new(),
        };

        let g = auto_capture(repo, &payload, &PanicProvider, "2026-07-02T10:01:00Z")
            .await
            .unwrap()
            .expect("captured");
        let notes = g.notes.clone().unwrap_or_default();
        assert!(
            !notes.contains("this marker must not be lifted"),
            "with the gate off, behavior must be identical to pre-marker-scan: {notes}"
        );
        assert!(notes.contains("an ordinary cli chapter"));
    }
}
