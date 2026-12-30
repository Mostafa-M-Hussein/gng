//! Ganglion — features as portable, branch-backed, removable objects.
//!
//! First slice: the object + local ops (save / log / rollback / pull / push).
//! Gated behind `GL_GANGLION` (default off). See the design spec.

pub mod autocapture;
pub mod book;
pub mod book_pager;
pub mod book_render;
pub mod capture;
pub mod hook;
pub mod impact;
pub mod journal;
pub mod markers;
pub mod ops;
pub mod recall;
pub mod remote;
pub mod transcript;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Is the Ganglion feature enabled? Reads `GL_GANGLION` (default off).
pub fn ganglion_enabled() -> bool {
    std::env::var("GL_GANGLION")
        .map(|v| {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on")
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Present,
    RolledBack,
}

/// A portable feature-object. No absolute paths or machine state — moves between
/// repos/users unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ganglion {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub created_at: String,
    pub base_ref: String,
    pub branch: String,
    pub head_ref: String,
    #[serde(default)]
    pub symbols: Vec<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub intent: Option<String>,
    #[serde(default)]
    pub include_files: Vec<String>,
    #[serde(default)]
    pub exclude_symbols: Vec<String>,
    #[serde(default)]
    pub notes: Option<String>,
    pub state: State,
}

/// Filesystem/branch-safe slug. Never empty (falls back to "feature").
pub fn slug_name(name: &str) -> String {
    let lowered: String = name
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let trimmed = lowered.trim_matches('-');
    // collapse runs of '-'
    let mut out = String::new();
    let mut prev_dash = false;
    for c in trimmed.chars() {
        if c == '-' {
            if !prev_dash {
                out.push(c);
            }
            prev_dash = true;
        } else {
            out.push(c);
            prev_dash = false;
        }
    }
    if out.is_empty() {
        "feature".to_string()
    } else {
        out
    }
}

/// Write `<dir>/.ganglion/<id>.json`.
pub fn write_descriptor(dir: &Path, g: &Ganglion) -> Result<()> {
    let gdir = dir.join(".ganglion");
    std::fs::create_dir_all(&gdir)?;
    let json = serde_json::to_string_pretty(g)?;
    std::fs::write(gdir.join(format!("{}.json", g.id)), json)?;
    Ok(())
}

/// Read every descriptor under `<dir>/.ganglion/`. Missing dir -> empty (not an error).
pub fn read_all(dir: &Path) -> Result<Vec<Ganglion>> {
    let gdir = dir.join(".ganglion");
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&gdir) else {
        return Ok(out);
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) == Some("json") {
            if let Ok(raw) = std::fs::read_to_string(&p) {
                if let Ok(g) = serde_json::from_str::<Ganglion>(&raw) {
                    out.push(g);
                }
            }
        }
    }
    Ok(out)
}

/// Newest-first order: follow the parent chain from the leaf (a Ganglion no other
/// lists as parent); fall back to `created_at` descending for orphans.
pub fn timeline(mut gs: Vec<Ganglion>) -> Vec<Ganglion> {
    use std::collections::{HashMap, HashSet};
    let by_id: HashMap<String, Ganglion> = gs.iter().cloned().map(|g| (g.id.clone(), g)).collect();
    let parents: HashSet<String> = gs.iter().filter_map(|g| g.parent.clone()).collect();
    // leaf = not anyone's parent
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    if let Some(leaf) = gs.iter().find(|g| !parents.contains(&g.id)).cloned() {
        let mut cur = Some(leaf.id.clone());
        while let Some(id) = cur {
            if !visited.insert(id.clone()) {
                break; // cycle guard
            }
            if let Some(g) = by_id.get(&id) {
                chain.push(g.clone());
                cur = g.parent.clone();
            } else {
                break;
            }
        }
    }
    // append any orphans not in the chain, newest created_at first
    let in_chain: HashSet<String> = chain.iter().map(|g| g.id.clone()).collect();
    gs.retain(|g| !in_chain.contains(&g.id));
    gs.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    chain.extend(gs);
    chain
}

/// Current time as ISO-8601 (injected into capture so pure code stays deterministic).
pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Derive `(base_ref, head_ref)` the same way `capture::capture` does: `head_ref`
/// is the current `HEAD`; `base_ref` is the most recent Ganglion's `head_ref`
/// (chaining captures incrementally), falling back to a merge-base with the
/// default branch when there is no prior Ganglion. Shared by `autocapture`'s
/// marker scan and `gg strip-markers`'s default range so both agree with
/// `capture()` on what counts as "already captured".
pub fn base_ref_head_ref(repo: &Path) -> (String, String) {
    fn git_out(repo: &Path, args: &[&str]) -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
    let head_ref = git_out(repo, &["rev-parse", "HEAD"]).unwrap_or_default();
    let existing = timeline(read_all(repo).unwrap_or_default());
    let base_ref = match existing.first() {
        Some(prev) if !prev.head_ref.is_empty() => prev.head_ref.clone(),
        _ => {
            let def = crate::conductor::default_base_branch(repo);
            git_out(repo, &["merge-base", &def, "HEAD"]).unwrap_or_else(|| head_ref.clone())
        }
    };
    (base_ref, head_ref)
}

