//! Per-machine sync state and remote config for `gng signal / absorb / pulse`.
//!
//! Two files on disk under `~/.gng/`:
//!
//! - `remote.json` — where to signal. URL + optional override token.
//! - `sync_state.json` — last-impulse cursor per (remote, ganglion). Tells
//!   `gng signal` what's new to send and `gng absorb` what's new to pull.
//!
//! Both files are managed by this module. Other modules go through the
//! helpers; nobody touches the JSON directly. Same module also has the
//! "count how many engrams are unsignaled" computation, which `gng pulse`
//! uses to render the dashboard.

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::local_memory::{self, LocalMemoryEntry};

/// Where the user wants engrams to flow when they run `gng signal`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteConfig {
    /// Base URL of the cortex, e.g. `https://sync.ganglia.dev`. Trailing
    /// slash stripped on save so we don't end up with `//signal/batch`.
    pub url: String,

    /// Optional bearer/Token override. When unset, the gng license key
    /// (cached in axon.bin) is used as the auth credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// Cursor + counters per (ganglion) under a remote. We key the outer map
/// by remote URL so a user could in principle signal to multiple cortexes,
/// though we don't expose that yet.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SyncState {
    /// remote_url → ganglion → entry
    #[serde(default)]
    pub remotes: BTreeMap<String, BTreeMap<String, GanglionSyncEntry>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GanglionSyncEntry {
    /// RFC3339 timestamp of the most recent engram already on the remote
    /// (or absorbed from it). Engrams with `created_at > last_impulse` are
    /// the unsignaled ones.
    pub last_impulse: String,

    /// Count of engrams the last successful signal/absorb pushed/pulled.
    /// Just for the `gng pulse` summary.
    #[serde(default)]
    pub last_signaled_count: usize,
}

// ── File paths ────────────────────────────────────────────────────────

fn gng_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("HOME not set"))?;
    let dir = home.join(".gng");
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

fn remote_path() -> Result<PathBuf> {
    Ok(gng_dir()?.join("remote.json"))
}

fn state_path() -> Result<PathBuf> {
    Ok(gng_dir()?.join("sync_state.json"))
}

// ── Remote config ─────────────────────────────────────────────────────

pub fn load_remote() -> Result<Option<RemoteConfig>> {
    let path = remote_path()?;
    if !path.exists() {
        return Ok(None);
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let cfg: RemoteConfig =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(cfg))
}

pub fn save_remote(cfg: &RemoteConfig) -> Result<()> {
    let path = remote_path()?;
    let normalized = RemoteConfig {
        url: cfg.url.trim_end_matches('/').to_string(),
        token: cfg.token.clone().filter(|s| !s.trim().is_empty()),
    };
    let json = serde_json::to_string_pretty(&normalized)?;
    atomic_write(&path, &json)
}

pub fn clear_remote() -> Result<()> {
    let path = remote_path()?;
    if path.exists() {
        std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    }
    Ok(())
}

// ── Sync state ────────────────────────────────────────────────────────

pub fn load_state() -> Result<SyncState> {
    let path = state_path()?;
    if !path.exists() {
        return Ok(SyncState::default());
    }
    let text = std::fs::read_to_string(&path)?;
    if text.trim().is_empty() {
        return Ok(SyncState::default());
    }
    Ok(serde_json::from_str(&text)?)
}

pub fn save_state(state: &SyncState) -> Result<()> {
    let path = state_path()?;
    let json = serde_json::to_string_pretty(state)?;
    atomic_write(&path, &json)
}

pub fn get_cursor(state: &SyncState, remote_url: &str, ganglion: &str) -> String {
    state
        .remotes
        .get(remote_url)
        .and_then(|m| m.get(ganglion))
        .map(|e| e.last_impulse.clone())
        .unwrap_or_default()
}

pub fn set_cursor(
    state: &mut SyncState,
    remote_url: &str,
    ganglion: &str,
    last_impulse: &str,
    last_signaled_count: usize,
) {
    let remote = state.remotes.entry(remote_url.to_string()).or_default();
    remote.insert(
        ganglion.to_string(),
        GanglionSyncEntry {
            last_impulse: last_impulse.to_string(),
            last_signaled_count,
        },
    );
}

// ── Derived: what's unsignaled ────────────────────────────────────────

/// All engrams in `ganglion` whose `created_at` is strictly greater than
/// the cursor. Used by `gng signal` to build the next batch and by
/// `gng pulse` to count what's pending.
pub fn unsignaled_engrams(ganglion: &str, cursor: &str) -> Result<Vec<LocalMemoryEntry>> {
    let all = local_memory::load_all(ganglion)?;
    Ok(all
        .into_iter()
        .filter(|e| e.created_at.as_str() > cursor)
        .collect())
}

/// List every local ganglion the body knows about, excluding per-user
/// `server__*` files (those belong to the memory-server, not the CLI).
pub fn list_local_ganglia() -> Result<Vec<String>> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("HOME not set"))?;
    let dir = home.join(".gng").join("memory");
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(stem) = name.strip_suffix(".jsonl")
            && !stem.starts_with("server__")
        {
            out.push(stem.to_string());
        }
    }
    out.sort();
    Ok(out)
}

