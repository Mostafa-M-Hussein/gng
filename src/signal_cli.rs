//! Signal / absorb / pulse / remote — the "git for engrams" verbs.
//!
//! Local engrams live in `~/.gng/memory/<ganglion>.jsonl`. These verbs let
//! you sync them to a cortex without ever having to think about it:
//!
//! - `gng remote set <url>` — point at a cortex (defaults to gng license key as auth)
//! - `gng signal [--ganglion X] [--dry-run]` — push unsignaled engrams up
//! - `gng absorb [--ganglion X]` — mirror cortex state down
//! - `gng pulse` — what's unsignaled, what was last signaled

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

use crate::local_memory::{self, LocalMemoryEntry};
use crate::sync_state::{
    self, GanglionSyncEntry, RemoteConfig, SyncState, get_cursor, list_local_ganglia, load_remote,
    load_state, save_remote, save_state, set_cursor, unsignaled_engrams,
};

#[derive(clap::Subcommand, Debug, Clone)]
pub enum RemoteCmd {
    /// Show the current remote.
    Get,
    /// Set the remote URL. Pass `--token` to override the auth credential;
    /// without it, the gng license key is used.
    Set {
        url: String,
        #[arg(long)]
        token: Option<String>,
    },
    /// Wipe the remote config. `gng signal` / `gng absorb` will refuse to
    /// run until a new remote is set.
    Clear,
    /// Probe the remote — call `/health` then `/product/scheduler/status`
    /// with the license, confirms auth flows end-to-end.
    Test,

    // ── Remote-console (feat/remote-console) ────────────────────────────────
    // These three variants are dispatched in main.rs because they need async
    // (HTTP calls). They do not touch the cortex-remote config above — they
    // manage `~/.gng/remote/enrolled.json` only.
    /// Opt this machine in to dashboard-driven shell execution. Off by
    /// default; writes `~/.gng/remote/enrolled.json` after typed consent.
    Enable {
        /// Skip the interactive confirm (still prints the disclosure).
        #[arg(long)]
        yes: bool,
        /// Enroll in least-privilege read-only mode: the dashboard may run only
        /// read tools (no shell, no file edits).
        #[arg(long = "read-only")]
        read_only: bool,
    },
    /// Opt this machine out and remove the enrollment marker. Idempotent.
    Disable,
    /// Print enrolled / not enrolled.
    Status,
}

pub fn run_remote(cmd: &RemoteCmd) -> Result<()> {
    match cmd {
        RemoteCmd::Get => cmd_remote_get(),
        RemoteCmd::Set { url, token } => cmd_remote_set(url, token.as_deref()),
        RemoteCmd::Clear => cmd_remote_clear(),
        RemoteCmd::Test => cmd_remote_test(),
        // Enable/Disable/Status are async; dispatched from main.rs instead.
        // Reaching this arm would be a wiring bug.
        RemoteCmd::Enable { .. } | RemoteCmd::Disable | RemoteCmd::Status => Err(anyhow!(
            "internal: remote-console subcommand routed through sync dispatcher"
        )),
    }
}

fn cmd_remote_get() -> Result<()> {
    match load_remote()? {
        Some(cfg) => {
            println!("remote: {}", cfg.url);
            println!(
                "auth:   {}",
                if cfg.token.is_some() {
                    "override token in remote.json"
                } else {
                    "license key (default)"
                }
            );
        }
        None => println!("(no remote set — run `gng remote set <url>`)"),
    }
    Ok(())
}

fn cmd_remote_set(url: &str, token: Option<&str>) -> Result<()> {
    if url.trim().is_empty() {
        return Err(anyhow!("url is required"));
    }
    save_remote(&RemoteConfig {
        url: url.to_string(),
        token: token.map(|s| s.to_string()),
    })?;
    println!("remote set: {}", url.trim_end_matches('/'));
    Ok(())
}

fn cmd_remote_clear() -> Result<()> {
    sync_state::clear_remote()?;
    println!("remote cleared");
    Ok(())
}

