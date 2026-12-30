//! Structure cache for fast directory/file lookups.
//!
//! Provides O(1) access to file metadata without hitting the filesystem or graph DB.
//! Persists to .code-graph/structure.json for restart survival.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::fs;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};
use walkdir::WalkDir;

use crate::config::Language;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

// Per-project state dir. We use `.gng/` (the same dir already used for
// mcp.log, gng.pid, etc.) so all gng-managed state lives under one folder.
// Reads still fall back to the legacy `.code-graph/` for back-compat —
// see `cache_path` below.
const CACHE_DIR: &str = ".gng";
const LEGACY_CACHE_DIR: &str = ".code-graph";
const CACHE_FILE: &str = "structure.json";
const CACHE_VERSION: u32 = 1;

/// File metadata stored in cache
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileMeta {
    pub path: String,
    pub size: u64,
    pub modified: u64, // Unix timestamp
    pub language: String,
    pub is_indexed: bool,
    #[serde(default)]
    pub content_hash: u64, // Fast hash of file content for change detection
}

/// Directory entry in the tree
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DirEntry {
    pub name: String,
    pub files: Vec<String>, // Just filenames, not full paths
    pub dirs: Vec<String>,  // Just dir names
    pub file_count: usize,  // Total files in subtree
}

/// Persisted cache format
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheData {
    pub version: u32,
    pub root: String,
    pub scanned_at: u64,
    pub files: HashMap<String, FileMeta>,
    pub tree: HashMap<String, DirEntry>,

    /// Per-file function/method signature fingerprints, keyed by file path
    /// relative to root. Each entry is `(symbol_name, sig_hash)`. Hashes
    /// survive restarts so signature changes are detected across sessions.
    /// Optional in serde so old cache files keep loading.
    #[serde(default)]
    pub signatures: HashMap<String, Vec<(String, u64)>>,
}

/// Result of comparing the new symbol signatures for a file against the
/// previously cached ones — surface what the watcher needs to alert on.
#[derive(Debug, Clone)]
pub struct SignatureChange {
    pub symbol: String,
    // Stored for potential future diffing/display; currently only `symbol` is read by callers.
    #[allow(dead_code)]
    pub old_hash: u64,
    #[allow(dead_code)]
    pub new_hash: u64,
}

/// In-memory structure cache with file persistence
pub struct StructureCache {
    root: PathBuf,
    data: Arc<RwLock<CacheData>>,
    dirty: Arc<RwLock<bool>>,
    exclude_patterns: Vec<String>,
    /// Serializes `initialize()` and makes it idempotent — the cache is shared
    /// between the MCP server and the background watcher, both of which call
    /// `initialize()` at startup.
    init_done: Arc<tokio::sync::Mutex<bool>>,
}

impl StructureCache {
    /// Create a new cache for the given root directory
    pub fn new(root: PathBuf, exclude_patterns: Vec<String>) -> Self {
        let data = CacheData {
            version: CACHE_VERSION,
            root: root.to_string_lossy().to_string(),
            scanned_at: 0,
            files: HashMap::new(),
            tree: HashMap::new(),
            signatures: HashMap::new(),
        };

        // Load patterns from .gngignore (preferred) or legacy .glignore.
        let mut all_patterns = exclude_patterns;
        for name in [".gngignore", ".glignore"] {
            let p = root.join(name);
            if p.exists() {
                if let Ok(content) = std::fs::read_to_string(&p) {
                    for line in content.lines() {
                        let line = line.trim();
                        if !line.is_empty() && !line.starts_with('#') {
                            all_patterns.push(line.to_string());
                        }
                    }
                    info!("Loaded {} patterns from {}", all_patterns.len(), name);
                }
                break;
            }
        }

        Self {
            root,
            data: Arc::new(RwLock::new(data)),
            dirty: Arc::new(RwLock::new(false)),
            exclude_patterns: all_patterns,
            init_done: Arc::new(tokio::sync::Mutex::new(false)),
        }
    }

