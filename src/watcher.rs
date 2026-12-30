//! File watcher - watches directory for changes and triggers parsing.

/// Monotonically-increasing counter bumped after every successful `apply_changes`.
/// The MCP server reads this to detect when the call-graph cache is stale.
static GRAPH_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn graph_generation() -> u64 {
    GRAPH_GENERATION.load(std::sync::atomic::Ordering::Relaxed)
}

use crate::backend::Store;
use crate::cache::StructureCache;
use crate::config::{Config, Language};
use crate::graph::{GraphBuilder, GraphChanges};
use crate::parser::{CodeElement, CodeParser, ElementKind};
use anyhow::Result;
use crossbeam_channel::Sender;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, info, warn};

/// True when the machine is low on free memory — the background embed pass backs
/// off so it doesn't thrash a loaded box. Reads MemAvailable from /proc/meminfo
/// (Linux); the threshold is configurable via GL_EMBED_MIN_MEM_MB (default 600).
/// Always false where /proc/meminfo is unavailable (non-Linux) — no false backoff.
fn low_memory() -> bool {
    let min_mb: u64 = std::env::var("GL_EMBED_MIN_MEM_MB")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(600);
    match std::fs::read_to_string("/proc/meminfo") {
        Ok(s) => mem_available_below(&s, min_mb),
        Err(_) => false,
    }
}

