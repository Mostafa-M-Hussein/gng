//! `gng remote enable | disable | status` — manage the per-machine
//! remote-console enrollment marker.
//!
//! See `REMOTE_CONSOLE_DESIGN.md` § "Rust client (`gng`) — subcommands".

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::Duration;

use crate::license::{LicenseCache, machine_fingerprint};

/// API base for the remote-console endpoints. Kept literal (not obfuscated)
/// because the marker file records this URL verbatim and we want operators
/// to see the same string in `~/.gng/remote/enrolled.json` and in the code.
const REMOTE_API_BASE: &str = "https://api.ganglia.dev";

/// Resolve the remote-console API base. Defaults to the production host; a
/// non-prod build (desktop app, local/staging testing) can override it via
/// `GL_REMOTE_API_BASE` (e.g. `http://127.0.0.1:3004`). The enrollment marker
/// records whatever was used, so the agent later connects to the same host.
fn remote_api_base() -> String {
    std::env::var("GL_REMOTE_API_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| REMOTE_API_BASE.to_string())
}

/// EXACT disclosure text from the contract. Do not edit without updating
/// REMOTE_CONSOLE_DESIGN.md first.
const DISCLOSURE: &str = "This will let your ganglia.dev dashboard run shell commands on this machine when you start a `gng` daemon. This is OFF by default; enabling it sends a single enrollment record to api.ganglia.dev and writes ~/.gng/remote/enrolled.json. Run `gng remote disable` to turn it off. Continue? [y/N]";

const DISCLOSURE_READONLY: &str = "This will let your ganglia.dev dashboard READ your code graph and run read-only analysis on this machine (no shell, no file edits) when you start a `gng` daemon. This is OFF by default; enabling it sends a single enrollment record to api.ganglia.dev and writes ~/.gng/remote/enrolled.json. Run `gng remote disable` to turn it off. Continue? [y/N]";

/// Pick the consent disclosure for the chosen scope.
fn disclosure_for(read_only: bool) -> &'static str {
    if read_only {
        DISCLOSURE_READONLY
    } else {
        DISCLOSURE
    }
}

/// On-disk shape of `~/.gng/remote/enrolled.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollmentMarker {
    /// ISO-8601 UTC timestamp returned by the server on `POST /remote/enroll`.
    pub enrolled_at: String,
    /// Device fingerprint that was enrolled — matches `crate::license::machine_fingerprint()`.
    pub device_fp: String,
    /// API base recorded so the agent always talks to the same host that did
    /// the enroll, even if a future build flips the default base URL.
    pub api_url: String,
    /// True if this machine enrolled in least-privilege read-only mode: the
    /// dashboard may run only read tools (tool_policy::is_read_only), never
    /// shell/edits. Absent in pre-feature markers → defaults to false.
    #[serde(default)]
    pub read_only: bool,
}

/// Is the remote console restricted to read-only tools? True if the enrollment
/// marker was written read-only, OR `GL_REMOTE_READONLY` is set. The env var can
/// only RESTRICT (force read-only) — it never widens a read-only enrollment.
#[allow(dead_code)] // wired into run_plan in a later task
pub fn remote_read_only(marker: &EnrollmentMarker) -> bool {
    marker.read_only
        || std::env::var("GL_REMOTE_READONLY")
            .map(|v| crate::tool_policy::truthy(&v))
            .unwrap_or(false)
}

/// Path to `~/.gng/remote/enrolled.json`. Returns `None` only when we can't
/// resolve a home directory at all (e.g. headless minimal containers).
pub fn marker_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".gng").join("remote").join("enrolled.json"))
}

/// Read the marker if present. Silent — callers treat any failure as "not enrolled."
pub fn load_marker() -> Option<EnrollmentMarker> {
    let path = marker_path()?;
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice::<EnrollmentMarker>(&bytes).ok()
}