fn cmd_remote_test() -> Result<()> {
    let cfg = load_remote()?.ok_or_else(|| anyhow!("no remote set"))?;
    let token = resolve_auth_token(&cfg);

    println!("→ GET  {}/health", cfg.url);
    let agent = http_agent();
    let health = agent.get(&format!("{}/health", cfg.url)).call();
    match health {
        Ok(r) => println!("   {} {}", r.status(), r.status_text()),
        Err(e) => println!("   FAIL: {}", http_error_detail(e)),
    }

    println!("→ POST {}/product/scheduler/status", cfg.url);
    let mut req = agent
        .post(&format!("{}/product/scheduler/status", cfg.url))
        .set("Content-Type", "application/json");
    if let Some(t) = &token {
        req = req.set("Authorization", &format!("Token {}", t));
    }
    match req.send_json(serde_json::json!({})) {
        Ok(r) => {
            let body = r.into_string().unwrap_or_default();
            println!("   {body}");
        }
        Err(e) => println!("   FAIL: {}", http_error_detail(e)),
    }
    Ok(())
}

// ── gng signal ────────────────────────────────────────────────────────

#[derive(clap::Args, Debug, Clone)]
pub struct SignalArgs {
    /// Limit to one ganglion. When omitted, signals every local ganglion
    /// with unsignaled engrams.
    #[arg(long)]
    pub ganglion: Option<String>,
    /// Print what would be sent, but don't actually POST.
    #[arg(long)]
    pub dry_run: bool,
    /// Override the cursor (RFC3339 timestamp). Engrams with `created_at`
    /// strictly greater than this are sent. Useful for resync.
    #[arg(long)]
    pub since: Option<String>,
}

pub fn run_signal(args: &SignalArgs) -> Result<()> {
    let cfg =
        load_remote()?.ok_or_else(|| anyhow!("no remote set — `gng remote set <url>` first"))?;
    let token = resolve_auth_token(&cfg);
    let mut state = load_state()?;

    let ganglia = match args.ganglion.as_deref() {
        Some(g) => vec![g.to_string()],
        None => list_local_ganglia()?,
    };

    if ganglia.is_empty() {
        println!("no local ganglia to signal");
        return Ok(());
    }

    let mut total_sent = 0usize;
    let mut total_deduped = 0usize;

    for g in ganglia {
        let cursor = args
            .since
            .clone()
            .unwrap_or_else(|| get_cursor(&state, &cfg.url, &g));
        let new = unsignaled_engrams(&g, &cursor)?;
        if new.is_empty() {
            println!("[{g}] up to date (cursor {})", display_cursor(&cursor));
            continue;
        }

        if args.dry_run {
            println!(
                "[{g}] would signal {} engrams (since {})",
                new.len(),
                display_cursor(&cursor)
            );
            for e in &new {
                println!(
                    "  · {} {}  {}",
                    short_time(&e.created_at),
                    e.id,
                    truncate(&e.text, 70)
                );
            }
            continue;
        }

        match post_signal_batch(&cfg.url, token.as_deref(), &g, &new) {
            Ok(resp) => {
                let accepted = resp.accepted;
                let deduped = resp.deduped;
                total_sent += accepted;
                total_deduped += deduped;
                let new_cursor = resp.new_cursor.unwrap_or_else(|| {
                    new.iter()
                        .map(|e| e.created_at.clone())
                        .max()
                        .unwrap_or_default()
                });
                set_cursor(&mut state, &cfg.url, &g, &new_cursor, accepted);
                save_state(&state)?;
                println!(
                    "[{g}] signaled {accepted} (deduped {deduped}) → cursor {}",
                    display_cursor(&new_cursor)
                );
            }
            Err(e) => {
                eprintln!("[{g}] signal FAILED: {e}");
            }
        }
    }

    if !args.dry_run {
        println!(
            "\ntotal: {total_sent} signaled, {total_deduped} deduped, remote {}",
            cfg.url
        );
    }
    Ok(())
}

// ── gng absorb ────────────────────────────────────────────────────────