    /// Initialize cache - load from disk or scan filesystem.
    /// Idempotent: safe to call from both the MCP server and the shared
    /// background watcher; only the first call does the work.
    pub async fn initialize(&self) -> Result<()> {
        let mut done = self.init_done.lock().await;
        if *done {
            return Ok(());
        }
        self.initialize_inner().await?;
        *done = true;
        Ok(())
    }

    async fn initialize_inner(&self) -> Result<()> {
        let cache_path = self.cache_path();

        if cache_path.exists() {
            match self.load_from_disk().await {
                Ok(()) => {
                    // Validate a few random files to check staleness
                    if self.validate_sample().await {
                        info!("Loaded structure cache ({} files)", self.file_count().await);
                        return Ok(());
                    }
                    warn!("Cache stale, rescanning...");
                    // Keep what is already indexed; needs_indexing() checks each file.
                    let previous = self.data.read().await.files.clone();
                    self.full_scan().await?;
                    let mut data = self.data.write().await;
                    for (path, file) in data.files.iter_mut() {
                        if let Some(old) = previous.get(path).filter(|o| o.is_indexed) {
                            *file = old.clone();
                        }
                    }
                    return Ok(());
                }
                Err(e) => {
                    warn!("Failed to load cache: {}, rebuilding...", e);
                }
            }
        }

        self.full_scan().await?;
        self.persist().await?;

        Ok(())
    }

    /// Get cache file path. Prefer the new `.gng/` location; fall back to
    /// legacy `.code-graph/` if the user hasn't migrated yet.
    fn cache_path(&self) -> PathBuf {
        let preferred = self.root.join(CACHE_DIR).join(CACHE_FILE);
        if preferred.exists() {
            return preferred;
        }
        let legacy = self.root.join(LEGACY_CACHE_DIR).join(CACHE_FILE);
        if legacy.exists() {
            return legacy;
        }
        // Neither exists yet — write to the new location.
        preferred
    }

    /// Load cache from disk
    async fn load_from_disk(&self) -> Result<()> {
        let content = fs::read_to_string(self.cache_path()).await?;
        let loaded: CacheData = serde_json::from_str(&content)?;

        if loaded.version != CACHE_VERSION {
            anyhow::bail!("Cache version mismatch");
        }

        let mut data = self.data.write().await;
        *data = loaded;

        Ok(())
    }

    /// Validate a sample of files to check if cache is stale
    async fn validate_sample(&self) -> bool {
        let data = self.data.read().await;
        let files: Vec<_> = data.files.keys().take(5).cloned().collect();
        drop(data);

        for path_str in files {
            let path = PathBuf::from(&path_str);
            if let Ok(meta) = fs::metadata(&path).await {
                let data = self.data.read().await;
                if let Some(cached) = data.files.get(&path_str) {
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);

                    if mtime != cached.modified || meta.len() != cached.size {
                        return false;
                    }
                }
            } else {
                // File no longer exists
                return false;
            }
        }

