//! Usage reporter for the MCP server.
//!
//! Per-process, per-license aggregator that batches tool-call counts, total
//! response tokens emitted, and cloud-memory traffic, then ships a snapshot
//! to `https://api.ganglia.dev/usage/report` on three triggers:
//!   1. First flush fires after FIRST_FLUSH_SECS (60s) — captures short sessions
//!   2. Count-based flush every FLUSH_EVERY_CALLS tool calls (25) — no call left behind
//!   3. Periodic flush every DEFAULT_FLUSH_SECS (300s) — steady cadence
//!   4. Shutdown flush — whatever's left in the buffer
//!
//! Designed so the MCP request path never blocks: every `bump_*` call is a
//! lock-free atomic increment (or a short HashMap mutation under a Mutex
//! guarded only for the duration of one entry update). All HTTP work happens
//! in a detached `tokio::spawn` task.
//!
//! No license key cached → `McpServer::new` constructs `None` and nothing in
//! this module ever runs. We never read the license file from disk here; the
//! caller passes `license_key` and `device_fp` once at startup.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use tracing::{debug, warn};

use crate::backend::Store;

const REPORT_URL: &str = "https://api.ganglia.dev/usage/report";

/// First flush fires after this many seconds — catches short sessions that
/// exit before the 5-minute periodic tick.
const FIRST_FLUSH_SECS: u64 = 60;

/// Default periodic flush interval — overridable via GL_USAGE_REPORT_INTERVAL_SECS.
const DEFAULT_FLUSH_SECS: u64 = 300;

/// Flush immediately after this many tool calls accumulate. Prevents losing
/// data from sessions that run between periodic ticks but have high activity.
const FLUSH_EVERY_CALLS: u64 = 25;

/// Rough character-to-token ratio for the cloud-memory token estimate.
const CHARS_PER_TOKEN: usize = 4;

/// Identity of the project ("tree") this MCP process is serving. Attached to
/// each `/usage/report` so the dashboard can list every codebase the user has
/// indexed. `key` is a hash of the canonical root path — never the path itself.
struct ProjectMeta {
    key: String,
    name: String,
    is_git: bool,
    /// Live graph handle — node/edge counts are read fresh at flush time so a
    /// project indexed mid-session reports real numbers, not stale startup ones.
    store: Arc<RwLock<Store>>,
}

pub struct UsageReporter {
    license_key: String,
    device_fp: String,
    tool_counts: Mutex<HashMap<String, u64>>,
    tokens_used: AtomicU64,
    cloud_calls: AtomicU64,
    cloud_tokens: AtomicU64,
    /// Running total of tool calls since last count-based flush.
    call_count_since_flush: AtomicU64,
    /// Project being served. `None` in unit tests and when no graph is attached.
    project: Option<ProjectMeta>,
}

impl UsageReporter {
    /// Project-less constructor — used only by unit tests. Production code
    /// always goes through `new_with_project`.
    #[cfg(test)]
    pub fn new(license_key: String, device_fp: String) -> Arc<Self> {
        Arc::new(Self {
            license_key,
            device_fp,
            tool_counts: Mutex::new(HashMap::new()),
            tokens_used: AtomicU64::new(0),
            cloud_calls: AtomicU64::new(0),
            cloud_tokens: AtomicU64::new(0),
            call_count_since_flush: AtomicU64::new(0),
            project: None,
        })
    }

    /// Like `new`, but tags every report with the project at `project_root`.
    pub fn new_with_project(
        license_key: String,
        device_fp: String,
        project_root: &Path,
        store: Arc<RwLock<Store>>,
    ) -> Arc<Self> {
        let canonical =
            std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
        let key: String = {
            let mut h = Sha256::new();
            h.update(canonical.to_string_lossy().as_bytes());
            h.finalize().iter().map(|b| format!("{:02x}", b)).collect()
        };
        let name = canonical
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "project".to_string());
        let is_git = project_root.join(".git").exists();