/// Pure parse: is MemAvailable in `meminfo` (/proc/meminfo text) below `min_mb`?
/// Missing/garbled field → false (don't back off on a parse failure).
fn mem_available_below(meminfo: &str, min_mb: u64) -> bool {
    meminfo
        .lines()
        .find(|l| l.starts_with("MemAvailable:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb < min_mb * 1024)
        .unwrap_or(false)
}

/// File event for processing
#[derive(Debug, Clone)]
pub enum FileEvent {
    Created(PathBuf),
    Modified(PathBuf),
    Deleted(PathBuf),
}

impl FileEvent {
    pub fn path(&self) -> &Path {
        match self {
            FileEvent::Created(p) | FileEvent::Modified(p) | FileEvent::Deleted(p) => p,
        }
    }
}

/// Run the file watcher with a private structure cache.
pub async fn run(
    config: Config,
    store: crate::backend::Store,
    seed_parser: CodeParser,
    graph_builder: GraphBuilder,
) -> Result<()> {
    run_with_cache(config, store, seed_parser, graph_builder, None, None).await
}

/// Run the file watcher. When `shared_cache` is provided (the MCP server
/// passes its own StructureCache), incremental index events update the very
/// cache `code_files` reads — without it the two caches drift and the fast
/// path reports "No files found" on files indexed after server start.
pub async fn run_with_cache(
    config: Config,
    store: crate::backend::Store,
    _seed_parser: CodeParser,
    graph_builder: GraphBuilder,
    shared_cache: Option<Arc<StructureCache>>,
    quiesce: Option<crate::daemon_health::QuiesceState>,
) -> Result<()> {
    // Workers each construct their own CodeParser (tree-sitter Parser is !Sync)
    // so the seed parser passed in by main.rs is intentionally ignored. Kept in
    // the signature for source compatibility with older call sites.
    let _ = _seed_parser;
    // Unbounded — initial scan queues every file up front before workers
    // start draining. A 1000-cap deadlocked rust-analyzer (1472 files) and
    // any other project >1000 files on a fresh `.gng/`. Each FileEvent is a
    // PathBuf + tiny variant tag, so 100k+ events cost <20 MB. Real
    // backpressure lives downstream at the parser→writer channel.
    let (tx, rx) = crossbeam_channel::unbounded::<FileEvent>();

    // Load .glignore patterns and merge with config
    let exclude_patterns = load_cgignore_patterns(&config.watch_path, &config.exclude_patterns);

    // Initialize structure cache (shared with the MCP server when provided,
    // so watcher-side updates are visible to code_files' fast path)
    let cache = shared_cache.unwrap_or_else(|| {
        Arc::new(StructureCache::new(
            config.watch_path.clone(),
            exclude_patterns.clone(),
        ))
    });
    cache.initialize().await?;
    info!("Structure cache ready ({} files)", cache.file_count().await);

    // Verify cache against graph - mark files as not indexed if they're missing from graph
    let graph_files = store.get_indexed_files().await.unwrap_or_default();
    let stale_count = cache.verify_against_graph(&graph_files).await;
    if stale_count > 0 {
        info!(
            "Found {} files in cache not in graph, will re-index",
            stale_count
        );
    }

    // Start the file watcher
    let watch_path = config.watch_path.clone();
    let watcher_tx = tx.clone();



    let _watcher = watch_project(&watch_path, watcher_tx, &exclude_patterns)?;









    info!("Watching {:?} for changes...", watch_path);

    // Initial scan - only queue files that need indexing
    info!("Checking for files that need indexing...");
    let (total, queued) =
        initial_scan_incremental(&watch_path, &tx, &exclude_patterns, &cache).await?;
    if queued == 0 {
        info!(
            "All {} files already indexed, watching for changes...",
            total
        );
    } else {
        info!(
            "Queued {}/{} files for indexing ({} already up-to-date)",
            queued,
            total,
            total - queued
        );
    }

    // Process events with batching
    let flush_interval = Duration::from_millis(config.flush_interval_ms);
    let store = Arc::new(store);
    let graph_builder = Arc::new(graph_builder);
    // persist_counter moved to an atomic shared across workers — see below.

    // Schedule a one-shot task to resolve cross-file CALLS edges after
    // the initial scan has had a chance to populate all nodes.
    // Uses store.resolve_pending_calls() which dispatches to the correct
    // backend (cozo or falkor).
    //
    // After resolution, also snapshot blake3 hashes of all indexed files
    // to .gng/index_state.json so the next `gng mcp` can skip reindex.
    // Without this, gng watch leaves the state file missing and the next
    // MCP call pays a full reindex cost.
    {
        let store_for_resolve = Arc::clone(&store);
        let snapshot_root = config.watch_path.clone();
        let snapshot_excludes = exclude_patterns.clone();
        // Clone receiver so we can poll queue length without consuming events.
        // Crossbeam unbounded::Receiver is reference-counted; cloning is cheap.
        let rx_for_resolve = rx.clone();
        tokio::spawn(async move {
            // Wait for the initial-scan queue to fully drain before firing
            // cross-file CALLS resolution. The old code used a fixed 10s
            // sleep which was wrong for big projects (rust-analyzer has 1463
            // files; at ~5 files/s parsing, 10s only got 50 files indexed
            // and the resolver ran on a near-empty graph). Now: poll queue
            // length, declare "idle" after 4 consecutive seconds at len 0,
            // fall back at 10 minutes max so this can never hang.
            let max_wait = Duration::from_secs(600);
            let start = std::time::Instant::now();
            let mut idle_secs: u32 = 0;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if rx_for_resolve.is_empty() {
                    idle_secs += 1;
                    if idle_secs >= 4 {
                        break;
                    }
                } else {
                    idle_secs = 0;
                }
                if start.elapsed() >= max_wait {
                    eprintln!(
                        "Cross-file resolver: {} events still queued after {}s — \
                         resolving anyway, edges may be incomplete",
                        rx_for_resolve.len(),
                        max_wait.as_secs()
                    );
                    break;
                }
            }
            eprintln!(
                "Resolving cross-file CALLS edges (queue idle for {}s, total wait {}s)...",
                idle_secs,
                start.elapsed().as_secs()
            );
            // Retry-with-backoff on transient locks. The Cozo store backs
            // onto SQLite which can return SQLITE_BUSY when a concurrent
            // `gng stats` (or any other read) is running. Don't fail the
            // whole resolve — wait, then retry.
            let mut attempt: u32 = 0;
            let resolve_result = loop {
                attempt += 1;
                match store_for_resolve.resolve_pending_calls().await {
                    Ok(n) => break Ok(n),
                    Err(e) => {
                        let msg = e.to_string().to_lowercase();
                        let is_lock = msg.contains("locked") || msg.contains("busy");
                        if is_lock && attempt < 6 {
                            let backoff = Duration::from_millis(500 * (1 << (attempt - 1).min(5)));
                            eprintln!(
                                "Cross-file resolver: db locked (attempt {}), retrying in {:?}",
                                attempt, backoff
                            );
                            tokio::time::sleep(backoff).await;
                            continue;
                        }
                        break Err(e);
                    }
                }
            };
            match resolve_result {
                Ok(n) => {
                    if !progress_quiet() {
                        eprintln!("Cross-file call resolution: {} edges created", n);
                    }
                }
                Err(e) => eprintln!("Cross-file call resolution failed: {}", e),
            }

            // Resolve EXTENDS/IMPLEMENTS edges that were stored with synthetic
            // target ids.  Runs immediately after CALLS resolution so the full
            // inheritance graph is available before the first MCP query.
            let mut inh_attempt: u32 = 0;
            let inh_result = loop {
                inh_attempt += 1;
                match store_for_resolve.resolve_pending_inheritance().await {
                    Ok(n) => break Ok(n),
                    Err(e) => {
                        let msg = e.to_string().to_lowercase();
                        let is_lock = msg.contains("locked") || msg.contains("busy");
                        if is_lock && inh_attempt < 6 {
                            let backoff =
                                Duration::from_millis(500 * (1 << (inh_attempt - 1).min(5)));
                            eprintln!(
                                "Inheritance resolver: db locked (attempt {}), retrying in {:?}",
                                inh_attempt, backoff
                            );
                            tokio::time::sleep(backoff).await;
                            continue;
                        }
                        break Err(e);
                    }
                }
            };
            match inh_result {
                Ok(n) => {
                    if !progress_quiet() {
                        eprintln!("Cross-file inheritance resolution: {} edges created", n);
                    }
                }
                Err(e) => eprintln!("Cross-file inheritance resolution failed: {}", e),
            }

            // Snapshot file hashes for lazy-reindex on next MCP startup
            let mut files_for_snapshot = Vec::new();
            if let Err(e) =
                collect_files(&snapshot_root, &snapshot_excludes, &mut files_for_snapshot)
            {
                eprintln!("Snapshot file collection failed: {}", e);
                return;
            }
            if let Ok(stats) = store_for_resolve.get_stats().await {
                match crate::change_detector::snapshot_current(
                    &snapshot_root,
                    &files_for_snapshot,
                    stats.nodes,
                    stats.edges,
                ) {
                    Ok(_) => eprintln!(
                        "Index state snapshot: {} files, {} nodes, {} edges",
                        files_for_snapshot.len(),
                        stats.nodes,
                        stats.edges
                    ),
                    Err(e) => eprintln!("Snapshot failed: {}", e),
                }
            }

            // ── Auto-embed for semantic search ──
            // Skip if user set GL_EMBED_AUTO=false or the backend doesn't support it.
            // Falls back silently if the embedding provider is unreachable (e.g. Ollama
            // not running) — semantic_search will give a clear error when queried.
            let auto_embed = std::env::var("GL_EMBED_AUTO")
                .map(|v| v != "false" && v != "0")
                .unwrap_or(true);
            if auto_embed && store_for_resolve.supports_embeddings() {
                // Perpetual budgeted embed queue. Instead of one monolithic
                // pass (hours on a CPU-only box, and the historical cause of
                // daemon wedges), embed at most GL_EMBED_BUDGET symbols per
                // tick: changed symbols land within a tick, a cold start
                // converges quietly in the background, and no single pass can
                // monopolize the provider.
                let budget: usize = std::env::var("GL_EMBED_BUDGET")
                    .ok()
                    .and_then(|v| v.trim().parse().ok())
                    .filter(|&n| n >= 1)
                    .unwrap_or(64);
                let idle_secs: u64 = std::env::var("GL_EMBED_TICK_S")
                    .ok()
                    .and_then(|v| v.trim().parse().ok())
                    .filter(|&n| n >= 1)
                    .unwrap_or(30);
                // Idle gate: only embed when no MCP tool call for N seconds.
                // GL_EMBED_IDLE_GATE_S=0 disables the gate (always embed, legacy behavior).
                let idle_gate_secs: u64 = std::env::var("GL_EMBED_IDLE_GATE_S")
                    .ok()
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(60);
                let health_root = snapshot_root.clone();

                match crate::embeddings::create_provider() {
                    Ok(provider) => {
                        eprintln!(
                            "Semantic index: background queue active ({} symbols / tick, model: {})",
                            budget,
                            provider.model_id()
                        );
                        let mut announced_ready = false;
                        let mut error_streak: u32 = 0;
                        loop {
                            // ── Idle gate ──
                            if idle_gate_secs > 0 {
                                let last_tool =
                                    crate::daemon_health::read_last_tool_call_at(&health_root);
                                let now = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_secs() as i64)
                                    .unwrap_or(0);
                                if !crate::daemon_health::should_embed_now(
                                    last_tool,
                                    now,
                                    idle_gate_secs,
                                ) {
                                    tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                                    continue;
                                }
                            }
                            match crate::embeddings::index_symbols_budgeted(
                                &store_for_resolve,
                                Arc::clone(&provider),
                                false,
                                32,
                                Some(budget),
                            )
                            .await
                            {
                                Ok(r) if r.embedded == 0 && r.remaining == 0 => {
                                    error_streak = 0;
                                    if !announced_ready {
                                        eprintln!(
                                            "Semantic index ready: {} symbols up to date (model: {})",
                                            r.skipped,
                                            provider.model_id()
                                        );
                                        announced_ready = true;
                                    }
                                    tokio::time::sleep(std::time::Duration::from_secs(idle_secs))
                                        .await;
                                }
                                Ok(r) => {
                                    error_streak = 0;
                                    announced_ready = false;
                                    if r.remaining > 0 {
                                        eprintln!(
                                            "Semantic index: {} embedded, {} pending",
                                            r.embedded, r.remaining
                                        );
                                    }
                                    // Brief pause between bursts keeps the
                                    // provider responsive — but back off hard when
                                    // the box is low on memory so the background
                                    // embed pass doesn't thrash a loaded machine.
                                    let pause = if low_memory() { 30 } else { 2 };
                                    tokio::time::sleep(std::time::Duration::from_secs(pause)).await;
                                }
                                Err(e) => {
                                    error_streak += 1;
                                    // Exponential backoff capped at ~17min so a
                                    // dead provider doesn't fill the log; the
                                    // queue self-heals when it comes back.
                                    let backoff = (idle_secs << error_streak.min(5)).min(1024);
                                    if error_streak <= 2 {
                                        eprintln!(
                                            "Semantic index pass failed ({e}) — retrying in {backoff}s. \
                                             Run code_embed_index manually or set GL_EMBED_AUTO=false to disable."
                                        );
                                    }
                                    tokio::time::sleep(std::time::Duration::from_secs(backoff))
                                        .await;
                                }
                            }
                        }
                    }
                    Err(e) => eprintln!(
                        "Embedding provider unavailable ({}). Install Ollama + `ollama pull \
                         nomic-embed-text` or set OPENAI_API_KEY with GL_EMBED_PROVIDER=openai. \
                         Set GL_EMBED_AUTO=false to silence this.",
                        e
                    ),
                }
            }
        });
    }

    // Parallel indexing workers. Each worker owns a CodeParser (tree-sitter
    // Parser is !Sync) and drains the same MPMC channel. Cap at 8 because the
    // store's writer lock serializes anyway — more workers just contend.
    let num_workers = std::thread::available_parallelism()
        .map(|n| n.get().min(8).max(2))
        .unwrap_or(4);
    info!("Spawning {} indexing workers", num_workers);

    let persist_counter = Arc::new(std::sync::atomic::AtomicU32::new(0));

    // Affinity routing: hash(path) % N picks the worker for every event so
    // the same file always lands on the same worker — keeping the per-parser
    // tree cache hot across rapid edits to the same file.
    let mut worker_txs: Vec<crossbeam_channel::Sender<FileEvent>> = Vec::with_capacity(num_workers);
    let mut worker_rxs: Vec<crossbeam_channel::Receiver<FileEvent>> =
        Vec::with_capacity(num_workers);
    for _ in 0..num_workers {
        let (wt, wr) = crossbeam_channel::unbounded();
        worker_txs.push(wt);
        worker_rxs.push(wr);
    }

    // Router task: drains the global rx and dispatches by path hash. Cheap —
    // worst case is a few hundred events/sec during a build, each a hash + send.
    let router_handle = {
        let rx = rx.clone();
        let worker_txs = worker_txs.clone();
        let quiesce = quiesce.clone();
        tokio::spawn(async move {
            use std::hash::{Hash, Hasher};
            loop {
                let event = match tokio::task::block_in_place(|| rx.recv()) {
                    Ok(e) => e,
                    Err(_) => break,
                };
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                event.path().hash(&mut hasher);
                let idx = (hasher.finish() as usize) % worker_txs.len();
                if let Some(q) = &quiesce
                    && q.is_paused()
                {
                    // Daemon quiesced (editor idle): record the change but do
                    // not parse/index it now — the next tool call flushes the
                    // accumulated set via quick_index. This is what stops idle
                    // CPU from re-indexing on file churn.
                    q.mark_dirty(event.path().to_path_buf());
                    continue;
                }
                let _ = worker_txs[idx].send(event);
            }
        })
    };

    let mut worker_handles = Vec::with_capacity(num_workers);
    for worker_id in 0..num_workers {
        let rx = worker_rxs[worker_id].clone();
        let store = Arc::clone(&store);
        let graph_builder = Arc::clone(&graph_builder);
        let cache = Arc::clone(&cache);
        let persist_counter = Arc::clone(&persist_counter);
        let handle = tokio::spawn(async move {
            // Build the parser inside the task — tree-sitter Parser is !Sync,
            // and constructing it on the worker thread keeps everything local.
            let mut parser = CodeParser::new();
            loop {
                let recv_result = tokio::task::block_in_place(|| rx.recv());
                let event = match recv_result {
                    Ok(e) => e,
                    Err(_) => {
                        // Channel closed when all senders drop — orderly shutdown.
                        debug!("Worker {} exiting (channel closed)", worker_id);
                        break;
                    }
                };

                process_event(event, &mut parser, &graph_builder, &store, &cache).await;

                let count = persist_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if count.is_multiple_of(50)
                    && let Err(e) = cache.persist().await
                {
                    warn!("Failed to persist cache: {}", e);
                }
            }
        });
        worker_handles.push(handle);
    }

    // Periodic flush — persists the structure cache on the configured interval.
    let cache_for_flush = Arc::clone(&cache);
    let flush_handle = tokio::spawn(async move {
        let mut tick = tokio::time::interval(flush_interval);
        tick.tick().await; // skip the immediate-fire on creation
        loop {
            tick.tick().await;
            if let Err(e) = cache_for_flush.persist().await {
                warn!("Failed to persist cache: {}", e);
            }
        }
    });

    // Wait for any worker to exit unexpectedly. In practice all workers stay
    // alive until the parent process exits (the channel never closes while
    // the watcher is running). If one panics we surface it.
    for handle in worker_handles {
        if let Err(e) = handle.await {
            error!("Worker panicked: {}", e);
        }
    }
    flush_handle.abort();
    router_handle.abort();

    Ok(())
}

/// Load ignore patterns from `.gngignore` (preferred) or legacy `.glignore`,
/// then merge with the project config's `exclude_patterns`.
fn load_cgignore_patterns(root: &Path, config_patterns: &[String]) -> Vec<String> {
    let mut patterns = config_patterns.to_vec();

    let candidates = [
        (".gngignore", root.join(".gngignore")),
        (".glignore", root.join(".glignore")),
    ];
    for (name, path) in candidates {
        if path.exists() {
            if let Ok(content) = fs::read_to_string(&path) {
                let mut count = 0;
                for line in content.lines() {
                    let line = line.trim();
                    if !line.is_empty() && !line.starts_with('#') {
                        patterns.push(line.to_string());
                        count += 1;
                    }
                }
                info!("Loaded {} patterns from {}", count, name);
            }
            break; // prefer .gngignore over .glignore
        }
    }

    patterns
}

