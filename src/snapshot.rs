//! Snapshot + history layer for transactional batch edits.
//!
//! Layout under `.gng/`:
//!
//! ```text
//! .gng/
//! ├── history.jsonl              # append-only log of operations (and reverts)
//! ├── objects/<sha256-hex>       # content-addressed pre-edit file blobs
//! └── snapshots/
//!     └── <op_id>/
//!         └── manifest.json      # { op_id, timestamp, message, files: [{rel,sha256}] }
//! ```
//!
//! Each `code_apply_batch` invocation creates one snapshot. `code_revert(op_id)`
//! reads that manifest and copies the blobs back to their relative paths,
//! then appends a "revert" entry to history.jsonl. GC keeps the last N ops
//! and at most B bytes of objects/snapshots.
//!
//! The `objects/` layer is content-addressable so two apply_batch ops that
//! both touch an unchanged file share the same blob — typical refactor
//! workflows snapshot the same file across many ops.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ManifestEntry {
    /// Project-relative path of the snapshotted file.
    pub rel: String,
    /// sha256 hex of the pre-edit file content. Object lives at
    /// `.gng/objects/<sha256>`.
    pub sha256: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Manifest {
    pub op_id: String,
    /// RFC3339 timestamp.
    pub timestamp: String,
    /// Human-readable label provided by the caller (commit-message style).
    pub message: String,
    pub files: Vec<ManifestEntry>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HistoryEntry {
    pub op_id: String,
    pub timestamp: String,
    pub message: String,
    pub kind: String, // "apply" or "revert"
    pub edit_count: usize,
    pub file_count: usize,
    /// For revert entries, the op_id this revert restored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reverts: Option<String>,
}

pub struct Snapshot;

impl Snapshot {
    /// Generate a fresh op_id of the form `op_2026-05-01_18-22-04_a3f9c2b1`.
    pub fn new_op_id() -> String {
        let now = Utc::now();
        let stamp = now.format("%Y-%m-%d_%H-%M-%S").to_string();
        // 4 bytes of randomness via blake3 of timestamp+nanos+pid
        let mut hasher = blake3::Hasher::new();
        hasher.update(stamp.as_bytes());
        hasher.update(&now.timestamp_subsec_nanos().to_le_bytes());
        hasher.update(&std::process::id().to_le_bytes());
        let h = hasher.finalize();
        let bytes = h.as_bytes();
        let suffix = format!(
            "{:02x}{:02x}{:02x}{:02x}",
            bytes[0], bytes[1], bytes[2], bytes[3]
        );
        format!("op_{}_{}", stamp, suffix)
    }

    /// Write `files` (project-relative paths) into content-addressed storage
    /// under `.gng/objects/`, then write a manifest under
    /// `.gng/snapshots/<op_id>/manifest.json`. Returns the manifest.
    ///
    /// Idempotent at the object level: if two files share the same SHA, the
    /// blob is written once. Manifest creation is not idempotent — calling
    /// twice with the same `op_id` overwrites the manifest.
    pub fn create(
        project_root: &Path,
        op_id: &str,
        message: &str,
        files: &[String],
    ) -> Result<Manifest, String> {
        let gng = project_root.join(".gng");
        let objects = gng.join("objects");
        let snap_dir = gng.join("snapshots").join(op_id);
        fs::create_dir_all(&objects).map_err(|e| format!("mkdir objects: {}", e))?;
        fs::create_dir_all(&snap_dir).map_err(|e| format!("mkdir snapshot: {}", e))?;

        let mut entries: Vec<ManifestEntry> = Vec::with_capacity(files.len());
        let mut seen: HashSet<String> = HashSet::new();
        for rel in files {
            let abs = project_root.join(rel);
            // Don't snapshot files that don't exist yet (creation operations).
            // Manifest still records the path so revert deletes them.
            if !abs.exists() {
                entries.push(ManifestEntry {
                    rel: rel.clone(),
                    sha256: String::new(), // empty SHA == "did not exist"
                });
                continue;
            }
            let bytes = fs::read(&abs).map_err(|e| format!("read {}: {}", rel, e))?;
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            let sha = hex::encode(hasher.finalize());
            if seen.insert(sha.clone()) {
                let obj_path = objects.join(&sha);
                if !obj_path.exists() {
                    fs::write(&obj_path, &bytes)
                        .map_err(|e| format!("write object {}: {}", sha, e))?;
                }
            }
            entries.push(ManifestEntry {
                rel: rel.clone(),
                sha256: sha,
            });
        }

        let manifest = Manifest {
            op_id: op_id.to_string(),
            timestamp: Utc::now().to_rfc3339(),
            message: message.to_string(),
            files: entries,
        };
        let manifest_path = snap_dir.join("manifest.json");
        let json = serde_json::to_string_pretty(&manifest)
            .map_err(|e| format!("manifest serialize: {}", e))?;
        fs::write(&manifest_path, json).map_err(|e| format!("write manifest: {}", e))?;
        Ok(manifest)
    }

    /// Read manifest for a given op_id.
    pub fn load(project_root: &Path, op_id: &str) -> Result<Manifest, String> {
        let path = project_root
            .join(".gng")
            .join("snapshots")
            .join(op_id)
            .join("manifest.json");
        let s = fs::read_to_string(&path).map_err(|e| format!("read manifest {}: {}", op_id, e))?;
        serde_json::from_str::<Manifest>(&s).map_err(|e| format!("parse manifest {}: {}", op_id, e))
    }

    /// Restore every file recorded in the manifest from `.gng/objects/`.
    /// Returns the list of restored relative paths.
    pub fn restore(project_root: &Path, op_id: &str) -> Result<Vec<String>, String> {
        let manifest = Self::load(project_root, op_id)?;
        let objects = project_root.join(".gng").join("objects");
        let mut restored: Vec<String> = Vec::with_capacity(manifest.files.len());
        for entry in &manifest.files {
            let abs = project_root.join(&entry.rel);
            if entry.sha256.is_empty() {
                // File didn't exist at snapshot time — undo means delete.
                if abs.exists() {
                    fs::remove_file(&abs).map_err(|e| format!("rm {}: {}", entry.rel, e))?;
                }
                restored.push(entry.rel.clone());
                continue;
            }
            let obj = objects.join(&entry.sha256);
            let bytes =
                fs::read(&obj).map_err(|e| format!("read object {}: {}", entry.sha256, e))?;
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
            }
            fs::write(&abs, &bytes).map_err(|e| format!("write {}: {}", entry.rel, e))?;
            restored.push(entry.rel.clone());
        }
        Ok(restored)
    }
}