        true
    }

    /// Full scan of the directory tree
    async fn full_scan(&self) -> Result<()> {
        info!("Scanning directory tree...");

        let root = self.root.clone();
        let exclude = self.exclude_patterns.clone();

        // Run walkdir in blocking thread
        let (files, tree) = tokio::task::spawn_blocking(move || {
            let mut files: HashMap<String, FileMeta> = HashMap::new();
            let mut tree: HashMap<String, DirEntry> = HashMap::new();

            for entry in WalkDir::new(&root)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| !should_exclude(e.path(), &exclude))
            {
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => continue,
                };

                let path = entry.path();
                let rel_path = path.strip_prefix(&root).unwrap_or(path);
                let rel_str = rel_path.to_string_lossy().to_string();

                if entry.file_type().is_file() {
                    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                        let lang = Language::from_extension(ext);
                        if !matches!(lang, Language::Unknown) {
                            let meta = entry.metadata().ok();
                            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                            let modified = meta
                                .and_then(|m| m.modified().ok())
                                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                                .map(|d| d.as_secs())
                                .unwrap_or(0);

                            files.insert(
                                path.to_string_lossy().to_string(),
                                FileMeta {
                                    path: path.to_string_lossy().to_string(),
                                    size,
                                    modified,
                                    language: format!("{:?}", lang),
                                    is_indexed: false,
                                    content_hash: 0,
                                },
                            );

                            // Add to parent dir entry
                            if let Some(parent) = rel_path.parent() {
                                let parent_str = if parent.as_os_str().is_empty() {
                                    ".".to_string()
                                } else {
                                    parent.to_string_lossy().to_string()
                                };
                                let filename = path
                                    .file_name()
                                    .map(|f| f.to_string_lossy().to_string())
                                    .unwrap_or_default();

                                tree.entry(parent_str).or_default().files.push(filename);
                            }
                        }
                    }
                } else if entry.file_type().is_dir() && path != root {
                    // Add directory to parent
                    if let Some(parent) = rel_path.parent() {
                        let parent_str = if parent.as_os_str().is_empty() {
                            ".".to_string()
                        } else {
                            parent.to_string_lossy().to_string()
                        };
                        let dirname = path
                            .file_name()
                            .map(|f| f.to_string_lossy().to_string())
                            .unwrap_or_default();

                        tree.entry(parent_str).or_default().dirs.push(dirname);
                    }

                    // Create entry for this dir
                    tree.entry(rel_str.clone()).or_insert_with(|| DirEntry {
                        name: rel_str,
                        files: vec![],
                        dirs: vec![],
                        file_count: 0,
                    });
                }
            }

            // Create root entry if missing
            tree.entry(".".to_string()).or_insert_with(|| DirEntry {
                name: ".".to_string(),
                files: vec![],
                dirs: vec![],
                file_count: 0,
            });

            // Calculate file counts per directory
            for entry in tree.values_mut() {
                entry.file_count = entry.files.len();
            }

            (files, tree)
        })
        .await?;

        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut data = self.data.write().await;
        data.files = files;
        data.tree = tree;
        data.scanned_at = now;

        info!("Scanned {} files", data.files.len());

        *self.dirty.write().await = true;

        Ok(())
    }

    /// Persist cache to disk
    pub async fn persist(&self) -> Result<()> {
        let dirty = *self.dirty.read().await;
        if !dirty {
            return Ok(());
        }

        let cache_dir = self.root.join(CACHE_DIR);
        fs::create_dir_all(&cache_dir).await?;

        let data = self.data.read().await;
        let content = serde_json::to_string_pretty(&*data)?;
        drop(data);

        // Always write to the new path; remove legacy after a successful write.
        let new_path = self.root.join(CACHE_DIR).join(CACHE_FILE);
        // Write then rename: a daemon killed mid-write must not leave a torn cache.
        let tmp_path = new_path.with_extension("json.tmp");
        fs::write(&tmp_path, content).await?;
        fs::rename(&tmp_path, &new_path).await?;
        let legacy = self.root.join(LEGACY_CACHE_DIR).join(CACHE_FILE);
        if legacy.exists() {
            let _ = fs::remove_file(&legacy).await;
        }
        *self.dirty.write().await = false;

        debug!("Persisted structure cache");

        Ok(())
    }

    /// Handle file created event
    pub async fn on_file_created(&self, path: &Path) {
        let path_str = path.to_string_lossy().to_string();

        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let lang = Language::from_extension(ext);
            if matches!(lang, Language::Unknown) {
                return;
            }

            let meta = fs::metadata(path).await.ok();
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);

            let mut data = self.data.write().await;
            data.files.insert(
                path_str.clone(),
                FileMeta {
                    path: path_str,
                    size,
                    modified,
                    language: format!("{:?}", lang),
                    is_indexed: false,
                    content_hash: 0,
                },
            );

            *self.dirty.write().await = true;
        }
    }

    /// Handle file modified event
    pub async fn on_file_modified(&self, path: &Path) {
        let path_str = path.to_string_lossy().to_string();

        if let Ok(meta) = fs::metadata(path).await {
            let mut data = self.data.write().await;
            if let Some(cached) = data.files.get_mut(&path_str) {
                cached.size = meta.len();
                cached.modified = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                cached.is_indexed = false;

                *self.dirty.write().await = true;
            }
        }
    }

    /// Handle file deleted event
    pub async fn on_file_deleted(&self, path: &Path) {
        let path_str = path.to_string_lossy().to_string();

        let mut data = self.data.write().await;
        if data.files.remove(&path_str).is_some() {
            *self.dirty.write().await = true;
        }
    }

    /// Mark file as indexed and store content hash
    /// Forget what was indexed. Used when the graph is empty: the cache is then wrong.
    pub async fn reset_indexed(&self) {
        let mut data = self.data.write().await;
        for file in data.files.values_mut() {
            file.is_indexed = false;
        }
        *self.dirty.write().await = true;
    }

    pub async fn mark_indexed(&self, path: &Path) {
        let path_str = path.to_string_lossy().to_string();
        let content_hash = Self::compute_content_hash(path);

        if !self.data.read().await.files.contains_key(&path_str) {
            self.on_file_created(path).await;
        }
        let mut data = self.data.write().await;
        if let Some(cached) = data.files.get_mut(&path_str) {
            cached.is_indexed = true;
            cached.content_hash = content_hash;
        }
        *self.dirty.write().await = true;
    }

    /// Update the per-file symbol signatures and return what changed since
    /// the last call. The watcher uses this to decide whether to emit a
    /// signature-change alert. Returns an empty vec on first observation
    /// (no prior signatures = no "change" — it's just initial population).
    pub async fn update_signatures(
        &self,
        path: &Path,
        new_sigs: Vec<(String, u64)>,
    ) -> Vec<SignatureChange> {
        let key = path.to_string_lossy().to_string();
        let mut data = self.data.write().await;

        let changes = match data.signatures.get(&key) {
            Some(prev) => {
                let prev_map: HashMap<&str, u64> =
                    prev.iter().map(|(s, h)| (s.as_str(), *h)).collect();
                let mut out = Vec::new();
                for (sym, new_hash) in &new_sigs {
                    if let Some(&old_hash) = prev_map.get(sym.as_str())
                        && old_hash != *new_hash
                    {
                        out.push(SignatureChange {
                            symbol: sym.clone(),
                            old_hash,
                            new_hash: *new_hash,
                        });
                    }
                    // Symbols that are NEW (not in prev) are not "changes" —
                    // they're additions. Watch alert is only for reshape of
                    // an existing public surface.
                }
                out
            }
            None => Vec::new(),
        };

        data.signatures.insert(key, new_sigs);
        *self.dirty.write().await = true;
        changes
    }

    /// Get file count
    pub async fn file_count(&self) -> usize {
        self.data.read().await.files.len()
    }

    /// Compute a fast hash of file content
    fn compute_content_hash(path: &Path) -> u64 {
        if let Ok(content) = std::fs::read(path) {
            let mut hasher = DefaultHasher::new();
            content.hash(&mut hasher);
            hasher.finish()
        } else {
            0
        }
    }

    /// Check if a file needs re-indexing (new or modified since last index)
    pub async fn needs_indexing(&self, path: &Path) -> bool {
        let path_str = path.to_string_lossy().to_string();
        let data = self.data.read().await;

        match data.files.get(&path_str) {
            None => true, // New file, needs indexing
            Some(cached) => {
                // If not marked as indexed, definitely needs indexing
                if !cached.is_indexed {
                    return true;
                }

                // Check if file has been modified since last cache
                if let Ok(meta) = std::fs::metadata(path) {
                    let current_mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);

                    // Quick check: if mtime and size match, likely unchanged
                    if current_mtime != cached.modified
                        && meta.len() == cached.size
                        && cached.content_hash != 0
                    {
                        return Self::compute_content_hash(path) != cached.content_hash;
                    }
                    if current_mtime == cached.modified && meta.len() == cached.size {
                        // But verify with content hash if we have one
                        if cached.content_hash != 0 {
                            let current_hash = Self::compute_content_hash(path);
                            if current_hash != cached.content_hash {
                                debug!("Content hash mismatch for {}, needs re-indexing", path_str);
                                return true;
                            }
                        }
                        return false; // File unchanged, no need to re-index
                    }

                    // mtime or size changed, needs re-indexing
                    true
                } else {
                    true // Can't read file, try to index anyway
                }
            }
        }
    }

    /// Update file's content hash after successful indexing
    #[allow(dead_code)]
    pub async fn set_content_hash(&self, path: &Path, hash: u64) {
        let path_str = path.to_string_lossy().to_string();
        let mut data = self.data.write().await;
        if let Some(cached) = data.files.get_mut(&path_str) {
            cached.content_hash = hash;
        }
        *self.dirty.write().await = true;
    }

    /// Compute and store content hash for a file
    #[allow(dead_code)]
    pub async fn update_content_hash(&self, path: &Path) {
        let hash = Self::compute_content_hash(path);
        self.set_content_hash(path, hash).await;
    }

    /// Read the last-indexed content hash for a file, if any. Returns None when
    /// we don't have a baseline yet (first index or cache miss).
    pub async fn get_content_hash(&self, path: &Path) -> Option<u64> {
        let path_str = path.to_string_lossy().to_string();
        let data = self.data.read().await;
        data.files
            .get(&path_str)
            .filter(|c| c.is_indexed && c.content_hash != 0)
            .map(|c| c.content_hash)
    }

    /// Hash the given content using the same algorithm as `compute_content_hash`
    /// so callers that already have the file bytes don't pay for a second read.
    pub fn hash_content(content: &[u8]) -> u64 {
        let mut hasher = DefaultHasher::new();
        content.hash(&mut hasher);
        hasher.finish()
    }

    /// Mark files in graph as indexed (for initial sync with existing graph)
    #[allow(dead_code)]
    pub async fn sync_indexed_from_paths(&self, indexed_paths: &[String]) {
        let mut data = self.data.write().await;
        for path in indexed_paths {
            if let Some(file) = data.files.get_mut(path) {
                file.is_indexed = true;
            }
        }
        *self.dirty.write().await = true;
    }

    /// Verify cache against graph - mark files as not indexed if missing from graph
    /// Returns count of stale files found
    pub async fn verify_against_graph(&self, graph_files: &[String]) -> usize {
        use std::collections::HashSet;
        // Graph paths are relative WITH a leading "./" (e.g. "./packages/x.ts");
        // normalize that off so they compare equal to the cache's root-stripped
        // relative form below.
        let graph_set: HashSet<&str> = graph_files
            .iter()
            .map(|s| s.trim_start_matches("./"))
            .collect();
        // The cache keys files by ABSOLUTE path, but the graph stores paths
        // RELATIVE to the project root. Comparing the two raw always misses, so
        // every file looked "not in graph" and the daemon re-indexed the whole
        // project on every startup — which re-resolved cross-file CALLS edges
        // lossily (2421 → ~200). Normalize the cache path to the graph's relative
        // form before comparing.
        let root_str = self.root.to_string_lossy();

        let mut data = self.data.write().await;
        let mut stale_count = 0;

        for (path, file) in data.files.iter_mut() {
            let rel = path
                .strip_prefix(root_str.as_ref())
                .map(|s| s.trim_start_matches('/'))
                .unwrap_or(path.as_str());
            if file.is_indexed && !graph_set.contains(rel) && !graph_set.contains(path.as_str()) {
                // File is marked indexed in cache but not in graph - mark for re-indexing
                debug!(
                    "File {} marked indexed but not in graph, will re-index",
                    path
                );
                file.is_indexed = false;
                file.content_hash = 0;
                stale_count += 1;
            }
        }

        if stale_count > 0 {
            *self.dirty.write().await = true;
        }

        stale_count
    }

    /// Get count of files that need indexing
    #[allow(dead_code)]
    pub async fn pending_index_count(&self) -> usize {
        self.data
            .read()
            .await
            .files
            .values()
            .filter(|f| !f.is_indexed)
            .count()
    }

    /// Get all files
    pub async fn get_files(&self) -> Vec<FileMeta> {
        self.data.read().await.files.values().cloned().collect()
    }

    /// Get files filtered by language
    pub async fn get_files_by_language(&self, language: &str) -> Vec<FileMeta> {
        self.data
            .read()
            .await
            .files
            .values()
            .filter(|f| f.language.to_lowercase() == language.to_lowercase())
            .cloned()
            .collect()
    }

    /// Get files in a directory (non-recursive)
    #[allow(dead_code)]
    pub async fn get_files_in_dir(&self, dir: &str) -> Vec<FileMeta> {
        let data = self.data.read().await;
        let dir_path = if dir == "." || dir.is_empty() {
            self.root.clone()
        } else {
            self.root.join(dir)
        };

        data.files
            .values()
            .filter(|f| {
                let file_path = PathBuf::from(&f.path);
                file_path.parent() == Some(&dir_path)
            })
            .cloned()
            .collect()
    }

    /// Get directory structure
    #[allow(dead_code)]
    pub async fn get_structure(&self, path: Option<&str>) -> StructureResponse {
        let data = self.data.read().await;

        let dir_key = path.unwrap_or(".");
        let dir = data.tree.get(dir_key);

        StructureResponse {
            path: dir_key.to_string(),
            files: dir.map(|d| d.files.clone()).unwrap_or_default(),
            dirs: dir.map(|d| d.dirs.clone()).unwrap_or_default(),
            total_files: data.files.len(),
            indexed_files: data.files.values().filter(|f| f.is_indexed).count(),
        }
    }

    /// Get summary stats
    pub async fn get_stats(&self) -> CacheStats {
        let data = self.data.read().await;

        let mut by_language: HashMap<String, usize> = HashMap::new();
        for file in data.files.values() {
            *by_language.entry(file.language.clone()).or_default() += 1;
        }

        CacheStats {
            total_files: data.files.len(),
            indexed_files: data.files.values().filter(|f| f.is_indexed).count(),
            total_dirs: data.tree.len(),
            by_language,
            scanned_at: data.scanned_at,
        }
    }
}