fn write_marker(m: &EnrollmentMarker) -> Result<()> {
    let path = marker_path().ok_or_else(|| anyhow!("could not resolve $HOME"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_vec_pretty(m)?;
    std::fs::write(&path, body)?;
    Ok(())
}

fn remove_marker() -> Result<()> {
    let Some(path) = marker_path() else {
        return Ok(());
    };
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    Ok(())
}

/// `gng remote enable [--yes]` — confirm, POST to /remote/enroll, write marker.
pub async fn run_enable(yes: bool, read_only: bool) -> Result<()> {
    let cache = LicenseCache::load();
    if !cache.is_authenticated() {
        return Err(anyhow!(
            "no license key cached — run `gng login` before `gng remote enable`"
        ));
    }

    // Hard refuse non-TTY without explicit --yes. The whole point is informed consent.
    let stdin_is_tty = std::io::stdin().is_terminal();
    if !stdin_is_tty && !yes {
        return Err(anyhow!(
            "stdin is not a TTY — re-run with `gng remote enable --yes` if you really mean it"
        ));
    }

    // Always print the disclosure, even when --yes is passed. Operators piping
    // through CI logs deserve to see what they consented to.
    println!();
    println!("{}", disclosure_for(read_only));
    println!();

    if !yes {
        print!("> ");
        std::io::stdout().flush().ok();
        let mut buf = String::new();
        std::io::stdin().read_line(&mut buf)?;
        let answer = buf.trim().to_ascii_lowercase();
        if answer != "y" && answer != "yes" {
            eprintln!("Aborted. No marker written, no enrollment sent.");
            std::process::exit(1);
        }
    }

    let device_fp = machine_fingerprint();
    let url = format!("{}/remote/enroll", remote_api_base());

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("gng/", env!("CARGO_PKG_VERSION")))
        .build()?;

    let resp = client
        .post(&url)
        .header("x-license-key", &cache.key)
        .json(&serde_json::json!({ "device_fp": &device_fp }))
        .send()
        .await
        .map_err(|e| anyhow!("could not reach {url}: {e}"))?;

    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_else(|_| serde_json::json!({}));

    if !status.is_success() {
        let err = body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        return Err(anyhow!("server rejected enrollment ({status}): {err}"));
    }

    let enrolled_at = body
        .get("enrolled_at")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        // NOTE: server is supposed to return an ISO timestamp on 2xx; fall back to
        // a locally-generated one so the marker is still well-formed if it doesn't.
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());

    let marker = EnrollmentMarker {
        enrolled_at: enrolled_at.clone(),
        device_fp: device_fp.clone(),
        api_url: remote_api_base(),
        read_only,
    };
    write_marker(&marker)?;

    println!();
    println!("Remote console enabled for {device_fp}.");
    println!("Enrolled at: {enrolled_at}");
    println!("Marker: {}", marker_path().unwrap().display());
    println!();
    println!("The agent will connect the next time a `gng` daemon starts.");
    println!("Run `gng remote disable` to turn it off.");
    Ok(())
}

/// `gng remote disable` — DELETE /remote/enroll, remove marker. Idempotent.
pub async fn run_disable() -> Result<()> {
    let cache = LicenseCache::load();
    let device_fp = machine_fingerprint();

    // Try the server side first so the dashboard stops listing us. Failures
    // here are warnings, not errors — we still want to remove the local marker.
    if cache.is_authenticated() {
        let url = format!("{}/remote/enroll", remote_api_base());
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("gng/", env!("CARGO_PKG_VERSION")))
            .build()?;

        match client
            .delete(&url)
            .header("x-license-key", &cache.key)
            .json(&serde_json::json!({ "device_fp": &device_fp }))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                println!("Server enrollment removed.");
            }
            Ok(resp) => {
                eprintln!(
                    "Warning: server returned {} while un-enrolling. Removing local marker anyway.",
                    resp.status()
                );
            }
            Err(e) => {
                eprintln!("Warning: could not reach {url}: {e}. Removing local marker anyway.");
            }
        }
    } else {
        eprintln!("No license key cached — skipping server un-enrollment.");
    }

    remove_marker()?;
    println!("Remote console disabled. Marker removed.");
    Ok(())
}

/// `gng remote status` — print enrolled / not enrolled.
pub fn run_status() -> Result<()> {
    match load_marker() {
        Some(m) => {
            println!("enrolled");
            println!("  device_fp:   {}", m.device_fp);
            println!("  enrolled_at: {}", m.enrolled_at);
            println!("  api_url:     {}", m.api_url);
            println!("  marker:      {}", marker_path().unwrap().display());
        }
        None => {
            println!("not enrolled");
            println!("Run `gng remote enable` to opt this machine in.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod readonly_tests {
    use super::*;

    #[test]
    fn marker_deserializes_without_read_only_field() {
        let json = r#"{"enrolled_at":"2026-01-01T00:00:00Z","device_fp":"fp","api_url":"https://api.ganglia.dev"}"#;
        let m: EnrollmentMarker = serde_json::from_str(json).unwrap();
        assert!(
            !m.read_only,
            "missing read_only must default to false (back-compat)"
        );
        assert!(!remote_read_only(&m));
    }

    #[test]
    fn disclosure_reflects_scope() {
        assert!(
            disclosure_for(false).contains("run shell commands"),
            "full disclosure mentions shell"
        );
        let ro = disclosure_for(true);
        assert!(
            ro.contains("read"),
            "read-only disclosure mentions read access"
        );
        assert!(
            !ro.contains("run shell commands"),
            "read-only disclosure must NOT promise shell"
        );
    }

    #[test]
    fn remote_read_only_true_when_marker_set() {
        let m = EnrollmentMarker {
            enrolled_at: "t".into(),
            device_fp: "fp".into(),
            api_url: "u".into(),
            read_only: true,
        };
        assert!(
            remote_read_only(&m),
            "read-only enrollment is read-only regardless of env"
        );
    }
}
