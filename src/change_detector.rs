//! Hash-based change detection for lazy reindexing
//!
//! Instead of continuously running a file watcher, gng can snapshot file hashes
//! and only reindex when a significant portion of the project has changed.
//!
//! Saves tokens and CPU by avoiding unnecessary graph rebuilds.

#![allow(dead_code)]

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Persisted state of the last indexing run
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct IndexState {
    /// When the last full index completed (RFC3339)
    pub last_index_at: String,
    /// Map of file_path -> blake3 hash
    pub file_hashes: HashMap<String, String>,
    /// Total nodes in the graph at last index
    pub node_count: usize,
    /// Total edges in the graph at last index
    pub edge_count: usize,
    /// Graph-builder/schema version this state was written by. When it does not
    /// match the current binary, the cached file hashes are dropped so every
    /// file is re-indexed — otherwise an upgraded binary would keep stale
    /// nodes/edges built by older graph logic for files whose content is
    /// unchanged. Kept in sync with `cozo_store::SCHEMA_VERSION`, which also
    /// wipes the code graph on bump.
    #[serde(default)]
    pub schema_version: i64,
}

impl IndexState {
    /// Load from disk (default if missing)
    pub fn load(project_root: &Path) -> Self {
        let path = Self::state_path(project_root);
        let loaded: Self = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        // Graph-builder logic changed since this state was written: drop the
        // cached hashes so every file is treated as changed and re-indexed with
        // the current logic (the cozo backend also wipes the graph on the
        // matching SCHEMA_VERSION bump, so the rebuild is clean, not duplicated).
        if loaded.schema_version != crate::cozo_store::SCHEMA_VERSION {
            return Self::default();
        }
        loaded
    }

    /// Persist to `.gng/index_state.json`
    pub fn save(&self, project_root: &Path) -> Result<()> {
        let path = Self::state_path(project_root);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut stamped = self.clone();
        stamped.schema_version = crate::cozo_store::SCHEMA_VERSION;
        let json = serde_json::to_string_pretty(&stamped)?;
        std::fs::write(&path, json)?;
        Ok(())
    }

    fn state_path(project_root: &Path) -> PathBuf {
        // Prefer the same per-project cache dir the cozo graph lives in
        // (~/.cache/gng/projects/...). Falls back to legacy <project>/.gng/
        // if the cozo path resolver can't find a parent dir.
        let cozo = crate::backend::resolve_cozo_path(project_root);
        if let Some(parent) = cozo.parent() {
            return parent.join("index_state.json");
        }
        project_root.join(".gng").join("index_state.json")
    }
}

/// Result of a change detection scan
#[derive(Debug, Clone)]
pub struct ChangeReport {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
    pub unchanged: Vec<String>,
    pub total_current: usize,
}

impl ChangeReport {
    pub fn change_count(&self) -> usize {
        self.added.len() + self.modified.len() + self.deleted.len()
    }

    pub fn change_ratio(&self) -> f64 {
        if self.total_current == 0 {
            return 0.0;
        }
        self.change_count() as f64 / self.total_current as f64
    }

    pub fn is_significant(&self, threshold: f64, min_files: usize) -> bool {
        self.change_count() >= min_files || self.change_ratio() >= threshold
    }

    pub fn summary(&self) -> String {
        format!(
            "Changes: {} added, {} modified, {} deleted ({} unchanged) — {:.1}% of project",
            self.added.len(),
            self.modified.len(),
            self.deleted.len(),
            self.unchanged.len(),
            self.change_ratio() * 100.0,
        )
    }
}

/// Compute blake3 hash of a file's contents
pub fn hash_file(path: &Path) -> Result<String> {
    let content = std::fs::read(path)?;
    let hash = blake3::hash(&content);
    Ok(hash.to_hex().to_string())
}

/// Scan the project and compute current hashes for all code files.
/// Compares against persisted `IndexState` to determine what changed.
pub fn detect_changes(
    project_root: &Path,
    files: &[PathBuf],
    previous: &IndexState,
) -> Result<ChangeReport> {
    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut unchanged = Vec::new();
    let mut current_paths = Vec::with_capacity(files.len());

    for file in files {
        let rel = file
            .strip_prefix(project_root)
            .unwrap_or(file)
            .to_string_lossy()
            .to_string();
        current_paths.push(rel.clone());

        let current_hash = match hash_file(file) {
            Ok(h) => h,
            Err(_) => continue,
        };

        match previous.file_hashes.get(&rel) {
            Some(prev_hash) if prev_hash == &current_hash => {
                unchanged.push(rel);
            }
            Some(_) => {
                modified.push(rel);
            }
            None => {
                added.push(rel);
            }
        }
    }

    // Files that existed before but aren't in the current set = deleted
    let current_set: std::collections::HashSet<&String> = current_paths.iter().collect();
    let deleted: Vec<String> = previous
        .file_hashes
        .keys()
        .filter(|k| !current_set.contains(k))
        .cloned()
        .collect();

    Ok(ChangeReport {
        added,
        modified,
        deleted,
        unchanged,
        total_current: current_paths.len(),
    })
}