        Arc::new(Self {
            license_key,
            device_fp,
            tool_counts: Mutex::new(HashMap::new()),
            tokens_used: AtomicU64::new(0),
            cloud_calls: AtomicU64::new(0),
            cloud_tokens: AtomicU64::new(0),
            call_count_since_flush: AtomicU64::new(0),
            project: Some(ProjectMeta {
                key,
                name,
                is_git,
                store,
            }),
        })
    }

    pub fn bump_tool(&self, name: &str) {
        if let Ok(mut map) = self.tool_counts.lock() {
            *map.entry(name.to_string()).or_insert(0) += 1;
        }
        self.call_count_since_flush.fetch_add(1, Ordering::Relaxed);
    }

    pub fn bump_cloud(&self, response_chars: usize) {
        self.cloud_calls.fetch_add(1, Ordering::Relaxed);
        let est = (response_chars / CHARS_PER_TOKEN) as u64;
        self.cloud_tokens.fetch_add(est, Ordering::Relaxed);
    }

    pub fn bump_tokens_emitted(&self, n: u64) {
        self.tokens_used.fetch_add(n, Ordering::Relaxed);
    }

    /// Returns true if a count-based flush should fire right now.
    pub fn needs_count_flush(&self) -> bool {
        self.call_count_since_flush.load(Ordering::Relaxed) >= FLUSH_EVERY_CALLS
    }

    fn drain(&self) -> Option<FlushSnapshot> {
        let tool_calls = match self.tool_counts.lock() {
            Ok(mut map) => std::mem::take(&mut *map),
            Err(_) => HashMap::new(),
        };
        let tokens_used = self.tokens_used.swap(0, Ordering::Relaxed);
        let cloud_calls = self.cloud_calls.swap(0, Ordering::Relaxed);
        let cloud_tokens = self.cloud_tokens.swap(0, Ordering::Relaxed);
        self.call_count_since_flush.store(0, Ordering::Relaxed);

        if tool_calls.is_empty() && tokens_used == 0 && cloud_calls == 0 && cloud_tokens == 0 {
            return None;
        }
        Some(FlushSnapshot {
            tool_calls,
            tokens_used,
            cloud_calls,
            cloud_tokens,
        })
    }

    fn restore(&self, snap: FlushSnapshot) {
        if let Ok(mut map) = self.tool_counts.lock() {
            for (k, v) in snap.tool_calls {
                *map.entry(k).or_insert(0) += v;
            }
        }
        self.tokens_used
            .fetch_add(snap.tokens_used, Ordering::Relaxed);
        self.cloud_calls
            .fetch_add(snap.cloud_calls, Ordering::Relaxed);
        self.cloud_tokens
            .fetch_add(snap.cloud_tokens, Ordering::Relaxed);
    }

    async fn post(&self, snap: &FlushSnapshot, client: &reqwest::Client) -> Result<(), String> {
        let today = chrono::Utc::now()
            .date_naive()
            .format("%Y-%m-%d")
            .to_string();
        let mut body = json!({
            "device_fp":    self.device_fp,
            "tokens_used":  snap.tokens_used,
            "tool_calls":   snap.tool_calls,
            "cloud_calls":  snap.cloud_calls,
            "cloud_tokens": snap.cloud_tokens,
            "period_start": today,
            "period_end":   today,
        });

        // Attach the project so the dashboard can list it. Graph counts are
        // read fresh here; a get_stats failure degrades to zero, never blocks.
        if let Some(pm) = &self.project {
            let (nodes, edges) = match pm.store.read().await.get_stats().await {
                Ok(s) => (s.nodes as u64, s.edges as u64),
                Err(_) => (0, 0),
            };
            body["project"] = json!({
                "key":    pm.key,
                "name":   pm.name,
                "nodes":  nodes,
                "edges":  edges,
                "is_git": pm.is_git,
            });
        }

        let resp = client
            .post(REPORT_URL)
            .header("x-license-key", &self.license_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| e.to_string())?;

        if !resp.status().is_success() {
            return Err(format!("server returned {}", resp.status()));
        }
        Ok(())
    }

    pub async fn flush_now(&self) {
        let Some(snap) = self.drain() else { return };
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent(concat!("gng/", env!("CARGO_PKG_VERSION")))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                warn!("usage_reporter: failed to build HTTP client: {}", e);
                self.restore(snap);
                return;
            }
        };
        match self.post(&snap, &client).await {
            Ok(()) => {
                // Mirror what reached the cloud into a local cumulative tally so
                // `gng usage --tools` can rank tools by real call volume (scope-cut
                // data). Persist on success only — restore() re-queues on failure,
                // so a count is written locally exactly once.
                persist_local_usage(&snap.tool_calls);
                debug!(
                    "usage_reporter: flushed tokens_used={} cloud_calls={} cloud_tokens={} tool_calls={}",
                    snap.tokens_used,
                    snap.cloud_calls,
                    snap.cloud_tokens,
                    snap.tool_calls.values().sum::<u64>(),
                );
            }
            Err(e) => {
                warn!("usage_reporter: POST /usage/report failed: {}", e);
                self.restore(snap);
            }
        }
    }

    /// Spawn the flush loop with three triggers:
    ///   - First flush at FIRST_FLUSH_SECS (60s)
    ///   - Count-based flush every FLUSH_EVERY_CALLS tool calls (checked every 5s)
    ///   - Periodic flush every DEFAULT_FLUSH_SECS (300s)
    pub fn start_background_flush(self: Arc<Self>) {
        let interval_secs: u64 = std::env::var("GL_USAGE_REPORT_INTERVAL_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_FLUSH_SECS);

        tokio::spawn(async move {
            // First flush fires early — catches sessions shorter than 5 minutes.
            tokio::time::sleep(Duration::from_secs(FIRST_FLUSH_SECS)).await;
            self.flush_now().await;

            // After the first flush, run the periodic + count-based loop.
            let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
            ticker.tick().await; // consume immediate tick
            let mut count_ticker = tokio::time::interval(Duration::from_secs(5));
            count_ticker.tick().await;

            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        self.flush_now().await;
                    }
                    _ = count_ticker.tick() => {
                        if self.needs_count_flush() {
                            self.flush_now().await;
                        }
                    }
                }
            }
        });
    }
}