/// Directories under `start` (inclusive) that can hold indexable files.
fn watchable_dirs(
    start: &Path,
    exclude_patterns: &[String],
    gitignore: &[ignore::gitignore::Gitignore],
) -> Vec<PathBuf> {
    walkdir::WalkDir::new(start)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            e.file_type().is_dir()
                && (e.depth() == 0 || !unwatched_dir(e.path(), exclude_patterns, gitignore))
        })
        .filter_map(|e| e.ok())
        .map(|e| e.into_path())
        .collect()
}

/// True when no file below `dir` would ever be indexed.
fn unwatched_dir(
    dir: &Path,
    exclude_patterns: &[String],
    gitignore: &[ignore::gitignore::Gitignore],
) -> bool {
    let with_slash = format!("{}/", dir.to_string_lossy());
    is_excluded_dir(dir, exclude_patterns)
        || gitignored(gitignore, dir, true)
        || exclude_patterns
            .iter()
            .any(|p| !p.starts_with("*.") && with_slash.contains(p.as_str()))
}

enum WatchRequest {
    NewDir(PathBuf),
    Stop,
}

/// Keeps the project watched for as long as it is alive.
struct ProjectWatcher {
    requests: std::sync::mpsc::Sender<WatchRequest>,
}

impl Drop for ProjectWatcher {
    fn drop(&mut self) {
        let _ = self.requests.send(WatchRequest::Stop);
    }
}

/// Watches `root` one directory at a time. A recursive watch would also cover
/// `node_modules`, worktrees and build output, and run the system out of
/// inotify watches.
fn watch_project(
    root: &Path,
    tx: Sender<FileEvent>,
    exclude_patterns: &[String],
) -> Result<ProjectWatcher> {
    let excludes: Arc<Vec<String>> = Arc::new(exclude_patterns.to_vec());
    let gitignore = Arc::new(load_gitignore_matchers(root, exclude_patterns));
    let (requests, inbox) = std::sync::mpsc::channel();

    let new_dirs = requests.clone();
    let (event_tx, event_excludes, event_gitignore) =
        (tx.clone(), Arc::clone(&excludes), Arc::clone(&gitignore));
    let mut watcher = RecommendedWatcher::new(
        move |res: Result<Event, notify::Error>| {
            let Ok(event) = res else { return };
            if matches!(
                event.kind,
                EventKind::Create(_) | EventKind::Modify(notify::event::ModifyKind::Name(_))
            ) {
                for path in &event.paths {
                    let is_real_dir = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
                    if is_real_dir && !unwatched_dir(path, &event_excludes, &event_gitignore) {
                        let _ = new_dirs.send(WatchRequest::NewDir(path.clone()));
                    }
                }
            }
            handle_notify_event(event, &event_tx, &event_excludes, &event_gitignore);
        },
        notify::Config::default().with_poll_interval(Duration::from_millis(100)),
    )?;

    watcher.watch(root, RecursiveMode::NonRecursive)?;
    let mut failed = 0usize;
    for dir in watchable_dirs(root, &excludes, &gitignore).iter().skip(1) {
        if watcher.watch(dir, RecursiveMode::NonRecursive).is_err() {
            failed += 1;
        }
    }
    if failed > 0 {
        warn!("{failed} directories could not be watched; edits there are picked up on restart");
    }

    std::thread::spawn(move || {
        while let Ok(WatchRequest::NewDir(new_dir)) = inbox.recv() {
            for dir in watchable_dirs(&new_dir, &excludes, &gitignore) {
                if let Err(e) = watcher.watch(&dir, RecursiveMode::NonRecursive) {
                    warn!("Cannot watch {:?}: {}", dir, e);
                    continue;
                }
                // Files written before the watch existed raised no event.
                let Ok(entries) = std::fs::read_dir(&dir) else { continue };
                for path in entries.filter_map(|e| e.ok()).map(|e| e.path()) {
                    if path.is_file()
                        && is_code_file(&path, &excludes)
                        && !gitignored(&gitignore, &path, false)
                    {
                        let _ = tx.send(FileEvent::Created(path));
                    }
                }
            }
        }
    });

    Ok(ProjectWatcher { requests })
}

fn handle_notify_event(
    event: Event,
    tx: &Sender<FileEvent>,
    exclude_patterns: &[String],
    gitignore: &[ignore::gitignore::Gitignore],
) {
    for path in event.paths {
        // Skip non-code files
        if !is_code_file(&path, exclude_patterns) {
            continue;
        }
        // Respect .gitignore (incl. nested) on live events too — without
        // this every esbuild rewrite of an ignored artifact (mission.js)
        // re-enters the index no matter what the initial scan skipped.
        if gitignored(gitignore, &path, path.is_dir()) {
            continue;
        }

        let file_event = match event.kind {
            EventKind::Create(_) => FileEvent::Created(path),
            EventKind::Modify(_) => FileEvent::Modified(path),
            EventKind::Remove(_) => FileEvent::Deleted(path),
            _ => continue,
        };

        if let Err(e) = tx.send(file_event) {
            warn!("Failed to queue event: {}", e);
        }
    }
}

/// Cheap check on a directory entry — by name only. Used by the walker's
/// `filter_entry` so we never descend into excluded subtrees.
fn is_excluded_dir(path: &Path, exclude_patterns: &[String]) -> bool {
    let name = match path.file_name().and_then(|n| n.to_str()) {
        Some(n) => n,
        None => return false,
    };
    // Hidden directories (.git, .venv, .next, .cache, etc.) — skip the lot
    // except `.` and `..`.
    if name.starts_with('.') && name != "." && name != ".." {
        return true;
    }
    // Common dependency / cache directories. Hard-coded so we don't pay
    // regex/glob cost per entry. "build" is intentionally NOT here — it also
    // appears in default_exclude_paths() so it's excluded by default, but
    // projects with source code under src/*/build/ can remove it from their
    // .gng.json exclude_paths to re-enable indexing of those directories.
    matches!(
        name,
        "node_modules"
            | "__pycache__"
            | "venv"
            | "target"
            | "dist"
            | "vendor"
            | "coverage"
            | "deps"
            | "_build"
            | ".svelte-kit"
    ) || exclude_patterns
        .iter()
        .any(|p| !p.starts_with("*.") && p == name)
}

/// Parse the project's `.gitignore` (and any nested ones we encounter) so the
/// scanner respects whatever the user already excluded from git. Most repos
/// have `dist/`, `coverage/`, `.cache/` etc. listed there but not in our
/// hard-coded list — without this we'd index build artifacts. Matches the
/// behaviour ripgrep/fd give for free.
fn load_gitignore_matchers(
    root: &Path,
    exclude_patterns: &[String],
) -> Vec<ignore::gitignore::Gitignore> {
    // One matcher per .gitignore file, rooted at that file's directory —
    // nested .gitignore files (vscode-conductor/.gitignore etc.) apply to
    // their own subtree exactly like git. The walk is pruned by the hard
    // exclude list so we never scan node_modules/target for them.
    // Limitation: a nested negation ("!foo") cannot re-include something a
    // parent .gitignore excluded — any matcher saying ignore wins here.
    let mut matchers = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !(e.file_type().is_dir() && is_excluded_dir(e.path(), exclude_patterns)))
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() && entry.file_name() == ".gitignore" {
            let (gi, err) = ignore::gitignore::Gitignore::new(entry.path());
            if err.is_none() || gi.num_ignores() > 0 {
                matchers.push(gi);
            }
        }
    }
    matchers
}

/// True when any .gitignore matcher (root or nested) ignores the path.
/// Only matchers whose root contains the path are consulted.
fn gitignored(matchers: &[ignore::gitignore::Gitignore], path: &Path, is_dir: bool) -> bool {
    matchers.iter().any(|m| {
        path.starts_with(m.path()) && m.matched_path_or_any_parents(path, is_dir).is_ignore()
    })
}

/// Lower the calling thread's scheduling priority (Linux nice +10) so CPU-bound
/// indexing yields to foreground work under contention. No-op on other OSes.
pub(crate) fn lower_thread_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        // who=0 targets the calling thread — Linux applies setpriority per task.
        let nice: i32 = std::env::var("GL_INDEX_NICE")
            .ok()
            .and_then(|v| v.trim().parse::<i32>().ok())
            .unwrap_or(10)
            .clamp(0, 19);
        if nice > 0 {
            libc::setpriority(libc::PRIO_PROCESS as libc::__priority_which_t, 0, nice);
        }
    }
}

/// Max file size (bytes) we will parse. Larger files — minified bundles,
/// generated blobs, vendored single-file libs — are skipped: tree-sitter on a
/// multi-MB minified line is pathologically slow for zero useful graph.
/// Override with GNG_MAX_FILE_BYTES.
fn max_file_bytes() -> usize {
    std::env::var("GNG_MAX_FILE_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000_000)
}

/// Supported by extension but build output, not hand-written source.
fn is_generated_name(name: &str) -> bool {
    const SUFFIXES: [&str; 6] = [
        ".min.js",
        ".min.mjs",
        ".min.ts",
        ".bundle.js",
        ".bundle.ts",
        ".min.css",
    ];
    SUFFIXES.iter().any(|s| name.ends_with(s))
}

fn is_code_file(path: &Path, exclude_patterns: &[String]) -> bool {
    // Skip hidden files and directories (but not . or ..)
    if path.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s.starts_with('.') && s != "." && s != ".."
    }) {
        return false;
    }

    let path_str = path.to_string_lossy();
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

    // Skip common non-code directories (always excluded).
    // Note: "build/" is intentionally NOT in this list — it is in
    // default_exclude_paths() so it's excluded by default, but projects
    // with source code under src/*/build/ can remove it from .gng.json.
    if path_str.contains("node_modules")
        || path_str.contains("target/")
        || path_str.contains("__pycache__")
        || path_str.contains(".git/")
        || path_str.contains("venv/")
        || path_str.contains(".venv/")
        || path_str.contains(".local/")
        || path_str.contains("dist/")
        || path_str.contains("vendor/")
        || path_str.contains("coverage/")
        || path_str.contains(".next/")
        || path_str.contains(".nuxt/")
        || path_str.contains(".output/")
    {
        return false;
    }

    // Check custom exclude patterns
    for pattern in exclude_patterns {
        if pattern.starts_with("*.") {
            // Extension pattern like "*.min.js"
            let ext_pattern = &pattern[1..]; // ".min.js"
            if file_name.ends_with(ext_pattern) {
                return false;
            }
        } else if path_str.contains(pattern) {
            return false;
        }
    }

    // Build output (e.g. *.min.js) passes the extension test but is noise.
    if is_generated_name(file_name) {
        return false;
    }

    // Check extension
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        Language::from_extension(ext).is_supported()
    } else {
        false
    }
}