/// Update `IndexState` with current hashes after a successful reindex
pub fn snapshot_current(
    project_root: &Path,
    files: &[PathBuf],
    node_count: usize,
    edge_count: usize,
) -> Result<IndexState> {
    let mut file_hashes = HashMap::new();
    for file in files {
        let rel = file
            .strip_prefix(project_root)
            .unwrap_or(file)
            .to_string_lossy()
            .to_string();
        if let Ok(hash) = hash_file(file) {
            file_hashes.insert(rel, hash);
        }
    }

    let state = IndexState {
        last_index_at: chrono::Utc::now().to_rfc3339(),
        file_hashes,
        node_count,
        edge_count,
        schema_version: crate::cozo_store::SCHEMA_VERSION,
    };

    let _ = state.save(project_root);
    Ok(state)
}

/// Human-readable time since last index
pub fn time_since_last_index(state: &IndexState) -> Option<String> {
    if state.last_index_at.is_empty() {
        return None;
    }
    let past = chrono::DateTime::parse_from_rfc3339(&state.last_index_at).ok()?;
    let now = chrono::Utc::now();
    let delta = now.signed_duration_since(past);

    if delta.num_days() > 0 {
        Some(format!("{} days ago", delta.num_days()))
    } else if delta.num_hours() > 0 {
        Some(format!("{} hours ago", delta.num_hours()))
    } else if delta.num_minutes() > 0 {
        Some(format!("{} minutes ago", delta.num_minutes()))
    } else {
        Some("just now".to_string())
    }
}