#[derive(clap::Args, Debug, Clone)]
pub struct AbsorbArgs {
    /// Limit to one ganglion. When omitted, absorbs every ganglion the
    /// remote has for this user.
    #[arg(long)]
    pub ganglion: Option<String>,
    /// Print what would be absorbed, but don't write to disk.
    #[arg(long)]
    pub dry_run: bool,
}

pub fn run_absorb(args: &AbsorbArgs) -> Result<()> {
    let cfg =
        load_remote()?.ok_or_else(|| anyhow!("no remote set — `gng remote set <url>` first"))?;
    let token = resolve_auth_token(&cfg);

    // Walk the remote's view of our ganglia, then download what we don't
    // have locally. The remote returns engrams via /product/get_memory
    // paginated; we keep paging until we've covered everything.
    let ganglia_to_pull: Vec<String> = match args.ganglion.as_deref() {
        Some(g) => vec![g.to_string()],
        None => list_local_ganglia()?,
    };

    if ganglia_to_pull.is_empty() {
        println!("nothing to absorb (no ganglia known locally — set --ganglion to bootstrap)");
        return Ok(());
    }

    let mut total = 0usize;
    let mut state = load_state()?;
    for g in ganglia_to_pull {
        let mut page = 1i64;
        let mut absorbed_count = 0usize;
        let mut latest_seen = String::new();
        let existing: std::collections::HashSet<String> = local_memory::load_all(&g)
            .unwrap_or_default()
            .into_iter()
            .map(|e| e.id)
            .collect();

        loop {
            let resp = fetch_get_memory(&cfg.url, token.as_deref(), &g, page, 50)?;
            let mems = resp
                .pointer("/data/memory_detail_list")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if mems.is_empty() {
                break;
            }
            for m in &mems {
                let id = m
                    .get("memory_id")
                    .or_else(|| m.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if id.is_empty() || existing.contains(id) {
                    continue;
                }
                let text = m
                    .get("content")
                    .or_else(|| m.get("memory"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let created_at = m
                    .get("create_time")
                    .and_then(|v| v.as_i64())
                    .and_then(|secs| {
                        chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
                            .map(|d| d.to_rfc3339())
                    })
                    .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
                let tags: Vec<String> = m
                    .get("tags")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|t| t.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let entry = LocalMemoryEntry {
                    id: id.to_string(),
                    text,
                    tags,
                    created_at: created_at.clone(),
                    project: g.clone(),
                    embedding: vec![],
                    embedding_model: String::new(),
                    category: String::new(),
                    status: String::new(),
                };
                if args.dry_run {
                    println!(
                        "  + would absorb {} {} → {}",
                        short_time(&created_at),
                        id,
                        truncate(&entry.text, 60)
                    );
                } else {
                    local_memory::append(&g, &entry).with_context(|| format!("append into {g}"))?;
                    absorbed_count += 1;
                }
                if created_at.as_str() > latest_seen.as_str() {
                    latest_seen = created_at;
                }
            }
            let total_remote = resp
                .pointer("/data/total")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if (page * 50) >= total_remote {
                break;
            }
            page += 1;
        }

        if !args.dry_run && !latest_seen.is_empty() {
            set_cursor(&mut state, &cfg.url, &g, &latest_seen, absorbed_count);
            save_state(&state)?;
        }
        total += absorbed_count;
        println!(
            "[{g}] absorbed {absorbed_count} {}",
            if args.dry_run { "(dry-run)" } else { "" }
        );
    }

    if !args.dry_run {
        println!("\ntotal: {total} absorbed");
    }
    Ok(())
}

// ── gng pulse ─────────────────────────────────────────────────────────

pub fn run_pulse() -> Result<()> {
    let remote = load_remote()?;
    let state = load_state()?;
    let ganglia = list_local_ganglia()?;

    if let Some(cfg) = &remote {
        println!("remote: {}", cfg.url);
    } else {
        println!("remote: (none — run `gng remote set <url>`)");
    }
    if ganglia.is_empty() {
        println!("(no local ganglia)");
        return Ok(());
    }

    println!();
    println!(
        "{:<24}  {:>10}  {:>10}  {:<20}",
        "ganglion", "unsignaled", "total", "last impulse"
    );
    println!("{}", "─".repeat(70));
    for g in &ganglia {
        let total = local_memory::load_all(g).map(|v| v.len()).unwrap_or(0);
        let cursor = match &remote {
            Some(cfg) => get_cursor(&state, &cfg.url, g),
            None => String::new(),
        };
        let unsignaled = unsignaled_engrams(g, &cursor).map(|v| v.len()).unwrap_or(0);
        println!(
            "{:<24}  {:>10}  {:>10}  {:<20}",
            g,
            unsignaled,
            total,
            display_cursor(&cursor),
        );
    }
    Ok(())
}

// ── HTTP helpers ──────────────────────────────────────────────────────

#[derive(Deserialize)]
struct SignalBatchResp {
    #[serde(default)]
    accepted: usize,
    #[serde(default)]
    deduped: usize,
    #[serde(default)]
    new_cursor: Option<String>,
}

fn post_signal_batch(
    url: &str,
    token: Option<&str>,
    ganglion: &str,
    engrams: &[LocalMemoryEntry],
) -> Result<SignalBatchResp> {
    let payload = json!({
        "ganglion": ganglion,
        "engrams": engrams.iter().map(|e| {
            // Best-effort body-local synapse extraction. The server stores
            // them when the backend is a graph (FalkorDB); JSONL ignores.
            let synapses = crate::synapse_extractor::extract(&e.text, &e.id);
            json!({
                "id": e.id,
                "ganglion": ganglion,
                "text": e.text,
                "tags": e.tags,
                "created_at": e.created_at,
                "embedding": e.embedding,
                "embedding_model": e.embedding_model,
                "synapses": synapses.iter().map(|s| json!({
                    "subject": s.subject,
                    "predicate": s.predicate,
                    "object": s.object,
                    "salience": s.salience,
                })).collect::<Vec<_>>(),
            })
        }).collect::<Vec<_>>(),
    });

    let agent = http_agent();
    let mut req = agent
        .post(&format!("{}/signal/batch", url))
        .set("Content-Type", "application/json");
    if let Some(t) = token {
        req = req.set("Authorization", &format!("Token {}", t));
    }
    let resp = req
        .send_json(payload)
        .map_err(|e| http_error(&format!("POST {url}/signal/batch"), e))?;
    let body: serde_json::Value = resp
        .into_json()
        .map_err(|e| anyhow!("decode signal/batch response: {e}"))?;
    if body.get("code").and_then(|v| v.as_i64()) != Some(0) {
        return Err(anyhow!(
            "server rejected batch: {}",
            serde_json::to_string(&body).unwrap_or_default()
        ));
    }
    let data = body
        .get("data")
        .ok_or_else(|| anyhow!("no data field in response"))?;
    Ok(serde_json::from_value(data.clone())?)
}

fn fetch_get_memory(
    url: &str,
    token: Option<&str>,
    ganglion: &str,
    page: i64,
    size: i64,
) -> Result<serde_json::Value> {
    let payload = json!({
        "mem_cube_id": ganglion,
        "page": page,
        "size": size,
    });
    let agent = http_agent();
    let mut req = agent
        .post(&format!("{}/product/get_memory", url))
        .set("Content-Type", "application/json");
    if let Some(t) = token {
        req = req.set("Authorization", &format!("Token {}", t));
    }
    let resp = req
        .send_json(payload)
        .map_err(|e| http_error(&format!("POST {url}/product/get_memory"), e))?;
    let body: serde_json::Value = resp.into_json()?;
    Ok(body)
}

/// Wrap a `ureq` failure in an anyhow error that says what the server actually said.
fn http_error(what: &str, e: ureq::Error) -> anyhow::Error {
    anyhow!("{what}: {}", http_error_detail(e))
}

/// Render a `ureq` failure with the server's own words.
///
/// `ureq::Error::Status` Displays as a bare "unexpected status code (401)" and
/// drops the response — but the body is exactly where the server puts the reason
/// and the remedy. Keep the status line, append the body's message.
fn http_error_detail(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, resp) => {
            let status_text = resp.status_text().to_string();
            let body = resp.into_string().unwrap_or_default();
            let mut out = if status_text.is_empty() {
                format!("HTTP {code}")
            } else {
                format!("HTTP {code} {status_text}")
            };
            if let Some(detail) = body_message(&body) {
                out.push_str(" — ");
                out.push_str(&detail);
            }
            if matches!(code, 401 | 403) {
                out.push_str(" (check the token: `gng remote get`)");
            }
            out
        }
        // Transport errors already Display with url + kind + cause.
        ureq::Error::Transport(t) => t.to_string(),
    }
}

/// Pull the human-readable message out of a JSON error body, else use the raw body.
fn body_message(body: &str) -> Option<String> {
    let body = body.trim();
    if body.is_empty() {
        return None;
    }
    let msg = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            ["/error/message", "/error", "/message", "/detail", "/msg"]
                .iter()
                .find_map(|ptr| v.pointer(ptr).and_then(|m| m.as_str()).map(str::to_string))
        })
        .unwrap_or_else(|| body.to_string());
    let msg = msg.trim();
    if msg.is_empty() {
        None
    } else {
        Some(truncate(msg, 400))
    }
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build()
}