/// Response for structure queries
#[derive(Debug, Clone, Serialize)]
#[allow(dead_code)]
pub struct StructureResponse {
    pub path: String,
    pub files: Vec<String>,
    pub dirs: Vec<String>,
    pub total_files: usize,
    pub indexed_files: usize,
}

/// Cache statistics
#[derive(Debug, Clone, Serialize)]
pub struct CacheStats {
    pub total_files: usize,
    pub indexed_files: usize,
    pub total_dirs: usize,
    pub by_language: HashMap<String, usize>,
    pub scanned_at: u64,
}

/// Check if a path should be excluded
fn should_exclude(path: &Path, patterns: &[String]) -> bool {
    let path_str = path.to_string_lossy();
    let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

    // Default directory exclusions
    let dir_exclusions = [
        ".git",
        "node_modules",
        "__pycache__",
        ".venv",
        "venv",
        "target",
        "dist",
        "build",
        ".next",
        ".cache",
        "vendor",
        "deps",
        "_build",
        ".svelte-kit",
    ];

    for pattern in dir_exclusions {
        if path_str.contains(pattern) {
            return true;
        }
    }

    // Minified/bundled file exclusions (waste tokens, no useful structure)
    let minified_suffixes = [
        ".min.js",
        ".min.css",
        ".min.mjs",
        ".bundle.js",
        ".bundle.css",
        ".chunk.js",
        ".chunk.css",
        ".prod.js",
        ".production.js",
    ];

    for suffix in minified_suffixes {
        if filename.ends_with(suffix) {
            return true;
        }
    }

    // Also exclude common bundler outputs by pattern
    if filename.contains(".min.")
        || (filename.ends_with(".js") && filename.contains("-chunk-"))
        || (filename.ends_with(".js")
            && filename.len() > 20
            && filename.chars().filter(|c| c.is_numeric()).count() > 5)
    {
        return true;
    }

    // Custom exclusions
    for pattern in patterns {
        if let Some(ext) = pattern.strip_prefix("*.") {
            // Extension pattern
            if path
                .extension()
                .map(|e| e.to_str() == Some(ext))
                .unwrap_or(false)
            {
                return true;
            }
        } else if path_str.contains(pattern) {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    // Regression: the cache keys files by ABSOLUTE path while the graph stores
    // them RELATIVE with a leading "./". If verify_against_graph doesn't
    // normalize, every indexed file looks "not in graph" and the daemon
    // re-indexes the whole project on every startup (collapsing cross-file
    // CALLS edges). A present file must NOT be flagged stale despite the format
    // difference; a genuinely-missing one must be.
    #[tokio::test]
    async fn verify_against_graph_normalizes_abs_vs_dotrel() {
        let cache = StructureCache::new(std::path::PathBuf::from("/proj/root"), vec![]);
        let mk = |p: &str| FileMeta {
            path: p.to_string(),
            size: 0,
            modified: 0,
            language: "ts".to_string(),
            is_indexed: true,
            content_hash: 1,
        };
        {
            let mut d = cache.data.write().await;
            d.files.insert(
                "/proj/root/packages/a/x.ts".to_string(),
                mk("/proj/root/packages/a/x.ts"),
            );
            d.files.insert(
                "/proj/root/packages/a/gone.ts".to_string(),
                mk("/proj/root/packages/a/gone.ts"),
            );
        }
        // Graph reports only x.ts, relative with the "./" prefix.
        let stale = cache
            .verify_against_graph(&["./packages/a/x.ts".to_string()])
            .await;
        assert_eq!(
            stale, 1,
            "present file must not be stale despite abs-vs-dotrel format; only gone.ts is stale"
        );
    }

    // ── should_exclude — default dir exclusions ───────────────────────────────

    #[test]
    fn should_exclude_node_modules() {
        assert!(should_exclude(
            Path::new("project/node_modules/react/index.js"),
            &[]
        ));
    }

    #[test]
    fn should_exclude_target_dir() {
        assert!(should_exclude(
            Path::new("project/target/release/binary"),
            &[]
        ));
    }

    #[test]
    fn should_exclude_dot_git() {
        assert!(should_exclude(Path::new(".git/config"), &[]));
    }

    #[test]
    fn should_exclude_dist_dir() {
        assert!(should_exclude(Path::new("project/dist/main.js"), &[]));
    }

    #[test]
    fn should_exclude_next_cache() {
        assert!(should_exclude(Path::new("app/.next/cache/file"), &[]));
    }

    #[test]
    fn should_not_exclude_normal_src_file() {
        assert!(!should_exclude(Path::new("src/main.rs"), &[]));
    }

    #[test]
    fn should_not_exclude_ts_file() {
        assert!(!should_exclude(Path::new("src/index.ts"), &[]));
    }

    // ── should_exclude — minified file patterns ───────────────────────────────

    #[test]
    fn should_exclude_min_js() {
        assert!(should_exclude(Path::new("public/vendor.min.js"), &[]));
    }

    #[test]
    fn should_exclude_min_css() {
        assert!(should_exclude(Path::new("public/style.min.css"), &[]));
    }

    #[test]
    fn should_exclude_bundle_js() {
        assert!(should_exclude(Path::new("dist/app.bundle.js"), &[]));
    }

    #[test]
    fn should_exclude_chunk_js() {
        assert!(should_exclude(Path::new("dist/app-chunk-abc123.js"), &[]));
    }

    // ── should_exclude — custom patterns ─────────────────────────────────────

    #[test]
    fn should_exclude_custom_extension_pattern() {
        let patterns = vec!["*.log".to_string()];
        assert!(should_exclude(Path::new("logs/app.log"), &patterns));
        assert!(!should_exclude(Path::new("src/app.rs"), &patterns));
    }

    #[test]
    fn should_exclude_custom_path_substring() {
        let patterns = vec!["generated".to_string()];
        assert!(should_exclude(
            Path::new("src/generated/schema.ts"),
            &patterns
        ));
        assert!(!should_exclude(
            Path::new("src/manual/schema.ts"),
            &patterns
        ));
    }

    #[test]
    fn should_exclude_no_custom_patterns_passes_normal_file() {
        assert!(!should_exclude(Path::new("src/lib.rs"), &[]));
    }

    // ── initialize — idempotency + shared-instance freshness (audit issue 01) ─

    #[tokio::test]
    async fn initialize_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        let cache = StructureCache::new(dir.path().to_path_buf(), vec![]);
        cache.initialize().await.unwrap();
        let first = cache.file_count().await;
        // Second call (e.g. watcher after MCP init_cache) must be a no-op.
        cache.initialize().await.unwrap();
        assert_eq!(first, cache.file_count().await);
    }

    #[tokio::test]
    async fn watcher_events_update_shared_instance() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(StructureCache::new(dir.path().to_path_buf(), vec![]));
        cache.initialize().await.unwrap();
        assert_eq!(cache.file_count().await, 0);

        // Simulate the shared background watcher indexing a file that was
        // created after MCP-server startup (the issue-01 repro).
        let f = dir.path().join("late.rs");
        std::fs::write(&f, "fn late() {}").unwrap();
        cache.on_file_created(&f).await;
        cache.mark_indexed(&f).await;

        // The MCP server reads through its own clone of the same Arc.
        let server_handle = Arc::clone(&cache);
        let stats = server_handle.get_stats().await;
        assert_eq!(stats.total_files, 1);
        assert_eq!(stats.indexed_files, 1);
    }
}