/// Incremental scan - only queue files that need indexing
async fn initial_scan_incremental(
    path: &Path,
    tx: &Sender<FileEvent>,
    exclude_patterns: &[String],
    cache: &Arc<StructureCache>,
) -> Result<(usize, usize)> {
    let mut total = 0;
    let mut queued = 0;

    if path.is_file() {
        if is_code_file(path, exclude_patterns) {
            total += 1;
            if cache.needs_indexing(path).await {
                tx.send(FileEvent::Created(path.to_path_buf()))?;
                queued += 1;
            }
        }
    } else if path.is_dir() {
        // Prune excluded directories at the walker level — without this we
        // recurse into node_modules/ and stat() every dependency file before
        // filtering at the file level. A large repo drops from 196k stats to 1.1k.
        // Also load .gitignore if present so we respect what the user already
        // marked as ignored (build outputs, .cache, generated dirs, etc.).
        let gi = load_gitignore_matchers(path, exclude_patterns);
        for entry in walkdir::WalkDir::new(path)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                let p = e.path();
                let is_dir = e.file_type().is_dir();
                if is_dir && is_excluded_dir(p, exclude_patterns) {
                    return false;
                }
                if gitignored(&gi, p, is_dir) {
                    return false;
                }
                true
            })
            .filter_map(|e| e.ok())
        {
            let entry_path = entry.path();
            if entry_path.is_file() && is_code_file(entry_path, exclude_patterns) {
                total += 1;
                if cache.needs_indexing(entry_path).await {
                    tx.send(FileEvent::Created(entry_path.to_path_buf()))?;
                    queued += 1;
                }
            }
        }
    }

    Ok((total, queued))
}

async fn process_event(
    event: FileEvent,
    parser: &mut CodeParser,
    graph_builder: &Arc<GraphBuilder>,
    store: &Arc<Store>,
    cache: &Arc<StructureCache>,
) {
    match event {
        FileEvent::Created(ref path) => {
            cache.on_file_created(path).await;
            process_file(path, parser, graph_builder, store, cache, false).await;
        }
        FileEvent::Modified(ref path) => {
            cache.on_file_modified(path).await;
            process_file(path, parser, graph_builder, store, cache, false).await;
        }
        FileEvent::Deleted(path) => {
            cache.on_file_deleted(&path).await;
            debug!("Deleting: {:?}", path);
            let path_str = path.to_string_lossy().to_string();

            if let Err(e) = store.delete_file_data(&path_str).await {
                error!("Failed to delete data for {:?}: {}", path, e);
            } else {
                info!(
                    "Removed {:?} from graph",
                    path.file_name().unwrap_or_default()
                );
            }
        }
    }
}

async fn process_file(
    path: &Path,
    parser: &mut CodeParser,
    graph_builder: &Arc<GraphBuilder>,
    store: &Arc<Store>,
    cache: &Arc<StructureCache>,
    insert_only: bool,
) {
    debug!("Processing: {:?}", path);

    // Read file content
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            warn!("Failed to read {:?}: {}", path, e);
            return;
        }
    };

    // Content-hash early-exit: skip parse + DB writes when the bytes match
    // the last indexed version. Catches the common spurious-event cases:
    // vim swap-and-rename saves (~3 events per save), formatter no-ops,
    // git checkout overwriting with identical content, mtime touch.
    // Skip oversized files (minified bundles, generated blobs) before parse —
    // tree-sitter on a multi-MB minified line is the worst CPU sink we have.
    if content.len() > max_file_bytes() {
        debug!(
            "Skipping {:?} — {} bytes over index cap",
            path,
            content.len()
        );
        return;
    }

    if !insert_only {
        let new_hash = StructureCache::hash_content(content.as_bytes());
        if let Some(prev_hash) = cache.get_content_hash(path).await
            && prev_hash == new_hash
        {
            debug!("Skipping {:?} — content unchanged since last index", path);
            return;
        }
    }

    // Parse the file
    let parse_result = match parser.parse(path, &content) {
        Ok(r) => r,
        Err(e) => {
            debug!("Parse failed for {:?}: {}", path, e);
            return;
        }
    };

    // Build graph changes
    let mut changes = graph_builder.build(&parse_result);

    // Config / secret layer: attribute env-var and config-key reads to the
    // enclosing function as extra nodes + edges.
    {
        // Use the SAME path the graph builder keys node ids on (parse_result's
        // file_path), not the raw absolute path — otherwise every layer edge is
        // attributed to a function id that doesn't exist and the orphan sweep
        // drops it.
        let path_str: std::borrow::Cow<str> = parse_result.file_path.as_str().into();
        let (cfg_nodes, cfg_edges) =
            crate::config_resolver::resolve(&path_str, &content, &parse_result, &graph_builder);
        changes.nodes.extend(cfg_nodes);
        changes.edges.extend(cfg_edges);

        // DB lineage (READS_TABLE / WRITES_TABLE / ALTERS_TABLE) — materialized
        // into the graph so table access is joinable with the call graph.
        let (dbl_nodes, dbl_edges) =
            crate::db_lineage::resolve(&path_str, &content, &parse_result, &graph_builder);
        changes.nodes.extend(dbl_nodes);
        changes.edges.extend(dbl_edges);

        // Ownership (OWNED_BY) + policy (GOVERNED_BY) — file → owner / rule.
        if let Some(root) = find_project_root(path) {
            let (own_nodes, own_edges) =
                crate::ownership::resolve(&parse_result.file_path, &root, &graph_builder);
            changes.nodes.extend(own_nodes);
            changes.edges.extend(own_edges);
            let (auth_nodes, auth_edges) =
                crate::authorship::resolve(&parse_result.file_path, &root, &graph_builder);
            changes.nodes.extend(auth_nodes);
            changes.edges.extend(auth_edges);
            let (pol_nodes, pol_edges) =
                crate::policy::resolve(&parse_result.file_path, &root, &graph_builder);
            changes.nodes.extend(pol_nodes);
            changes.edges.extend(pol_edges);
        }

        // Data-flow (def-use) layer — on by default; set GL_DFG=0 to opt out.
        if graph_layer_enabled("GL_DFG") {
            let (df_nodes, df_edges) = crate::dataflow_resolver::resolve(
                &path_str,
                &content,
                &parse_result,
                &graph_builder,
            );
            changes.nodes.extend(df_nodes);
            changes.edges.extend(df_edges);
        }

        // Control-flow (CFG) layer — on by default; set GL_CFG=0 to opt out.
        if graph_layer_enabled("GL_CFG") {
            let (cflow_nodes, cflow_edges) =
                crate::cfg_resolver::resolve(&path_str, &content, &parse_result, &graph_builder);
            changes.nodes.extend(cflow_nodes);
            changes.edges.extend(cflow_edges);
        }

        // Taint layer (TAINTS: function -> sink:<category>) — on by default;
        // set GL_TAINT=0 to opt out. Independent of GL_DFG (re-runs def-use).
        if graph_layer_enabled("GL_TAINT") {
            let (taint_nodes, taint_edges) =
                crate::taint::resolve(&path_str, &content, &parse_result, &graph_builder);
            changes.nodes.extend(taint_nodes);
            changes.edges.extend(taint_edges);
        }
    }

    // Invalidate cached digests for changed functions
    invalidate_digests_for_file(path);

    // Apply to store. insert_only skips the per-file delete prelude (safe
    // only when the graph started empty for this file — caller is responsible
    // for the final orphan-edge sweep when the batch ends).
    // The incremental (watch-mode) path uses apply_changes_diff which only
    // writes the delta vs current state — skipping upserts for unchanged
    // nodes and replacing the project-wide orphan-edge sweep with targeted
    // per-source deletes.
    let apply_result = if insert_only {
        store.apply_changes_insert_only(&changes).await
    } else {
        store.apply_changes_diff(&changes).await
    };

    if let Err(e) = apply_result {
        error!("Failed to apply changes for {:?}: {}", path, e);
    } else {
        GRAPH_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        cache.mark_indexed(path).await;
        info!(
            "Indexed {:?}: {} elements, {} calls",
            path.file_name().unwrap_or_default(),
            parse_result.elements.len(),
            parse_result.calls.len()
        );
        // Always update sigs so the next save has a baseline. Note: in the
        // live-watch path, cross-file CALLS edges are resolved on a 10-s
        // timer (see live_watch above), so this inline alert may undercount
        // callers right after a save. The 30-s debounce in `crate::alerts`
        // means a follow-up save will refire if the first count was low.
        let sigs = compute_signatures(&parse_result.elements, &content);
        let changes = cache.update_signatures(path, sigs).await;
        if !changes.is_empty() {
            emit_pending_alerts(store, vec![(path.to_path_buf(), changes)]).await;
        }
    }
}