/// Pick the auth credential to send. Remote-config override wins; falls
/// back to the gng license key (cached in axon.bin). Returns None for true unauthenticated
/// mode (only safe on loopback).
fn resolve_auth_token(cfg: &RemoteConfig) -> Option<String> {
    if let Some(t) = cfg.token.as_ref().filter(|s| !s.trim().is_empty()) {
        return Some(t.clone());
    }
    let lic = crate::license::LicenseCache::load();
    if !lic.key.is_empty() {
        return Some(lic.key);
    }
    None
}

// ── Formatting ────────────────────────────────────────────────────────

fn short_time(rfc3339: &str) -> String {
    rfc3339.replace('T', " ").chars().take(16).collect()
}

fn display_cursor(cursor: &str) -> String {
    if cursor.is_empty() {
        "(never)".to_string()
    } else {
        short_time(cursor)
    }
}

fn truncate(s: &str, max: usize) -> String {
    let s = s.replace('\n', " ");
    if s.chars().count() > max {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    } else {
        s
    }
}

// We don't need the SyncState type here for callers, but pull it through
// so the use is reachable from the public API.
#[allow(dead_code)]
fn _ensure_state_in_public_api(s: &SyncState) -> &SyncState {
    s
}
#[allow(dead_code)]
fn _ensure_entry_in_public_api(e: &GanglionSyncEntry) -> &GanglionSyncEntry {
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_time_strips_tz() {
        assert_eq!(short_time("2026-05-16T12:34:56Z"), "2026-05-16 12:34");
    }

    #[test]
    fn display_cursor_handles_empty() {
        assert_eq!(display_cursor(""), "(never)");
        assert_eq!(display_cursor("2026-05-16T12:34:56Z"), "2026-05-16 12:34");
    }

    #[test]
    fn body_message_prefers_json_error() {
        assert_eq!(
            body_message(r#"{"error":{"message":"Insufficient credits"}}"#).as_deref(),
            Some("Insufficient credits")
        );
        assert_eq!(
            body_message(r#"{"detail":"ganglion not found"}"#).as_deref(),
            Some("ganglion not found")
        );
        assert_eq!(
            body_message(r#"{"error":"bad token"}"#).as_deref(),
            Some("bad token")
        );
    }

    #[test]
    fn body_message_falls_back_to_raw_body() {
        assert_eq!(
            body_message("upstream connect error").as_deref(),
            Some("upstream connect error")
        );
        assert_eq!(body_message("   ").as_deref(), None);
        assert_eq!(body_message("{}").as_deref(), Some("{}"));
    }

    #[test]
    fn body_message_truncates_giant_bodies() {
        let msg = body_message(&"x".repeat(5000)).unwrap();
        assert!(msg.ends_with('…'));
        assert!(msg.chars().count() <= 401);
    }

    #[test]
    fn truncate_caps() {
        assert_eq!(truncate("hi", 10), "hi");
        let s = truncate(&"x".repeat(100), 10);
        assert!(s.ends_with('…'));
    }
}
