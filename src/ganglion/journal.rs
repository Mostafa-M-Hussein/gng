use crate::ganglion::book::Chapter;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionPtr {
    pub session_id: String,
    pub transcript_path: String,
}

fn journal_dir(repo: &Path) -> std::path::PathBuf {
    repo.join(".ganglion").join("journal")
}

/// Append one chapter to the session's append-only JSONL log.
pub fn append_chapter(
    repo: &Path,
    session_id: &str,
    text: &str,
    tags: Vec<String>,
    sub: Option<String>,
    now: &str,
) -> Result<()> {
    use std::io::Write;
    let head_ref = git_head(repo).unwrap_or_default();
    let chapter = Chapter {
        ts: now.to_string(),
        head_ref,
        text: text.to_string(),
        tags,
        sub,
    };
    let dir = journal_dir(repo);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{session_id}.jsonl"));
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{}", serde_json::to_string(&chapter)?)?;
    Ok(())
}

/// Read all chapters for a session, in order. Malformed lines are skipped.
pub fn drain_session(repo: &Path, session_id: &str) -> Result<Vec<Chapter>> {
    let path = journal_dir(repo).join(format!("{session_id}.jsonl"));
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Ok(vec![]);
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(c) = serde_json::from_str::<Chapter>(line) {
            out.push(c);
        }
    }
    Ok(out)
}

/// Remove a session's journal file after its chapters have been captured into a book.
/// Missing file is not an error.
pub fn clear_session(repo: &Path, session_id: &str) -> Result<()> {
    let path = journal_dir(repo).join(format!("{session_id}.jsonl"));
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn write_session_ptr(repo: &Path, ptr: &SessionPtr) -> Result<()> {
    let gdir = repo.join(".ganglion");
    std::fs::create_dir_all(&gdir)?;
    std::fs::write(
        gdir.join("session.json"),
        serde_json::to_string_pretty(ptr)?,
    )?;
    Ok(())
}

pub fn read_session_ptr(repo: &Path) -> Option<SessionPtr> {
    let raw = std::fs::read_to_string(repo.join(".ganglion").join("session.json")).ok()?;
    serde_json::from_str(&raw).ok()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_then_drain_preserves_order_and_skips_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        append_chapter(
            repo,
            "sid1",
            "first decision",
            vec![],
            None,
            "2026-07-02T10:00:00Z",
        )
        .unwrap();
        append_chapter(
            repo,
            "sid1",
            "second decision",
            vec!["gate".into()],
            None,
            "2026-07-02T10:01:00Z",
        )
        .unwrap();
        // inject a malformed line
        let jf = repo.join(".ganglion").join("journal").join("sid1.jsonl");
        let mut existing = std::fs::read_to_string(&jf).unwrap();
        existing.push_str("{not json}\n");
        std::fs::write(&jf, existing).unwrap();

        let chapters = drain_session(repo, "sid1").unwrap();
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].text, "first decision");
        assert_eq!(chapters[1].text, "second decision");
        assert_eq!(chapters[1].tags, vec!["gate".to_string()]);
    }

    #[test]
    fn append_chapter_with_sub_round_trips_through_drain_session() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        append_chapter(
            repo,
            "sid-sub",
            "chose approach A",
            vec![],
            Some("auth-flow".to_string()),
            "2026-07-02T10:00:00Z",
        )
        .unwrap();
        append_chapter(
            repo,
            "sid-sub",
            "ungrouped chapter",
            vec![],
            None,
            "2026-07-02T10:01:00Z",
        )
        .unwrap();

        let chapters = drain_session(repo, "sid-sub").unwrap();
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].sub, Some("auth-flow".to_string()));
        assert_eq!(chapters[1].sub, None);
    }

    #[test]
    fn drain_missing_session_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(drain_session(dir.path(), "nope").unwrap().is_empty());
    }

    #[test]
    fn session_ptr_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let ptr = SessionPtr {
            session_id: "sid1".into(),
            transcript_path: "/t/x.jsonl".into(),
        };
        write_session_ptr(dir.path(), &ptr).unwrap();
        let back = read_session_ptr(dir.path()).unwrap();
        assert_eq!(back.session_id, "sid1");
        assert_eq!(back.transcript_path, "/t/x.jsonl");
    }
}