pub struct History;

impl History {
    fn path(project_root: &Path) -> PathBuf {
        project_root.join(".gng").join("history.jsonl")
    }

    pub fn append(project_root: &Path, entry: &HistoryEntry) -> Result<(), String> {
        let p = Self::path(project_root);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
        }
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .map_err(|e| format!("open history: {}", e))?;
        let line =
            serde_json::to_string(entry).map_err(|e| format!("serialize history entry: {}", e))?;
        writeln!(f, "{}", line).map_err(|e| format!("write history: {}", e))?;
        Ok(())
    }

    /// Newest-first list of recent entries.
    pub fn list(project_root: &Path, limit: usize) -> Result<Vec<HistoryEntry>, String> {
        let p = Self::path(project_root);
        if !p.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&p).map_err(|e| format!("read history: {}", e))?;
        let mut all: Vec<HistoryEntry> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<HistoryEntry>(l).ok())
            .collect();
        all.reverse();
        if all.len() > limit {
            all.truncate(limit);
        }
        Ok(all)
    }

    /// Drop the oldest ops until the history fits inside `max_ops` entries
    /// AND `.gng/objects` + `.gng/snapshots` together stay under `max_bytes`.
    /// Objects referenced by surviving manifests are preserved.
    pub fn gc(project_root: &Path, max_ops: usize, max_bytes: u64) -> Result<usize, String> {
        let p = Self::path(project_root);
        if !p.exists() {
            return Ok(0);
        }
        let raw = fs::read_to_string(&p).map_err(|e| format!("read history: {}", e))?;
        let mut entries: Vec<HistoryEntry> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<HistoryEntry>(l).ok())
            .collect();

        // 1) cap by op count (oldest first).
        let mut dropped: Vec<HistoryEntry> = Vec::new();
        while entries.len() > max_ops {
            dropped.push(entries.remove(0));
        }

        // 2) cap by bytes — measure current snapshot dir size, then walk
        //    oldest-first dropping until under the byte limit.
        let snap_root = project_root.join(".gng").join("snapshots");
        let obj_root = project_root.join(".gng").join("objects");
        let mut total = dir_size(&snap_root) + dir_size(&obj_root);
        let idx = 0;
        while total > max_bytes && idx < entries.len() {
            let victim = entries.remove(idx);
            let snap_dir = snap_root.join(&victim.op_id);
            total = total.saturating_sub(dir_size(&snap_dir));
            dropped.push(victim);
        }

        if dropped.is_empty() {
            return Ok(0);
        }

        // Delete snapshot dirs for dropped ops.
        for d in &dropped {
            let snap_dir = snap_root.join(&d.op_id);
            if snap_dir.exists() {
                let _ = fs::remove_dir_all(&snap_dir);
            }
        }

        // Sweep orphan objects: any object not referenced by a surviving
        // manifest is fair game.
        let mut alive: HashSet<String> = HashSet::new();
        for e in &entries {
            if let Ok(m) = Snapshot::load(project_root, &e.op_id) {
                for f in m.files {
                    if !f.sha256.is_empty() {
                        alive.insert(f.sha256);
                    }
                }
            }
        }
        if obj_root.exists() {
            let read = fs::read_dir(&obj_root).map_err(|e| format!("read objects: {}", e))?;
            for entry in read.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !alive.contains(&name) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }

        // Rewrite history.jsonl with surviving entries (oldest first).
        let mut tmp_path = p.clone();
        tmp_path.set_extension("jsonl.tmp");
        {
            let mut f =
                fs::File::create(&tmp_path).map_err(|e| format!("create tmp history: {}", e))?;
            for e in &entries {
                let line = serde_json::to_string(e).map_err(|err| format!("serialize: {}", err))?;
                writeln!(f, "{}", line).map_err(|e| format!("write tmp: {}", e))?;
            }
        }
        fs::rename(&tmp_path, &p).map_err(|e| format!("rename tmp: {}", e))?;
        Ok(dropped.len())
    }
}