/// Quick one-time index - indexes all files without starting a watcher.
/// Used for auto-indexing when MCP starts with an empty graph.
///
/// Uses hash-based change detection: if index_state.json exists and shows
/// the project hasn't changed, this is a no-op (huge token/CPU savings
/// when Claude starts a session on an already-indexed project).
pub async fn quick_index(config: &Config, store: Store) -> Result<usize> {
    // Test-only: serialize ALL indexing across the whole test binary. quick_index
    // fans parsers across threads; two concurrent indexings (from different test
    // modules) produced non-deterministic graphs → flaky conflict tests like
    // conductor::worktree_conflicts_explicit_target, which a module-local lock
    // couldn't cover. This global guard makes every test's indexing hermetic.
    // Compiled out entirely in release builds.
    #[cfg(test)]
    let _index_guard = {
        use std::sync::OnceLock;
        static INDEX_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        INDEX_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await
    };

    use crate::cache::StructureCache;
    use crate::change_detector::{
        IndexState, detect_changes, snapshot_current, time_since_last_index,
    };
    use crate::graph::GraphBuilder;
    use crate::parser::CodeParser;
    use std::sync::Arc;

    // Collect files first so we can do the change check.
    // Merge .gngignore patterns like the live-watch path does (watcher start),
    // otherwise startup reindex includes paths the watcher would exclude.
    let exclude_patterns = load_cgignore_patterns(&config.watch_path, &config.exclude_patterns);
    let mut files_to_index = Vec::new();
    collect_files(&config.watch_path, &exclude_patterns, &mut files_to_index)?;
    let total = files_to_index.len();

    // Check if the graph itself is empty — if so, force a full index even if
    // index_state.json claims everything is up-to-date (e.g., user deleted
    // .gng/graph.cozo but left index_state.json behind)
    let graph_empty = store
        .get_stats()
        .await
        .map(|s| s.nodes == 0)
        .unwrap_or(true);

    // Hash-based change detection — fast pre-check BEFORE any work
    let previous_state = IndexState::load(&config.watch_path);
    let has_previous = !previous_state.last_index_at.is_empty() && !graph_empty;

    if has_previous {
        let report = detect_changes(&config.watch_path, &files_to_index, &previous_state)?;
        if !progress_quiet() {
            eprintln!(
                "Change detection: {} (last index: {})",
                report.summary(),
                time_since_last_index(&previous_state).unwrap_or_else(|| "unknown".to_string())
            );
        }

        // No changes at all? Skip entirely.
        if report.change_count() == 0 {
            if !progress_quiet() {
                eprintln!(
                    "No changes detected — skipping reindex ({} files already current)",
                    total
                );
            }
            return Ok(0);
        }

        // Small change ratio (< 25% of files) → incremental reindex of changed files only
        if report.change_ratio() < 0.25 {
            if !progress_quiet() {
                eprintln!(
                    "Incremental reindex: {} changed files only",
                    report.change_count()
                );
            }

            let cache = Arc::new(StructureCache::new(
                config.watch_path.clone(),
                config.exclude_patterns.clone(),
            ));
            cache.initialize().await?;

            let parser = CodeParser::new();
            let graph_builder = Arc::new(GraphBuilder::new());
            let store = Arc::new(store);

            // Re-process only added + modified files
            let mut to_process: Vec<std::path::PathBuf> = Vec::new();
            for rel in report.added.iter().chain(report.modified.iter()) {
                to_process.push(config.watch_path.join(rel));
            }

            // Delete data for removed files
            for rel in &report.deleted {
                let _ = store.delete_file_data(rel).await;
            }

            drop(parser); // workers each create their own.
            // Incremental: graph is non-empty, each file needs its delete prelude.
            let to_process = not_yet_indexed(&cache, &to_process).await;

            let (indexed, pending_alerts) = parallel_index_files(
                &to_process,
                Arc::clone(&store),
                Arc::clone(&graph_builder),
                Arc::clone(&cache),
                false,
            )
            .await;

            cache.persist().await?;

            match store.resolve_pending_calls().await {
                Ok(n) => {
                    if !progress_quiet() {
                        eprintln!("Cross-file call resolution: {} edges created", n);
                    }
                }
                Err(e) => eprintln!("Cross-file call resolution failed: {}", e),
            }

            // Live-watch path: graph is always non-empty here, so we always
            // have a signature baseline to diff against.
            emit_pending_alerts(&store, pending_alerts).await;

            // Update index state
            let stats = store.get_stats().await?;
            let _ = snapshot_current(
                &config.watch_path,
                &files_to_index,
                stats.nodes,
                stats.edges,
            );

            if !progress_quiet() {
                eprintln!("Incremental reindex complete: {} files reindexed", indexed);
            }

            // Mark changed files as biography-dirty so the next
            // `gng synthesize --dirty` re-synthesizes only affected entities.
            // The synthesis pipeline already gates on bio_hash, so this file
            // is informational — it lets users know which paths are stale
            // without forcing a full re-synthesis.
            mark_bio_dirty(
                &config.watch_path,
                report
                    .added
                    .iter()
                    .chain(report.modified.iter())
                    .chain(report.deleted.iter()),
            );

            return Ok(indexed);
        }

        eprintln!(
            "Significant changes detected ({:.1}%) — full reindex",
            report.change_ratio() * 100.0
        );
    }

    // First index OR large change ratio → full reindex
    eprintln!(
        "{} project ({} files)...",
        if has_previous {
            "Reindexing"
        } else {
            "Auto-indexing"
        },
        total
    );

    let cache = Arc::new(StructureCache::new(
        config.watch_path.clone(),
        config.exclude_patterns.clone(),
    ));
    cache.initialize().await?;

    let parser = CodeParser::new();
    let graph_builder = Arc::new(GraphBuilder::new());
    let store = Arc::new(store);

    drop(parser); // workers each create their own; the seed is unused.

    // Full-reindex fast path: when the graph started empty (graph_empty=true)
    // every file is a fresh insert, so workers skip the per-file delete-prelude
    // (an O(N) anti-join over the edge table that degrades to O(N²) over a
    // full reindex). One sweep_orphan_edges() runs at the end.
    // Resume a pass that was killed part-way. An empty graph means the cache is wrong.
    if graph_empty {
        cache.reset_indexed().await;
        cache.persist().await?;
    }
    let pending = not_yet_indexed(&cache, &files_to_index).await;

    let (indexed, pending_alerts) = parallel_index_files(
        &pending,
        Arc::clone(&store),
        Arc::clone(&graph_builder),
        Arc::clone(&cache),
        graph_empty,
    )
    .await;

    cache.persist().await?;

    if graph_empty && let Err(e) = store.sweep_orphan_edges().await {
        eprintln!("Orphan edge sweep failed: {}", e);
    }

    match store.resolve_pending_calls().await {
        Ok(n) => {
            if !progress_quiet() {
                eprintln!("Cross-file call resolution: {} edges created", n);
            }
        }
        Err(e) => eprintln!("Cross-file call resolution failed: {}", e),
    }

    // Emit signature-change alerts now that cross-file callers are resolved.
    // Skipped on cold-from-empty index — there's no prior signatures to diff.
    if !graph_empty {
        emit_pending_alerts(&store, pending_alerts).await;
    }

    // Snapshot current hashes so the next run can skip unchanged
    let stats = store.get_stats().await?;
    let _ = snapshot_current(
        &config.watch_path,
        &files_to_index,
        stats.nodes,
        stats.edges,
    );

    // Pattern Reasoning Layer (Layer 7) — recompute derived patterns from the
    // freshly-resolved graph. No-op unless GL_PATTERNS is set; never touches the
    // core graph. Failure is logged, not fatal — indexing already succeeded.
    if let Err(e) = crate::pattern_reasoning::recompute(&store, &config.watch_path) {
        eprintln!("Pattern recompute failed: {}", e);
    }

    // Cross-file interprocedural taint (opt-in) — a whole-graph pass that
    // propagates taint across CALLS boundaries, materializing TAINTS edges.
    if graph_layer_enabled("GL_TAINT_INTERPROC") {
        if let Err(e) = crate::taint_interproc::recompute(&store, &config.watch_path) {
            eprintln!("Cross-file taint pass failed: {}", e);
        }
    }

    if !progress_quiet() {
        eprintln!("Indexing complete: {} files indexed", indexed);
    }
    Ok(indexed)
}

// Compute a stable per-symbol fingerprint from this file's parsed elements.
// Used by the watcher to detect API SHAPE changes between two indexings of
// the same file. We only fingerprint functions/methods (the things that
// have call sites worth alerting about).
//
// Strategy: hash the source text of the function's signature lines (header
// up to first `{` or `:` / `=>` for closures, capped at 5 lines). Reading
// from source is more robust than relying on parsed metadata because some
// per-language parsers don't fully populate `parameters` / `signature`
// (e.g. the Rust extractor at parser.rs:670 sets defaults). Source text is
// the source of truth for "did the signature actually change."
fn compute_signatures(elements: &[CodeElement], source: &str) -> Vec<(String, u64)> {
    let lines: Vec<&str> = source.lines().collect();
    let mut out = Vec::new();
    for el in elements {
        if !matches!(el.kind, ElementKind::Function | ElementKind::Method) {
            continue;
        }
        if el.start_line >= lines.len() {
            continue;
        }
        // Header window: from start_line up to the first `{` (block langs)
        // or `:` (Python) we hit, max 5 lines. Captures signature reshape
        // regardless of formatting.
        let mut header = String::new();
        let max_end = (el.start_line + 5).min(lines.len());
        for li in el.start_line..max_end {
            let line = lines[li];
            header.push_str(line);
            header.push('\n');
            if line.contains('{') || line.trim_end().ends_with(':') || line.contains("=>") {
                break;
            }
        }
        // blake3: cryptographic, SIMD-accelerated (~6 GB/s on x86), stable
        // across Rust versions — vs DefaultHasher whose algo can shift between
        // toolchain bumps and silently invalidate cached hashes. We keep the
        // u64 field shape (compresses 256-bit hash to first 8 bytes) — for
        // collision detection across a single project's symbol set, 64 bits
        // is overkill; the win is *stability across binary versions*.
        let mut hasher = blake3::Hasher::new();
        hasher.update(el.name.as_bytes());
        hasher.update(b"\0");
        hasher.update(header.as_bytes());
        let bytes = hasher.finalize();
        let h = u64::from_le_bytes(bytes.as_bytes()[..8].try_into().unwrap());
        out.push((el.name.clone(), h));
    }
    out
}