#[cfg(test)]
mod incremental_tests {
    use super::*;

    fn touch(path: &Path) {
        let later = SystemTime::now() + std::time::Duration::from_secs(120);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(later)
            .unwrap();
    }

    /// A project with `names` indexed and the cache persisted.
    async fn indexed(names: &[&str]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for name in names {
            std::fs::write(tmp.path().join(name), "pub fn f() {}").unwrap();
        }
        let cache = StructureCache::new(tmp.path().to_path_buf(), vec![]);
        cache.initialize().await.unwrap();
        for name in names {
            cache.mark_indexed(&tmp.path().join(name)).await;
        }
        cache.persist().await.unwrap();
        tmp
    }

    async fn reopen(root: &Path) -> StructureCache {
        let cache = StructureCache::new(root.to_path_buf(), vec![]);
        cache.initialize().await.unwrap();
        cache
    }

    #[tokio::test]
    async fn new_timestamp_with_same_content_is_not_reindexed() {
        let tmp = indexed(&["a.rs"]).await;
        let cache = reopen(tmp.path()).await;
        touch(&tmp.path().join("a.rs"));
        assert!(!cache.needs_indexing(&tmp.path().join("a.rs")).await);
    }

    #[tokio::test]
    async fn one_changed_file_does_not_forget_the_others() {
        let tmp = indexed(&["a.rs", "b.rs"]).await;
        std::fs::write(tmp.path().join("a.rs"), "pub fn changed_body() {}").unwrap();
        let cache = reopen(tmp.path()).await;
        assert!(cache.needs_indexing(&tmp.path().join("a.rs")).await);
        assert!(!cache.needs_indexing(&tmp.path().join("b.rs")).await);
    }

    #[tokio::test]
    async fn file_added_later_is_remembered_once_indexed() {
        let tmp = indexed(&["a.rs"]).await;
        std::fs::write(tmp.path().join("new.rs"), "pub fn n() {}").unwrap();
        let cache = reopen(tmp.path()).await;
        cache.mark_indexed(&tmp.path().join("new.rs")).await;
        assert!(!cache.needs_indexing(&tmp.path().join("new.rs")).await);
    }
}
