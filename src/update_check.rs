//! Lightweight "is there a newer version?" check.
//!
//! Fires once per 24h in the background. Prints a one-line nudge to stderr when
//! a newer version is available. Never blocks startup, never writes to stdout
//! (important — MCP mode owns stdout for JSON-RPC).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

// Source of truth = the npm registry (same as `gng update`), NOT the
// ganglia.dev site copy. The site's releases/latest/version.txt lags behind the
// npm publish (CDN/deploy delay), which used to leave this nudge under-reporting
// — a user on an old build was told "you're current" and never prompted to
// update. npm's `latest` dist-tag is atomic and always correct.
const VERSION_URL: &str = "https://registry.npmjs.org/@ganglia/cli/latest";

/// Pull the `version` string out of an npm `/@ganglia/cli/latest` JSON body.
fn parse_npm_version(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let ver = v.get("version")?.as_str()?.trim().to_string();
    if ver.is_empty() { None } else { Some(ver) }
}
const CHECK_INTERVAL_SECS: u64 = 86_400; // 24h
const FETCH_TIMEOUT_SECS: u64 = 2;
const SYNC_FETCH_TIMEOUT_SECS: u64 = 3;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CheckCache {
    last_check: u64,
    latest_seen: String,
}

impl CheckCache {
    fn path() -> Option<PathBuf> {
        dirs::home_dir().map(|h| h.join(".gng").join("version_check.json"))
    }

    fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read_to_string(&p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self) {
        let Some(path) = Self::path() else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(data) = serde_json::to_string(self) {
            let _ = std::fs::write(&path, data);
        }
    }

    fn is_stale(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        now.saturating_sub(self.last_check) > CHECK_INTERVAL_SECS
    }
}

/// Compare two semver strings (major.minor.patch). Returns true if `latest > current`.
fn is_newer(current: &str, latest: &str) -> bool {
    fn parse(v: &str) -> (u64, u64, u64) {
        let v = v.trim().trim_start_matches('v');
        let mut parts = v.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
        )
    }
    parse(latest) > parse(current)
}

/// Fire-and-forget version check. Call at startup of long-lived commands
/// (mcp, watch, serve). Completes within FETCH_TIMEOUT_SECS or gives up silently.
pub fn spawn_check() {
    tokio::spawn(async move {
        let mut cache = CheckCache::load();
        if !cache.is_stale() {
            // Still emit the nudge if the CACHED latest is newer than current (fresh install).
            maybe_nudge(&cache.latest_seen);
            return;
        }

        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(FETCH_TIMEOUT_SECS))
            .build()
        {
            Ok(c) => c,
            Err(_) => return,
        };

        let Ok(resp) = client.get(VERSION_URL).send().await else {
            return;
        };
        let Ok(body) = resp.text().await else { return };
        let Some(latest) = parse_npm_version(&body) else {
            return;
        };

        cache.latest_seen = latest.clone();
        cache.last_check = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        cache.save();

        maybe_nudge(&latest);
    });
}

fn maybe_nudge(latest: &str) {
    let current = env!("CARGO_PKG_VERSION");
    if !is_newer(current, latest) {
        return;
    }
    eprintln!("[ganglia] v{latest} is available (you have v{current}). Run `gng update`.");
}