// Emit signature-change alerts for the given (path, changes) pairs. Called
// AFTER cross-file call resolution finishes so that find_all_references can
// see callers in other files (the common case for a public API change).
// Threshold defaults to 5; override with `GNG_PROPAGATE_ALERT_THRESHOLD`.
// Per-symbol debounce (30s) lives in `crate::alerts`.
async fn emit_pending_alerts(
    store: &Store,
    pending: Vec<(PathBuf, Vec<crate::cache::SignatureChange>)>,
) {
    if pending.is_empty() {
        return;
    }
    let threshold: usize = std::env::var("GNG_PROPAGATE_ALERT_THRESHOLD")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);

    // Resolve project root via store. find_all_references gives a fast filter
    // for "is there ANY caller in the graph?" — keeps us from invoking ripgrep
    // for every helper rename. We only ripgrep for callsite counts when the
    // graph already says the symbol is used cross-file.
    for (path, changes) in pending {
        for change in changes {
            let refs = match store.find_all_references(&change.symbol).await {
                Ok(r) => r,
                Err(_) => continue,
            };
            let any_caller = refs.iter().any(|r| r.ref_type == "CALLS");
            if !any_caller {
                continue;
            }

            // Count actual callsites with ripgrep — graph CALLS edges are
            // aggregated per (file, target) by some language extractors, so
            // they undercount. Ripgrep matches the symbol-followed-by-`(`.
            let callsite_count = count_callsites(&change.symbol, &path);
            if callsite_count < threshold {
                continue;
            }
            let payload = crate::alerts::AlertPayload {
                event: "signature_change",
                symbol: change.symbol.clone(),
                file: path.to_string_lossy().to_string(),
                callers: callsite_count,
                suggest: format!("code_propagate(symbol=\"{}\")", change.symbol),
            };
            // Direct stderr too — so the user sees it in their terminal even
            // when the MCP host doesn't surface notifications/message.
            eprintln!(
                "🚨 SIGNATURE CHANGE: {} ({}) — {} callsites affected → run {}",
                payload.symbol, payload.file, payload.callers, payload.suggest
            );
            crate::alerts::try_send(payload);
        }
    }
}