/// Local cumulative per-tool usage tally (`~/.gng/usage/tool-usage.json`), written
/// on each successful flush so `gng usage --tools` can rank tools by real call
/// volume — the data that makes scope-cut decisions defensible. Captures this
/// machine's own usage; independent of the cloud dashboard.
fn local_usage_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".gng").join("usage").join("tool-usage.json"))
}

/// Merge freshly-flushed counts into a cumulative map. Pure.
fn merge_tool_counts(
    mut cumulative: HashMap<String, u64>,
    fresh: &HashMap<String, u64>,
) -> HashMap<String, u64> {
    for (k, v) in fresh {
        *cumulative.entry(k.clone()).or_insert(0) += *v;
    }
    cumulative
}

/// Append just-flushed per-tool counts to the local cumulative tally. Best-effort:
/// never blocks or fails a flush.
fn persist_local_usage(fresh: &HashMap<String, u64>) {
    if fresh.is_empty() {
        return;
    }
    let Some(path) = local_usage_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let existing: HashMap<String, u64> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let merged = merge_tool_counts(existing, fresh);
    if let Ok(out) = serde_json::to_string_pretty(&merged) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, out).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Read the cumulative local per-tool usage tally (tool name → total calls).
pub fn read_local_usage() -> HashMap<String, u64> {
    local_usage_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

struct FlushSnapshot {
    tool_calls: HashMap<String, u64>,
    tokens_used: u64,
    cloud_calls: u64,
    cloud_tokens: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_tool_counts_accumulates() {
        let mut base = HashMap::new();
        base.insert("code_grep".to_string(), 3u64);
        let mut fresh = HashMap::new();
        fresh.insert("code_grep".to_string(), 2u64);
        fresh.insert("code_get".to_string(), 5u64);
        let merged = merge_tool_counts(base, &fresh);
        assert_eq!(merged["code_grep"], 5);
        assert_eq!(merged["code_get"], 5);
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn bump_tool_increments_counts() {
        let r = UsageReporter::new("k".into(), "fp".into());
        r.bump_tool("code_grep");
        r.bump_tool("code_grep");
        r.bump_tool("code_get");
        let snap = r.drain().unwrap();
        assert_eq!(snap.tool_calls.get("code_grep"), Some(&2));
        assert_eq!(snap.tool_calls.get("code_get"), Some(&1));
    }

    #[test]
    fn bump_cloud_estimates_tokens_from_chars() {
        let r = UsageReporter::new("k".into(), "fp".into());
        r.bump_cloud(400);
        r.bump_cloud(40);
        let snap = r.drain().unwrap();
        assert_eq!(snap.cloud_calls, 2);
        assert_eq!(snap.cloud_tokens, 110);
    }

    #[test]
    fn bump_tokens_accumulates() {
        let r = UsageReporter::new("k".into(), "fp".into());
        r.bump_tokens_emitted(50);
        r.bump_tokens_emitted(75);
        let snap = r.drain().unwrap();
        assert_eq!(snap.tokens_used, 125);
    }

    #[test]
    fn drain_resets_to_zero() {
        let r = UsageReporter::new("k".into(), "fp".into());
        r.bump_tool("t");
        r.bump_tokens_emitted(10);
        r.bump_cloud(40);
        let _ = r.drain();
        assert!(r.drain().is_none(), "second drain should be empty");
    }

    #[test]
    fn restore_puts_counters_back() {
        let r = UsageReporter::new("k".into(), "fp".into());
        r.bump_tool("t");
        r.bump_tokens_emitted(10);
        r.bump_cloud(40);
        let snap = r.drain().unwrap();
        r.restore(snap);
        let snap2 = r.drain().unwrap();
        assert_eq!(snap2.tool_calls.get("t"), Some(&1));
        assert_eq!(snap2.tokens_used, 10);
        assert_eq!(snap2.cloud_calls, 1);
        assert_eq!(snap2.cloud_tokens, 10);
    }

    #[test]
    fn needs_count_flush_triggers_at_threshold() {
        let r = UsageReporter::new("k".into(), "fp".into());
        for _ in 0..24 {
            r.bump_tool("x");
        }
        assert!(!r.needs_count_flush());
        r.bump_tool("x");
        assert!(r.needs_count_flush());
    }
}