/// Non-blocking: read the cached latest-seen version and return it when it's
/// newer than the running build, else `None`. Reads only `version_check.json`
/// (written by `spawn_check`) — never touches the network — so UIs like the
/// squad TUI can show an "update available" indicator on every redraw cheaply.
pub fn cached_update() -> Option<String> {
    let latest = CheckCache::load().latest_seen;
    if !latest.is_empty() && is_newer(env!("CARGO_PKG_VERSION"), &latest) {
        Some(latest)
    } else {
        None
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Synchronous, interactive variant. Use for short interactive commands.
/// Honors the same 24h cache as `spawn_check`. When a newer version is found
/// during a fresh fetch, prompts the user inline and runs the update if they
/// agree. Never blocks for more than `SYNC_FETCH_TIMEOUT_SECS` of network.
pub fn check_and_prompt_sync() {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return;
    }

    let mut cache = CheckCache::load();
    let (latest, just_fetched) = if cache.is_stale() {
        match fetch_latest_blocking() {
            Some(v) => {
                cache.latest_seen = v.clone();
                cache.last_check = now_secs();
                cache.save();
                (v, true)
            }
            None => return,
        }
    } else {
        if cache.latest_seen.is_empty() {
            return;
        }
        (cache.latest_seen.clone(), false)
    };

    let current = env!("CARGO_PKG_VERSION");
    if !is_newer(current, &latest) {
        return;
    }

    if !just_fetched {
        // Already asked within the 24h window; passive nudge only.
        maybe_nudge(&latest);
        return;
    }

    use std::io::Write;
    eprint!("[ganglia] v{latest} is available (you have v{current}). Install now? [y/N] ");
    let _ = std::io::stderr().flush();
    let mut input = String::new();
    if std::io::stdin().read_line(&mut input).is_err() {
        return;
    }
    let answer = input.trim().to_lowercase();
    if answer != "y" && answer != "yes" {
        eprintln!("[ganglia] Skipped. Run `gng update` later if you change your mind.");
        return;
    }

    match crate::update::run(true) {
        Ok(()) => {
            eprintln!("[ganglia] Re-run your command to use v{latest}.");
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("[ganglia] Update failed: {e}");
        }
    }
}

fn fetch_latest_blocking() -> Option<String> {
    let resp = ureq::get(VERSION_URL)
        .timeout(std::time::Duration::from_secs(SYNC_FETCH_TIMEOUT_SECS))
        .call()
        .ok()?;
    let body = resp.into_string().ok()?;
    parse_npm_version(&body)
}

#[cfg(test)]
mod tests {
    use super::{CheckCache, cached_update, is_newer, parse_npm_version};

    #[test]
    fn parse_npm_version_extracts_version_field() {
        // A trimmed-down shape of registry.npmjs.org/@ganglia/cli/latest.
        let body = r#"{"name":"@ganglia/cli","version":"0.9.173","dist":{}}"#;
        assert_eq!(parse_npm_version(body).as_deref(), Some("0.9.173"));
        // Garbage / missing field → None (so the checker stays silent, not wrong).
        assert_eq!(parse_npm_version("not json"), None);
        assert_eq!(parse_npm_version(r#"{"name":"x"}"#), None);
    }

    #[test]
    fn newer_versions() {
        assert!(is_newer("0.5.0", "0.5.1"));
        assert!(is_newer("0.5.0", "0.6.0"));
        assert!(is_newer("0.5.0", "1.0.0"));
        assert!(is_newer("0.5.1", "v0.5.2"));
        assert!(!is_newer("0.5.1", "0.5.1"));
        assert!(!is_newer("0.5.1", "0.5.0"));
        assert!(!is_newer("1.0.0", "0.9.9"));
    }

    #[test]
    fn cached_update_gates_on_cache_content() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        // Point HOME at a temp dir so we control version_check.json.
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: single-threaded test; we restore HOME before returning.
        let prev = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", dir.path()) };

        // No cache file → nothing to report.
        assert_eq!(cached_update(), None);

        // A hugely-newer cached version → reported.
        let gngdir = dir.path().join(".gng");
        std::fs::create_dir_all(&gngdir).unwrap();
        let cache = CheckCache {
            last_check: 0,
            latest_seen: "999.0.0".into(),
        };
        std::fs::write(
            gngdir.join("version_check.json"),
            serde_json::to_string(&cache).unwrap(),
        )
        .unwrap();
        assert_eq!(cached_update().as_deref(), Some("999.0.0"));

        // An older cached version → not reported.
        let old = CheckCache {
            last_check: 0,
            latest_seen: "0.0.1".into(),
        };
        std::fs::write(
            gngdir.join("version_check.json"),
            serde_json::to_string(&old).unwrap(),
        )
        .unwrap();
        assert_eq!(cached_update(), None);

        match prev {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }
}