/// Resolve a text provider for the LLM summary, or None (caller notes the absence).
pub fn create_provider_or_note() -> Option<std::sync::Arc<dyn crate::llm::TextProvider>> {
    crate::llm::create_provider().ok().flatten()
}

/// `gg log` — the feature timeline, optionally filtered by a name/summary query.
pub fn ops_log(repo: &Path, query: Option<String>, json: bool, verbose: bool) -> Result<String> {
    let gs = timeline(read_all(repo)?);
    let gs: Vec<Ganglion> = match &query {
        Some(q) => {
            let ql = q.to_lowercase();
            gs.into_iter()
                .filter(|g| {
                    g.name.to_lowercase().contains(&ql) || g.summary.to_lowercase().contains(&ql)
                })
                .collect()
        }
        None => gs,
    };
    if json {
        return Ok(serde_json::to_string_pretty(&gs)?);
    }
    if gs.is_empty() {
        return Ok("No features captured yet. Capture one: gng gg save".to_string());
    }
    let mut out = String::new();
    for g in &gs {
        let state = match g.state {
            State::Present => "present",
            State::RolledBack => "rolled-back",
        };
        out.push_str(&format!(
            "{:<12} {:<24} [{}] {}\n",
            g.id, g.name, state, g.summary
        ));
        if verbose {
            if let Some(i) = &g.intent {
                out.push_str(&format!("             intent: {i}\n"));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_name_is_filesystem_safe() {
        assert_eq!(slug_name("Add Dark Mode!"), "add-dark-mode");
        assert_eq!(slug_name("feat/auth v2"), "feat-auth-v2");
        assert!(!slug_name("").is_empty());
    }

    #[test]
    fn descriptor_round_trips_without_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let g = Ganglion {
            id: "gg_abc".into(),
            name: "auth".into(),
            summary: "adds auth".into(),
            created_at: "2026-07-01T00:00:00Z".into(),
            base_ref: "aaa".into(),
            branch: "ganglion/auth".into(),
            head_ref: "bbb".into(),
            symbols: vec!["src/a.rs_function_login".into()],
            parent: None,
            intent: None,
            include_files: vec![],
            exclude_symbols: vec![],
            notes: None,
            state: State::Present,
        };
        write_descriptor(dir.path(), &g).unwrap();
        let back = read_all(dir.path()).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].name, "auth");
        assert_eq!(back[0].symbols, vec!["src/a.rs_function_login".to_string()]);
        let raw =
            std::fs::read_to_string(dir.path().join(".ganglion").join("gg_abc.json")).unwrap();
        assert!(
            !raw.contains(&*dir.path().to_string_lossy()),
            "no absolute paths: {raw}"
        );
    }

    #[test]
    fn timeline_orders_newest_first_by_parent_chain() {
        let a = mk("gg_a", None, "1");
        let b = mk("gg_b", Some("gg_a"), "2");
        let c = mk("gg_c", Some("gg_b"), "3");
        let ordered = timeline(vec![a, c.clone(), b]);
        let ids: Vec<&str> = ordered.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids, vec!["gg_c", "gg_b", "gg_a"]);
    }

    #[test]
    fn new_descriptor_fields_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let g = Ganglion {
            id: "gg_test".into(),
            name: "auth".into(),
            summary: "adds auth".into(),
            created_at: "2026-07-02T00:00:00Z".into(),
            base_ref: "aaa".into(),
            branch: "ganglion/auth".into(),
            head_ref: "bbb".into(),
            symbols: vec!["src/auth.rs_function_login".into()],
            parent: None,
            intent: Some("JWT refresh via rotating short-lived tokens".into()),
            state: State::Present,
            include_files: vec!["src/auth.rs".into()],
            exclude_symbols: vec!["validate_email".into()],
            notes: Some("## Design\nChose rotating tokens for revocability.\n".into()),
        };
        write_descriptor(dir.path(), &g).unwrap();
        let back = read_all(dir.path()).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].include_files, vec!["src/auth.rs"]);
        assert_eq!(back[0].exclude_symbols, vec!["validate_email"]);
        assert_eq!(
            back[0].intent.as_deref(),
            Some("JWT refresh via rotating short-lived tokens")
        );
        assert!(
            back[0]
                .notes
                .as_deref()
                .unwrap()
                .contains("rotating tokens")
        );
    }

    #[test]
    fn old_descriptor_without_new_fields_deserializes_cleanly() {
        let json = r#"{"id":"gg_old","name":"old","summary":"s","created_at":"t","base_ref":"a",
            "branch":"ganglion/old","head_ref":"b","symbols":[],"state":"Present"}"#;
        let g: Ganglion = serde_json::from_str(json).unwrap();
        assert!(g.include_files.is_empty());
        assert!(g.exclude_symbols.is_empty());
        assert!(g.notes.is_none());
        assert!(g.intent.is_none());
    }

    fn mk(id: &str, parent: Option<&str>, ts: &str) -> Ganglion {
        Ganglion {
            id: id.into(),
            name: id.into(),
            summary: String::new(),
            created_at: format!("2026-07-01T00:00:0{ts}Z"),
            base_ref: String::new(),
            branch: format!("ganglion/{id}"),
            head_ref: String::new(),
            symbols: vec![],
            parent: parent.map(String::from),
            intent: None,
            include_files: vec![],
            exclude_symbols: vec![],
            notes: None,
            state: State::Present,
        }
    }
}