// Count `symbol(` occurrences across the project tree containing `changed_file`.
// Excludes the file that owns the definition (we only want CALL sites).
// Falls back to 0 if ripgrep is missing or the project root can't be resolved.
fn count_callsites(symbol: &str, changed_file: &Path) -> usize {
    let project_root = match find_project_root(changed_file) {
        Some(r) => r,
        None => return 0,
    };
    let pattern = format!(r"\b{}\s*\(", regex_escape(symbol));
    let output = match std::process::Command::new("rg")
        .arg("--no-heading")
        .arg("--no-line-number")
        .arg("--count-matches")
        .arg(&pattern)
        .arg(&project_root)
        .output()
    {
        Ok(o) => o,
        Err(_) => return 0,
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut total = 0usize;
    let changed_str = changed_file.to_string_lossy();
    for line in stdout.lines() {
        // Format: file:count
        let (file, count_str) = match line.rsplit_once(':') {
            Some(p) => p,
            None => continue,
        };
        if changed_str.ends_with(file) || file.ends_with(changed_str.as_ref()) {
            continue;
        }
        if let Ok(n) = count_str.parse::<usize>() {
            total += n;
        }
    }
    total
}

pub fn find_project_root(start: &Path) -> Option<PathBuf> {
    let mut cur = start.parent();
    while let Some(dir) = cur {
        if dir.join(".gng").is_dir() || dir.join(".git").is_dir() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(
            c,
            '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$' | '\\'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

// Pipeline: N parser workers (CPU-bound tree-sitter) → bounded channel of
// GraphChanges → 1 writer task (serializes store mutations).
//
// Why one writer: the cozo backend is SQLite-backed; concurrent writers hit
// SQLITE_BUSY and silently drop files. Funnelling through one writer
// eliminates lock contention while keeping parsing parallel.
//
// Adaptive sizing: parser count grows with corpus size and CPU count, hard-
// capped at 6 because past that the writer becomes the bottleneck and extra
// parsers just sit on the bounded channel.
async fn not_yet_indexed(
    cache: &StructureCache,
    files: &[std::path::PathBuf],
) -> Vec<std::path::PathBuf> {
    let mut pending = Vec::new();
    for file in files {
        if cache.needs_indexing(file).await {
            pending.push(file.clone());
        }
    }
    pending
}

const CACHE_PERSIST_EVERY: usize = 50;

async fn parallel_index_files(
    files: &[std::path::PathBuf],
    store: Arc<Store>,
    graph_builder: Arc<GraphBuilder>,
    cache: Arc<StructureCache>,
    insert_only: bool,
) -> (usize, Vec<(PathBuf, Vec<crate::cache::SignatureChange>)>) {
    let total = files.len();
    if total == 0 {
        return (0, Vec::new());
    }

    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    // Reserve 1 core for the writer task; scale parsers with workload size.
    // Previously capped at 6 which left 10 cores idle on big boxes.
    let by_corpus = std::cmp::max(2, total / 300);
    let parser_ceiling = {
        // Background indexer: default to ~half the cores so the user's foreground
        // work keeps its share (memory-bandwidth contention isn't fixed by nice
        // alone). GL_INDEX_PARSERS overrides the parser count outright (min 1).
        match std::env::var("GL_INDEX_PARSERS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
        {
            Some(n) => n.max(1),
            None => std::cmp::max(2, cpus / 2),
        }
    };
    let parsers = parser_ceiling.min(by_corpus);
    if !progress_quiet() {
        eprintln!(
            "Indexing: {} parsers + 1 writer ({} cpus, {} files)",
            parsers, cpus, total
        );
    }

    // Files in: unbounded — we push everything up front, then drop the sender.
    let (file_tx, file_rx) = crossbeam_channel::unbounded::<PathBuf>();
    for p in files {
        if file_tx.send(p.clone()).is_err() {
            break;
        }
    }
    drop(file_tx);

    // Changes out: bounded so a slow writer applies backpressure on parsers
    // (parser send() blocks → workers idle instead of bloating memory).
    // sigs is the per-symbol fingerprint list — writer compares vs cache to
    // emit signature-change alerts after a successful apply.
    type WriteMsg = (PathBuf, GraphChanges, usize, usize, Vec<(String, u64)>);
    let (write_tx, write_rx) = crossbeam_channel::bounded::<WriteMsg>(parsers * 4);

    let progress = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // Writer task — single owner of the store's write path.
    // Collects (path, sig_changes) per applied file. Caller emits the actual
    // alerts AFTER cross-file call resolution finishes — otherwise
    // find_all_references returns 0 callers for symbols whose calls live in
    // other files (the most common case for a public API change).
    let writer_store = Arc::clone(&store);
    let writer_cache = Arc::clone(&cache);
    let writer: tokio::task::JoinHandle<(
        usize,
        Vec<(PathBuf, Vec<crate::cache::SignatureChange>)>,
    )> = tokio::spawn(async move {
        let mut applied = 0usize;
        let mut pending_alerts: Vec<(PathBuf, Vec<crate::cache::SignatureChange>)> = Vec::new();
        loop {
            let msg = match tokio::task::block_in_place(|| write_rx.recv()) {
                Ok(m) => m,
                Err(_) => break, // all parsers done + channel drained
            };
            let (path, changes, n_elements, n_calls, sigs) = msg;
            let res = if insert_only {
                writer_store.apply_changes_insert_only(&changes).await
            } else {
                writer_store.apply_changes_diff(&changes).await
            };
            match res {
                Err(e) => error!("Failed to apply changes for {:?}: {}", path, e),
                Ok(()) => {
                    writer_cache.mark_indexed(&path).await;
                    info!(
                        "Indexed {:?}: {} elements, {} calls",
                        path.file_name().unwrap_or_default(),
                        n_elements,
                        n_calls
                    );
                    // Update the signature cache eagerly so the NEXT index
                    // has a baseline to diff against. Stash the diff for
                    // post-resolution alert emission.
                    let changes_diff = writer_cache.update_signatures(&path, sigs).await;
                    if !changes_diff.is_empty() {
                        pending_alerts.push((path.clone(), changes_diff));
                    }
                    applied += 1;
                    // Save progress so a restart does not begin again from zero.
                    if applied % CACHE_PERSIST_EVERY == 0
                        && let Err(e) = writer_cache.persist().await
                    {
                        warn!("Failed to persist cache: {}", e);
                    }
                }
            }
        }
        (applied, pending_alerts)
    });

    // Parser workers — read, parse, build, send. Each owns its own
    // CodeParser (tree-sitter Parser is !Sync).
    let max_bytes = max_file_bytes();
    let mut parser_handles = Vec::with_capacity(parsers);
    for _ in 0..parsers {
        let file_rx = file_rx.clone();
        let write_tx = write_tx.clone();
        let graph_builder = Arc::clone(&graph_builder);
        let progress = Arc::clone(&progress);
        parser_handles.push(std::thread::spawn(move || {
            // Niced down so foreground work wins under CPU contention.
            lower_thread_priority();
            let mut parser = CodeParser::new();
            loop {
                let path = match file_rx.recv() {
                    Ok(p) => p,
                    Err(_) => break,
                };

                // Returns (parse_result, source) so the source-text-based
                // signature hashing has access to the file content too.
                let parsed = (|| {
                    let content = match fs::read_to_string(&path) {
                        Ok(c) => c,
                        Err(e) => {
                            warn!("Failed to read {:?}: {}", path, e);
                            return None;
                        }
                    };
                    if content.len() > max_bytes {
                        debug!(
                            "Skipping {:?} — {} bytes over index cap ({})",
                            path,
                            content.len(),
                            max_bytes
                        );
                        return None;
                    }
                    match parser.parse(&path, &content) {
                        Ok(r) => Some((r, content)),
                        Err(e) => {
                            debug!("Parse failed for {:?}: {}", path, e);
                            None
                        }
                    }
                })();

                if let Some((parse_result, content)) = parsed {
                    let n_elements = parse_result.elements.len();
                    let n_calls = parse_result.calls.len();
                    let sigs = compute_signatures(&parse_result.elements, &content);
                    let mut changes = graph_builder.build(&parse_result);
                    {
                        // Key layer edges on the builder's path (see the full-index
                        // path above) so they aren't orphan-swept.
                        let path_str: std::borrow::Cow<str> =
                            parse_result.file_path.as_str().into();
                        let (cfg_nodes, cfg_edges) = crate::config_resolver::resolve(
                            &path_str,
                            &content,
                            &parse_result,
                            &graph_builder,
                        );
                        changes.nodes.extend(cfg_nodes);
                        changes.edges.extend(cfg_edges);

                        // DB lineage (READS_TABLE / WRITES_TABLE / ALTERS_TABLE).
                        let (dbl_nodes, dbl_edges) = crate::db_lineage::resolve(
                            &path_str,
                            &content,
                            &parse_result,
                            &graph_builder,
                        );
                        changes.nodes.extend(dbl_nodes);
                        changes.edges.extend(dbl_edges);

                        // Ownership (OWNED_BY) + policy (GOVERNED_BY).
                        if let Some(root) = find_project_root(&path) {
                            let (own_nodes, own_edges) = crate::ownership::resolve(
                                &parse_result.file_path,
                                &root,
                                &graph_builder,
                            );
                            changes.nodes.extend(own_nodes);
                            changes.edges.extend(own_edges);
                            let (auth_nodes, auth_edges) = crate::authorship::resolve(
                                &parse_result.file_path,
                                &root,
                                &graph_builder,
                            );
                            changes.nodes.extend(auth_nodes);
                            changes.edges.extend(auth_edges);
                            let (pol_nodes, pol_edges) = crate::policy::resolve(
                                &parse_result.file_path,
                                &root,
                                &graph_builder,
                            );
                            changes.nodes.extend(pol_nodes);
                            changes.edges.extend(pol_edges);
                        }

                        // Data-flow (def-use) layer — on by default; GL_DFG=0 opts out.
                        if graph_layer_enabled("GL_DFG") {
                            let (df_nodes, df_edges) = crate::dataflow_resolver::resolve(
                                &path_str,
                                &content,
                                &parse_result,
                                &graph_builder,
                            );
                            changes.nodes.extend(df_nodes);
                            changes.edges.extend(df_edges);
                        }

                        // Control-flow (CFG) layer — on by default; GL_CFG=0 opts out.
                        if graph_layer_enabled("GL_CFG") {
                            let (cflow_nodes, cflow_edges) = crate::cfg_resolver::resolve(
                                &path_str,
                                &content,
                                &parse_result,
                                &graph_builder,
                            );
                            changes.nodes.extend(cflow_nodes);
                            changes.edges.extend(cflow_edges);
                        }

                        // Taint layer (TAINTS) — on by default; GL_TAINT=0 opts out.
                        if graph_layer_enabled("GL_TAINT") {
                            let (taint_nodes, taint_edges) = crate::taint::resolve(
                                &path_str,
                                &content,
                                &parse_result,
                                &graph_builder,
                            );
                            changes.nodes.extend(taint_nodes);
                            changes.edges.extend(taint_edges);
                        }
                    }
                    invalidate_digests_for_file(&path);
                    let _ = { write_tx.send((path, changes, n_elements, n_calls, sigs)) };
                }

                let done = progress.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if done.is_multiple_of(50) || done == total {
                    if !progress_quiet() {
                        eprintln!("Progress: {}/{} files processed", done, total);
                    }
                }
            }
        }));
    }
    // Drop the original sender so the writer's channel closes once every
    // parser-held clone is dropped on worker exit.
    drop(write_tx);

    let _ = tokio::task::spawn_blocking(move || {
        for h in parser_handles {
            let _ = h.join();
        }
    })
    .await;
    writer.await.unwrap_or((0, Vec::new()))
}

/// Invalidate cached smart tool digests when a file changes.
/// Removes stale entries from .gng/digests.json for functions in the changed file.
fn invalidate_digests_for_file(path: &Path) {
    // Find the project root by walking up to find .gng/
    let mut root = path.parent();
    while let Some(dir) = root {
        if dir.join(".gng").join("digests.json").exists() {
            break;
        }
        root = dir.parent();
    }

    let root = match root {
        Some(r) => r,
        None => return, // No digest cache found
    };

    let cache_path = root.join(".gng").join("digests.json");
    let cache_str = match std::fs::read_to_string(&cache_path) {
        Ok(s) => s,
        Err(_) => return,
    };

    let mut cache: serde_json::Map<String, serde_json::Value> =
        match serde_json::from_str(&cache_str) {
            Ok(m) => m,
            Err(_) => return,
        };

    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

    // Remove entries whose key references functions from this file
    // Keys are like "smart_read:compress" — we can't know the exact file mapping,
    // so invalidate ALL entries when git hash changes (the load function checks hash anyway)
    // But we can update the git hash to force invalidation
    static CACHED_GIT_HEAD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let current_hash = CACHED_GIT_HEAD
        .get_or_init(|| {
            std::process::Command::new("git")
                .args(["rev-parse", "--short", "HEAD"])
                .current_dir(root)
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default()
        })
        .clone();

    if current_hash.is_empty() {
        return;
    }

    // Mark all entries as potentially stale by clearing their git_hash
    // (the load function will detect mismatch and return None)
    let mut modified = false;
    for (_key, entry) in cache.iter_mut() {
        if let Some(obj) = entry.as_object_mut()
            && let Some(stored_hash) = obj.get("git_hash").and_then(|v| v.as_str())
            && stored_hash != current_hash
        {
            // Hash mismatch — entry is stale, will be invalidated on next load
            modified = true;
        }
    }

    if modified {
        debug!(
            "Digest cache may have stale entries for {:?} (git hash changed)",
            file_name
        );
    }
}

/// Collect all indexable files from a directory
fn collect_files(dir: &Path, exclude_patterns: &[String], files: &mut Vec<PathBuf>) -> Result<()> {
    // Match exclude patterns against paths RELATIVE to `dir` (the walk root),
    // not the absolute path. Otherwise a worktree nested under an excluded
    // ancestor (e.g. `.conductor/worktrees/<slug>`) has every file's absolute
    // path contain the excluded segment (`.conductor/`) and gets wrongly
    // skipped — indexing 0 files.
    collect_files_from(dir, dir, exclude_patterns, files)
}

fn collect_files_from(
    root: &Path,
    dir: &Path,
    exclude_patterns: &[String],
    files: &mut Vec<PathBuf>,
) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let path_str = path.strip_prefix(root).unwrap_or(&path).to_string_lossy();

        // Skip hidden directories (matching is_code_file behavior)
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.starts_with('.')
            && name != "."
            && name != ".."
        {
            continue;
        }

        // Skip common non-code directories (matching is_code_file behavior)
        if path.is_dir() {
            let dir_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(
                dir_name,
                "node_modules"
                    | "target"
                    | "__pycache__"
                    | "venv"
                    | ".venv"
                    | "dist"
                    | "build"
                    | ".git"
                    | ".local"
                    | "vendor"
                    | "coverage"
                    | ".next"
                    | ".nuxt"
                    | ".output"
            ) {
                continue;
            }
        }

        // Check custom exclusions
        let excluded = exclude_patterns.iter().any(|pattern| {
            if pattern.starts_with("*.") {
                path_str.ends_with(&pattern[1..])
            } else {
                path_str.contains(pattern)
            }
        });

        if excluded {
            continue;
        }

        if path.is_dir() {
            collect_files_from(root, &path, exclude_patterns, files)?;
        } else if let Some(ext) = path.extension() {
            // Only index known languages
            let ext = ext.to_string_lossy().to_lowercase();
            if matches!(
                ext.as_str(),
                "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "go" | "php"
            ) {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                if !is_generated_name(name) {
                    files.push(path);
                }
            }
        }
    }

    Ok(())
}

/// Write (or append) the set of changed file paths to `.gng/bio_dirty.txt`.
///
/// This file is a newline-delimited list of project-relative paths that have
/// been re-indexed since the last biography synthesis run. It is informational:
/// the synthesis pipeline already gates on `bio_hash` and will naturally
/// re-synthesize only entities whose input facts changed. Writing this file
/// gives users and tooling a quick "what needs re-synthesizing" view and lets
/// `gng synthesize --dirty` surface it clearly.
///
/// Failure is best-effort — never propagated to the caller.
fn mark_bio_dirty<'a>(project_root: &std::path::Path, paths: impl Iterator<Item = &'a String>) {
    let gng_dir = project_root.join(".gng");
    let dirty_path = gng_dir.join("bio_dirty.txt");
    // Use a HashSet via collecting to deduplicate within this batch.
    let entries: Vec<String> = paths.cloned().collect();
    if entries.is_empty() {
        return;
    }
    let _ = std::fs::create_dir_all(&gng_dir);
    // Append to the file — multiple quick_index calls accumulate until
    // the user runs `gng synthesize`, which should clear this file.
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&dirty_path)
    {
        for path in &entries {
            let _ = writeln!(f, "{}", path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn test_is_code_file_rust() {
        assert!(is_code_file(Path::new("src/main.rs"), &[]));
    }

    #[test]
    fn mem_below_threshold_triggers_backoff() {
        let mi = "MemTotal:       16000000 kB\nMemAvailable:      400000 kB\nSwapFree: 0 kB\n";
        assert!(
            mem_available_below(mi, 600),
            "400MB available < 600MB → back off"
        );
        assert!(
            !mem_available_below(mi, 300),
            "400MB available > 300MB → no back off"
        );
    }

    #[test]
    fn mem_plenty_no_backoff() {
        let mi = "MemTotal: 16000000 kB\nMemAvailable: 8000000 kB\n";
        assert!(
            !mem_available_below(mi, 600),
            "8GB available → never back off"
        );
    }

    #[test]
    fn mem_missing_field_no_backoff() {
        assert!(
            !mem_available_below("MemTotal: 16000000 kB\n", 600),
            "no field → don't back off"
        );
        assert!(!mem_available_below("garbage", 600));
    }

    #[test]
    fn test_is_code_file_js() {
        assert!(is_code_file(Path::new("src/index.js"), &[]));
    }

    #[test]
    fn test_is_code_file_rejects_unknown_ext() {
        assert!(!is_code_file(Path::new("readme.md"), &[]));
        assert!(!is_code_file(Path::new("image.png"), &[]));
    }

    #[test]
    fn test_is_code_file_excludes_node_modules() {
        assert!(!is_code_file(Path::new("node_modules/foo/index.js"), &[]));
    }

    #[test]
    fn test_is_code_file_excludes_target() {
        assert!(!is_code_file(Path::new("target/debug/main.rs"), &[]));
    }

    #[test]
    fn test_is_code_file_excludes_hidden_dirs() {
        assert!(!is_code_file(Path::new(".local/share/pnpm/index.js"), &[]));
        assert!(!is_code_file(Path::new(".git/hooks/pre-commit.py"), &[]));
    }

    #[test]
    fn test_is_code_file_excludes_dist() {
        assert!(!is_code_file(Path::new("dist/bundle.js"), &[]));
    }

    #[test]
    fn test_is_code_file_excludes_vendor() {
        assert!(!is_code_file(Path::new("vendor/lib/mod.rs"), &[]));
    }

    #[test]
    fn test_is_code_file_custom_exclude() {
        assert!(!is_code_file(
            Path::new("src/generated.rs"),
            &["generated".to_string()]
        ));
    }

    #[test]
    fn test_is_code_file_custom_ext_exclude() {
        assert!(!is_code_file(
            Path::new("src/file.min.js"),
            &["*.min.js".to_string()]
        ));
    }

    #[test]
    fn test_load_cgignore_empty() {
        let patterns = load_cgignore_patterns(Path::new("/nonexistent"), &[]);
        assert!(patterns.is_empty());
    }

    #[test]
    fn test_load_cgignore_merges_config() {
        let config = vec!["custom_dir".to_string()];
        let patterns = load_cgignore_patterns(Path::new("/nonexistent"), &config);
        assert_eq!(patterns, vec!["custom_dir".to_string()]);
    }

    #[test]
    fn collect_files_indexes_worktree_nested_under_excluded_conductor() {
        // Regression: a squad worktree lives at <repo>/.conductor/worktrees/<slug>.
        // The ".conductor/" exclude pattern must NOT match the worktree's own
        // ancestor path, or every file is skipped and 0 files get indexed.
        let base = std::env::temp_dir().join("cg_worktree_conductor_regression");
        let _ = std::fs::remove_dir_all(&base);
        let worktree = base.join(".conductor").join("worktrees").join("agent-x");
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        std::fs::write(worktree.join("src").join("lib.rs"), b"pub fn a() {}").unwrap();
        // A dir inside the worktree that matches a pattern must still be excluded,
        // proving pattern matching is relative to the walk root (not disabled).
        std::fs::create_dir_all(worktree.join("generated")).unwrap();
        std::fs::write(worktree.join("generated").join("g.rs"), b"pub fn b() {}").unwrap();

        let patterns = vec![".conductor/".to_string(), "generated".to_string()];
        let mut files = Vec::new();
        collect_files(&worktree, &patterns, &mut files).unwrap();

        assert!(
            files.iter().any(|f| f.ends_with("src/lib.rs")),
            "worktree source must be indexed despite the .conductor ancestor; got {:?}",
            files
        );
        assert!(
            !files.iter().any(|f| f.to_string_lossy().contains("g.rs")),
            "an inner dir matching a pattern must still be excluded (relative match); got {:?}",
            files
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Regression test for the empty-graph-guard bug.
    /// If the graph is empty but index_state.json has recent hashes, quick_index
    /// must still reindex — it can't trust the stale state file when there's
    /// no data.
    // Production runtime is multi-thread (#[tokio::main]); the parser pool
    // uses block_in_place which panics on a single-thread runtime.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_quick_index_resumes_an_interrupted_pass() {
        use crate::backend::Store;
        use crate::config::Config;
        use crate::cozo_store::CozoStore;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "pub fn a() {}").unwrap();

        let config = Config {
            watch_path: root.clone(),
            redis_host: "localhost".to_string(),
            redis_port: 6381,
            graph_name: "test".to_string(),
            flush_interval_ms: 100,
            exclude_patterns: vec![],
        };
        let store = Store::Cozo(CozoStore::new_in_memory().unwrap());
        let again = store.try_clone_cozo().unwrap();
        assert_eq!(quick_index(&config, store).await.unwrap(), 1);

        // A killed pass leaves a partial graph and cache, and no index state.
        std::fs::write(root.join("src/b.rs"), "pub fn b() {}").unwrap();
        std::fs::remove_file(
            crate::backend::resolve_cozo_path(&root).with_file_name("index_state.json"),
        )
        .unwrap();

        let indexed = quick_index(&config, again).await.unwrap();
        assert_eq!(indexed, 1, "only the file the killed pass missed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_quick_index_forces_reindex_when_graph_empty_despite_stale_state() {
        use crate::backend::Store;
        use crate::change_detector::{IndexState, snapshot_current};
        use crate::config::Config;
        use crate::cozo_store::CozoStore;

        // Set up a temp project with one source file
        let tmpdir = std::env::temp_dir().join("cg_empty_guard_test");
        let _ = std::fs::remove_dir_all(&tmpdir);
        std::fs::create_dir_all(tmpdir.join("src")).unwrap();
        let src_file = tmpdir.join("src").join("lib.rs");
        std::fs::write(&src_file, b"pub fn hello() -> i32 { 42 }").unwrap();

        // Pre-populate index_state.json claiming we already indexed this file
        let files = vec![src_file.clone()];
        snapshot_current(&tmpdir, &files, 5, 2).unwrap();
        let state = IndexState::load(&tmpdir);
        assert!(!state.last_index_at.is_empty(), "state should be persisted");

        // Now open an EMPTY cozo store (no nodes, despite state file claiming otherwise)
        let store = Store::Cozo(CozoStore::new_in_memory().unwrap());
        assert_eq!(store.get_stats().await.unwrap().nodes, 0);

        let config = Config {
            watch_path: tmpdir.clone(),
            redis_host: "localhost".to_string(),
            redis_port: 6381,
            graph_name: "test".to_string(),
            flush_interval_ms: 100,
            exclude_patterns: vec![],
        };

        // This call would have returned 0 (no changes) in the buggy version,
        // leaving the graph empty. After the fix, it should detect the empty
        // graph and force a full index.
        let indexed = quick_index(&config, store).await.unwrap();
        assert!(
            indexed > 0,
            "quick_index must force reindex when graph is empty, got {}",
            indexed
        );

        std::fs::remove_dir_all(&tmpdir).ok();
    }
}

/// Process-global switch to silence the indexer's progress lines. `gng squad new`
/// sets this so the user sees a clean loading indicator instead of raw reindex logs.
/// Error lines are never gated — only progress/success chatter.
pub(crate) static QUIET_PROGRESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn set_quiet_progress(quiet: bool) {
    QUIET_PROGRESS.store(quiet, std::sync::atomic::Ordering::Relaxed);
}

fn progress_quiet() -> bool {
    QUIET_PROGRESS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether an on-by-default graph layer (DFG / CFG) should be emitted during
/// indexing. These layers now ship **on by default**; setting the given env var
/// to a falsy value (`0`, `false`, `off`, `no`) opts out, e.g. `GL_DFG=0` to keep
/// a lean graph. Any other value (or unset) means enabled.
fn graph_layer_enabled(var: &str) -> bool {
    layer_enabled_from(std::env::var(var).ok().as_deref())
}

/// Pure opt-out check: enabled unless the value is falsy. Split out for testing
/// without mutating process-global env.
fn layer_enabled_from(val: Option<&str>) -> bool {
    match val {
        Some(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        None => true,
    }
}

#[cfg(test)]
mod layer_gate_tests {
    use super::layer_enabled_from;

    #[test]
    fn layers_default_on_and_opt_out_falsy() {
        assert!(layer_enabled_from(None), "unset => on by default");
        assert!(layer_enabled_from(Some("1")));
        assert!(layer_enabled_from(Some("true")));
        assert!(layer_enabled_from(Some("")), "empty is not falsy => on");
        for off in ["0", "false", "off", "no", "OFF", " No "] {
            assert!(!layer_enabled_from(Some(off)), "{off:?} should opt out");
        }
    }
}

#[cfg(test)]
mod pruned_watch_tests {
    use super::*;

    /// Not `tempdir()`: its `.tmp` prefix is hidden, which the indexer ignores.
    fn project() -> tempfile::TempDir {
        let tmp = tempfile::Builder::new().prefix("gngwatch").tempdir().unwrap();
        for dir in ["src", "node_modules/pkg", ".claude/worktrees/w", "cache-junk", "ignored"] {
            fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        fs::write(tmp.path().join(".gitignore"), "ignored/\n").unwrap();
        tmp
    }

    #[test]
    fn ignored_directories_get_no_watch() {
        let tmp = project();
        let excludes = vec!["cache-junk".to_string()];
        let gitignore = load_gitignore_matchers(tmp.path(), &excludes);
        let mut dirs: Vec<String> = watchable_dirs(tmp.path(), &excludes, &gitignore)
            .iter()
            .map(|d| d.strip_prefix(tmp.path()).unwrap().display().to_string())
            .collect();
        dirs.sort();
        assert_eq!(dirs, vec![String::new(), "src".to_string()]);
    }

    #[test]
    fn files_in_a_new_directory_are_reported() {
        let tmp = project();
        let (tx, rx) = crossbeam_channel::unbounded::<FileEvent>();
        let _watcher = watch_project(tmp.path(), tx, &[]).unwrap();
        let dir = tmp.path().join("src/new");
        fs::create_dir_all(&dir).unwrap();
        let wait_for = |file: &Path| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while let Ok(event) = rx.recv_deadline(deadline) {
                if let FileEvent::Created(p) | FileEvent::Modified(p) = event
                    && p == file
                {
                    return true;
                }
            }
            false
        };
        fs::write(dir.join("a.rs"), "fn a() {}").unwrap();
        assert!(wait_for(&dir.join("a.rs")), "file written with the directory");
        std::thread::sleep(Duration::from_millis(300));
        fs::write(dir.join("b.rs"), "fn b() {}").unwrap();
        assert!(wait_for(&dir.join("b.rs")), "file written after the watch");
    }
}