// ── Atomic write helper ───────────────────────────────────────────────

fn atomic_write(path: &PathBuf, content: &str) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, content).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("rename {} → {}", tmp.display(), path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Bundles the shared HOME mutex guard together with a HOME-restoring
    /// guard. Field order matters: `_home` drops first (restoring HOME),
    /// then `_lock` drops (releasing the mutex) — so the next test to
    /// acquire the lock always sees a correctly-restored HOME.
    #[allow(dead_code)]
    struct HomeTestGuard(crate::local_memory::HomeGuard, MutexGuard<'static, ()>);

    fn fresh_home() -> (HomeTestGuard, tempfile::TempDir) {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let guard = crate::local_memory::home_lock();
        let home_guard = crate::local_memory::guard_home();
        let dir = tempfile::Builder::new()
            .prefix(&format!("gng_sync_test_{}_", seq))
            .tempdir()
            .unwrap();
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        (HomeTestGuard(home_guard, guard), dir)
    }

    fn entry(id: &str, ganglion: &str, ts: &str) -> LocalMemoryEntry {
        LocalMemoryEntry {
            id: id.to_string(),
            text: "x".to_string(),
            tags: vec![],
            created_at: ts.to_string(),
            project: ganglion.to_string(),
            embedding: vec![],
            embedding_model: String::new(),
            category: String::new(),
            status: String::new(),
        }
    }

    #[test]
    fn remote_round_trip() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        assert!(load_remote().unwrap().is_none());
        save_remote(&RemoteConfig {
            url: "https://sync.ganglia.dev/".to_string(), // trailing slash → stripped
            token: Some("tok-abc".to_string()),
        })
        .unwrap();
        let back = load_remote().unwrap().unwrap();
        assert_eq!(back.url, "https://sync.ganglia.dev");
        assert_eq!(back.token.as_deref(), Some("tok-abc"));
    }

    #[test]
    fn remote_save_normalizes_blank_token_to_none() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        save_remote(&RemoteConfig {
            url: "https://sync.ganglia.dev".to_string(),
            token: Some("   ".to_string()),
        })
        .unwrap();
        let back = load_remote().unwrap().unwrap();
        assert!(back.token.is_none());
    }

    #[test]
    fn clear_remote_removes_file() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        save_remote(&RemoteConfig {
            url: "https://x".to_string(),
            token: None,
        })
        .unwrap();
        clear_remote().unwrap();
        assert!(load_remote().unwrap().is_none());
    }

    #[test]
    fn state_round_trip() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        let mut s = load_state().unwrap();
        assert!(s.remotes.is_empty());
        set_cursor(&mut s, "https://x", "alpha", "2026-05-16T10:00:00Z", 7);
        save_state(&s).unwrap();

        let back = load_state().unwrap();
        let entry = &back.remotes["https://x"]["alpha"];
        assert_eq!(entry.last_impulse, "2026-05-16T10:00:00Z");
        assert_eq!(entry.last_signaled_count, 7);
    }

    #[test]
    fn get_cursor_returns_empty_when_unset() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        let s = load_state().unwrap();
        assert_eq!(get_cursor(&s, "https://x", "alpha"), "");
    }

    #[test]
    fn unsignaled_returns_only_newer_entries() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        local_memory::append("alpha", &entry("e1", "alpha", "2026-05-16T08:00:00Z")).unwrap();
        local_memory::append("alpha", &entry("e2", "alpha", "2026-05-16T09:00:00Z")).unwrap();
        local_memory::append("alpha", &entry("e3", "alpha", "2026-05-16T10:00:00Z")).unwrap();
        let new = unsignaled_engrams("alpha", "2026-05-16T08:30:00Z").unwrap();
        assert_eq!(new.len(), 2);
        let ids: Vec<&str> = new.iter().map(|e| e.id.as_str()).collect();
        assert!(ids.contains(&"e2"));
        assert!(ids.contains(&"e3"));
    }

    #[test]
    fn unsignaled_empty_cursor_returns_all() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        local_memory::append("alpha", &entry("e1", "alpha", "2026-05-16T08:00:00Z")).unwrap();
        local_memory::append("alpha", &entry("e2", "alpha", "2026-05-16T09:00:00Z")).unwrap();
        assert_eq!(unsignaled_engrams("alpha", "").unwrap().len(), 2);
    }

    #[test]
    fn list_local_ganglia_skips_server_files() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        local_memory::append("alpha", &entry("e1", "alpha", "2026-05-16T08:00:00Z")).unwrap();
        local_memory::append("beta", &entry("e2", "beta", "2026-05-16T08:00:00Z")).unwrap();
        // Manually create a server-prefixed file to confirm it's skipped.
        let dir = dirs::home_dir().unwrap().join(".gng").join("memory");
        std::fs::write(dir.join("server__abc__shared.jsonl"), "").unwrap();
        let got = list_local_ganglia().unwrap();
        assert_eq!(got, vec!["alpha", "beta"]);
    }
}