/// Check if file system metadata (mtime) suggests changes (fast pre-check)
pub fn fast_mtime_check(files: &[PathBuf], previous: &IndexState) -> bool {
    let last_index_time = chrono::DateTime::parse_from_rfc3339(&previous.last_index_at)
        .map(|d| d.timestamp())
        .unwrap_or(0);

    for file in files {
        if let Ok(meta) = std::fs::metadata(file)
            && let Ok(modified) = meta.modified()
            && let Ok(dur) = modified.duration_since(SystemTime::UNIX_EPOCH)
            && dur.as_secs() as i64 > last_index_time
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_hash_file_stable() {
        let tmp = tempfile_path("hash_stable");
        let mut f = std::fs::File::create(&tmp).unwrap();
        f.write_all(b"hello world").unwrap();
        drop(f);

        let h1 = hash_file(&tmp).unwrap();
        let h2 = hash_file(&tmp).unwrap();
        assert_eq!(h1, h2);

        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn test_hash_file_detects_change() {
        let tmp = tempfile_path("hash_change");
        std::fs::write(&tmp, b"original").unwrap();
        let h1 = hash_file(&tmp).unwrap();

        std::fs::write(&tmp, b"modified").unwrap();
        let h2 = hash_file(&tmp).unwrap();

        assert_ne!(h1, h2);
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn test_schema_version_mismatch_forces_full_reindex() {
        let tmp = std::env::temp_dir().join(format!(
            "gng_schema_gate_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        // Persist a state written by an older graph-builder version.
        let mut stale = IndexState {
            last_index_at: "old".to_string(),
            file_hashes: std::iter::once(("a.rs".to_string(), "deadbeef".to_string())).collect(),
            node_count: 10,
            edge_count: 20,
            schema_version: crate::cozo_store::SCHEMA_VERSION - 1,
        };
        // Write it directly (save() would re-stamp the current version).
        let path = IndexState::state_path(&tmp);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string(&stale).unwrap()).unwrap();
        // load() must drop the stale hashes so every file re-indexes.
        let loaded = IndexState::load(&tmp);
        assert!(
            loaded.file_hashes.is_empty(),
            "stale-version state must be discarded, got {:?}",
            loaded.file_hashes
        );
        // A current-version state loads intact.
        stale.schema_version = crate::cozo_store::SCHEMA_VERSION;
        std::fs::write(&path, serde_json::to_string(&stale).unwrap()).unwrap();
        let loaded = IndexState::load(&tmp);
        assert_eq!(
            loaded.file_hashes.len(),
            1,
            "current-version state must load"
        );
        // save() stamps the current version regardless of the in-memory value.
        let mut s = IndexState::default();
        s.schema_version = 0;
        s.save(&tmp).unwrap();
        assert_eq!(
            IndexState::load(&tmp).schema_version,
            crate::cozo_store::SCHEMA_VERSION
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_change_report_ratios() {
        let report = ChangeReport {
            added: vec!["a.rs".to_string()],
            modified: vec!["b.rs".to_string()],
            deleted: vec![],
            unchanged: vec!["c.rs".to_string(), "d.rs".to_string()],
            total_current: 3,
        };
        assert_eq!(report.change_count(), 2);
        assert!((report.change_ratio() - 0.666).abs() < 0.01);
        assert!(report.is_significant(0.5, 100));
        assert!(!report.is_significant(0.9, 100));
        assert!(report.is_significant(0.9, 1));
    }

    #[test]
    fn test_snapshot_and_reload_roundtrip() {
        let tmpdir = std::env::temp_dir().join("cg_snapshot_test");
        std::fs::create_dir_all(&tmpdir).ok();
        let file_a = tmpdir.join("a.rs");
        std::fs::write(&file_a, b"fn main() {}").unwrap();

        let files = vec![file_a.clone()];
        let state = snapshot_current(&tmpdir, &files, 10, 5).unwrap();
        assert!(!state.last_index_at.is_empty());
        assert_eq!(state.node_count, 10);
        assert_eq!(state.edge_count, 5);
        assert_eq!(state.file_hashes.len(), 1);

        // Reload from disk — should have same contents
        let loaded = IndexState::load(&tmpdir);
        assert_eq!(loaded.last_index_at, state.last_index_at);
        assert_eq!(loaded.node_count, 10);
        assert_eq!(loaded.edge_count, 5);
        assert_eq!(loaded.file_hashes, state.file_hashes);

        std::fs::remove_dir_all(&tmpdir).ok();
    }

    #[test]
    fn test_is_significant_thresholds() {
        // Small change in a big project → not significant
        let mut report = ChangeReport {
            added: vec![],
            modified: (0..5).map(|i| format!("f{}.rs", i)).collect(),
            deleted: vec![],
            unchanged: (0..95).map(|i| format!("u{}.rs", i)).collect(),
            total_current: 100,
        };
        assert_eq!(report.change_count(), 5);
        assert!((report.change_ratio() - 0.05).abs() < 0.001);
        assert!(!report.is_significant(0.25, 100)); // 5% < 25% threshold
        assert!(report.is_significant(0.25, 3)); // 5 changes >= min_files=3

        // Big change → significant
        report.modified = (0..50).map(|i| format!("f{}.rs", i)).collect();
        report.unchanged = (0..50).map(|i| format!("u{}.rs", i)).collect();
        assert!(report.is_significant(0.25, 100)); // 50% >= 25%
    }

    #[test]
    fn test_detect_changes_added_modified_deleted() {
        let tmpdir = std::env::temp_dir().join("cg_change_test");
        std::fs::create_dir_all(&tmpdir).ok();

        let file_a = tmpdir.join("a.rs");
        let file_b = tmpdir.join("b.rs");
        std::fs::write(&file_a, b"old content").unwrap();
        std::fs::write(&file_b, b"unchanged").unwrap();

        let mut previous = IndexState::default();
        previous
            .file_hashes
            .insert("a.rs".to_string(), hash_file(&file_a).unwrap());
        previous
            .file_hashes
            .insert("b.rs".to_string(), hash_file(&file_b).unwrap());
        previous
            .file_hashes
            .insert("deleted.rs".to_string(), "oldhash".to_string());

        // Modify a, add c, keep b, leave "deleted.rs" absent
        std::fs::write(&file_a, b"new content").unwrap();
        let file_c = tmpdir.join("c.rs");
        std::fs::write(&file_c, b"new file").unwrap();

        let files = vec![file_a.clone(), file_b.clone(), file_c.clone()];
        let report = detect_changes(&tmpdir, &files, &previous).unwrap();

        assert_eq!(report.added.len(), 1, "should detect 1 added");
        assert_eq!(report.modified.len(), 1, "should detect 1 modified");
        assert_eq!(report.deleted.len(), 1, "should detect 1 deleted");
        assert_eq!(report.unchanged.len(), 1, "should detect 1 unchanged");

        // cleanup
        std::fs::remove_dir_all(&tmpdir).ok();
    }

    fn tempfile_path(suffix: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("cg_test_{}.txt", suffix));
        p
    }
}