/// Sum of every regular file's byte size beneath `dir`. Returns 0 if the
/// directory doesn't exist or can't be walked.
fn dir_size(dir: &Path) -> u64 {
    if !dir.exists() {
        return 0;
    }
    let mut total: u64 = 0;
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        let read = match fs::read_dir(&p) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for entry in read.flatten() {
            let path = entry.path();
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
}

/// Human-readable byte count, e.g. 1.4 MB.
#[allow(dead_code)] // Public utility; exposed for apply_batch and snapshot display tools.
pub fn fmt_bytes(n: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{} {}", n, UNITS[u])
    } else {
        format!("{:.1} {}", v, UNITS[u])
    }
}

/// Coalesce env-var overrides for GC ceilings. Public so the apply_batch
/// tool can read the same defaults.
pub fn gc_limits() -> (usize, u64) {
    let max_ops: usize = std::env::var("GNG_HISTORY_MAX_OPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(50);
    let max_bytes: u64 = std::env::var("GNG_HISTORY_MAX_BYTES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100 * 1024 * 1024);
    (max_ops, max_bytes)
}

/// Helper for callers that want to track per-file edit counts in summary.
#[allow(dead_code)] // Public utility for edit-count aggregation in apply_batch callers.
pub fn count_per_file<I, S>(rels: I) -> BTreeMap<String, usize>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut m: BTreeMap<String, usize> = BTreeMap::new();
    for r in rels {
        *m.entry(r.into()).or_insert(0) += 1;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct ScratchRepo {
        path: PathBuf,
    }

    impl ScratchRepo {
        fn new(tag: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "gng-snapshot-test-{}-{}-{}-{}",
                tag,
                std::process::id(),
                n,
                nanos
            ));
            fs::create_dir_all(path.join(".gng")).unwrap();
            ScratchRepo { path }
        }
        fn root(&self) -> &Path {
            &self.path
        }
    }
    impl Drop for ScratchRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn snapshot_roundtrip_restores_content() {
        let repo = ScratchRepo::new("roundtrip");
        let root = repo.root();
        fs::write(root.join("a.txt"), b"hello").unwrap();
        fs::write(root.join("b.txt"), b"world").unwrap();
        let op = Snapshot::new_op_id();
        let m = Snapshot::create(
            root,
            &op,
            "test",
            &["a.txt".to_string(), "b.txt".to_string()],
        )
        .unwrap();
        assert_eq!(m.files.len(), 2);

        fs::write(root.join("a.txt"), b"BAD").unwrap();
        fs::write(root.join("b.txt"), b"BROKEN").unwrap();

        let restored = Snapshot::restore(root, &op).unwrap();
        assert_eq!(restored.len(), 2);
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"world");
    }

    #[test]
    fn snapshot_revert_deletes_created_file() {
        let repo = ScratchRepo::new("revert-delete");
        let root = repo.root();
        let op = Snapshot::new_op_id();
        let _m = Snapshot::create(root, &op, "create", &["new.txt".to_string()]).unwrap();
        fs::write(root.join("new.txt"), b"created").unwrap();
        Snapshot::restore(root, &op).unwrap();
        assert!(
            !root.join("new.txt").exists(),
            "revert should delete files that didn't exist at snapshot time"
        );
    }

    #[test]
    fn history_append_and_list_newest_first() {
        let repo = ScratchRepo::new("history");
        let root = repo.root();
        for i in 0..3 {
            History::append(
                root,
                &HistoryEntry {
                    op_id: format!("op_{}", i),
                    timestamp: format!("t{}", i),
                    message: format!("m{}", i),
                    kind: "apply".to_string(),
                    edit_count: i,
                    file_count: 1,
                    reverts: None,
                },
            )
            .unwrap();
        }
        let listed = History::list(root, 10).unwrap();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].op_id, "op_2");
        assert_eq!(listed[2].op_id, "op_0");
    }

    #[test]
    fn history_gc_caps_to_max_ops() {
        let repo = ScratchRepo::new("gc-ops");
        let root = repo.root();
        for i in 0..5 {
            let op = format!("op_{:04}", i);
            fs::write(root.join("f.txt"), format!("v{}", i)).unwrap();
            Snapshot::create(root, &op, "msg", &["f.txt".to_string()]).unwrap();
            History::append(
                root,
                &HistoryEntry {
                    op_id: op,
                    timestamp: format!("t{}", i),
                    message: "m".to_string(),
                    kind: "apply".to_string(),
                    edit_count: 1,
                    file_count: 1,
                    reverts: None,
                },
            )
            .unwrap();
        }
        let dropped = History::gc(root, 2, u64::MAX).unwrap();
        assert_eq!(dropped, 3, "should drop oldest 3 keeping 2");
        let surv = History::list(root, 10).unwrap();
        assert_eq!(surv.len(), 2);
        assert_eq!(surv[0].op_id, "op_0004");
        assert_eq!(surv[1].op_id, "op_0003");
    }
}
