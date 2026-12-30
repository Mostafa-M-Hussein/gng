//! `gng update` — explicit, user-invoked self-replace.
//!
//! Source of truth is the public npm registry — same place everyone else
//! installs from. Always fresh, multi-platform, no static-file drift.
//!
//! Confirmation is required unless `--yes` is passed. Fails clearly when
//! stdin isn't a tty (so CI can't accidentally upgrade) or when write
//! permission to the target is missing.

use anyhow::{Context, Result, anyhow, bail};
use std::io::{self, IsTerminal, Read, Write};
use std::time::Duration;

const REGISTRY: &str = "https://registry.npmjs.org";
/// Metadata calls are small; a slow one means something is wrong, not busy.
const META_TIMEOUT_SECS: u64 = 10;
/// The tarball is ~16 MB — allow for a slow link before giving up.
const DOWNLOAD_TIMEOUT_SECS: u64 = 120;

pub fn run(yes: bool) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    println!("Current: gng {}", current);
    print!("Checking npm registry ... ");
    io::stdout().flush().ok();

    let latest_url = format!("{}/@ganglia/cli/latest", REGISTRY);
    let latest_body = fetch(
        &latest_url,
        "check the latest gng version",
        META_TIMEOUT_SECS,
    )?
    .into_string()
    .with_context(|| format!("could not read the npm response from {}", latest_url))?;
    let latest_json: serde_json::Value = serde_json::from_str(&latest_body).with_context(|| {
        format!(
            "npm returned something that isn't JSON from {} — {}",
            latest_url,
            snippet(&latest_body)
        )
    })?;
    let remote = latest_json
        .get("version")
        .and_then(|v| v.as_str())
        .context("npm registry response missing `version`")?
        .to_string();
    println!("{}", remote);

    if !is_newer(current, &remote) {
        println!("Already up to date.");
        return Ok(());
    }

    let platform_pkg = platform_pkg()?;

    if !yes {
        if !io::stdin().is_terminal() {
            bail!("non-interactive shell — pass --yes to apply");
        }
        print!("Install gng {}? [Y/n] ", remote);
        io::stdout().flush().ok();
        let mut input = String::new();
        io::stdin().read_line(&mut input).context("read failed")?;
        let answer = input.trim().to_lowercase();
        if !answer.is_empty() && answer != "y" && answer != "yes" {
            println!("Cancelled.");
            return Ok(());
        }
    }

    // Fetch the platform-specific package metadata for its tarball URL.
    let pkg_url = format!("{}/@ganglia/{}/{}", REGISTRY, platform_pkg, remote);
    let pkg_body = fetch(
        &pkg_url,
        &format!("fetch @ganglia/{}@{} from npm", platform_pkg, remote),
        META_TIMEOUT_SECS,
    )?
    .into_string()
    .with_context(|| format!("could not read the package metadata from {}", pkg_url))?;
    let pkg_json: serde_json::Value = serde_json::from_str(&pkg_body).with_context(|| {
        format!(
            "npm returned something that isn't JSON from {} — {}",
            pkg_url,
            snippet(&pkg_body)
        )
    })?;
    let tarball_url = pkg_json
        .pointer("/dist/tarball")
        .and_then(|v| v.as_str())
        .context("npm metadata missing dist.tarball")?
        .to_string();

    println!("Downloading {} ...", tarball_url);
    let resp = fetch(
        &tarball_url,
        "download the gng release tarball",
        DOWNLOAD_TIMEOUT_SECS,
    )?;
    let expected: Option<u64> = resp
        .header("content-length")
        .and_then(|v| v.trim().parse().ok());
    let mut bytes: Vec<u8> = Vec::with_capacity(16 * 1024 * 1024);
    // A download that dies mid-stream is the common failure here (flaky link,
    // proxy cutting it off). Say how far it got — a truncated tarball otherwise
    // resurfaces later as a baffling tar error.
    resp.into_reader()
        .read_to_end(&mut bytes)
        .with_context(|| match expected {
            Some(total) => format!(
                "download of {} stopped after {} of {} bytes",
                tarball_url,
                bytes.len(),
                total
            ),
            None => format!(
                "download of {} stopped after {} bytes",
                tarball_url,
                bytes.len()
            ),
        })?;
    if let Some(total) = expected
        && (bytes.len() as u64) != total
    {
        bail!(
            "download of {} is incomplete: got {} of {} bytes — retry, or check for a proxy \
             that truncates large responses",
            tarball_url,
            bytes.len(),
            total
        );
    }

    let work = std::env::temp_dir().join(format!("gng-update-{}", std::process::id()));
    std::fs::create_dir_all(&work).context("create work dir failed")?;
    let tarball_path = work.join("pkg.tgz");
    std::fs::write(&tarball_path, &bytes).context("write tarball failed")?;

    let status = std::process::Command::new("tar")
        .arg("xzf")
        .arg(&tarball_path)
        .arg("-C")
        .arg(&work)
        .status()
        .context("tar extraction failed")?;
    if !status.success() {
        bail!("tar exited with status {:?}", status);
    }

    // npm tarballs unpack into ./package/...
    let bin_name = if cfg!(target_os = "windows") {
        "gng.exe"
    } else {
        "gng"
    };
    let new_bin = work.join("package").join("bin").join(bin_name);
    if !new_bin.exists() {
        bail!(
            "gng binary not found inside npm tarball at {}",
            new_bin.display()
        );
    }

    let current_exe = std::env::current_exe().context("could not locate current exe")?;

    let stage = current_exe.with_extension("new");
    std::fs::copy(&new_bin, &stage).with_context(|| {
        format!(
            "could not stage new binary at {} — check write permission (try sudo)",
            stage.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o755))
            .context("chmod 755 failed")?;
    }

    std::fs::rename(&stage, &current_exe).with_context(|| {
        format!(
            "atomic rename → {} failed — check write permission (try sudo)",
            current_exe.display()
        )
    })?;

    let _ = std::fs::remove_dir_all(&work);

    println!("✓ Updated to gng {}", remote);
    eprintln!(
        "  Restart Claude Code (or any MCP client) to activate gng {}.",
        remote
    );

    // Re-apply hooks if they were previously installed so stale inline scripts
    // are replaced with the version shipped in the new binary.
    if hooks_were_installed() {
        if let Err(e) = crate::hooks::run(false, false) {
            eprintln!("  Warning: could not re-apply hooks: {e}");
        } else {
            println!("  Memory hooks refreshed (gng hooks).");
        }
    }

    Ok(())
}

/// GET `url`, turning any failure into a message that names what we were doing
/// and what the other end actually said.
fn fetch(url: &str, what: &str, timeout_secs: u64) -> Result<ureq::Response> {
    ureq::get(url)
        .timeout(Duration::from_secs(timeout_secs))
        .call()
        .map_err(|e| http_failure(what, url, timeout_secs, e))
}

/// Describe a failed HTTP call in terms the user can act on.
///
/// `ureq` renders a status error as "<url>: status code 404" and throws the
/// response body away — but that body is where npm explains itself ("version
/// not found") — and a transport failure buries its real cause (DNS, proxy,
/// TLS, timeout) one level down in `source()`. Both matter here: a self-update
/// that dies on a bare status code leaves nothing to try next.
fn http_failure(what: &str, url: &str, timeout_secs: u64, err: ureq::Error) -> anyhow::Error {
    match err {
        ureq::Error::Status(code, resp) => {
            let status_text = resp.status_text().to_string();
            let detail = registry_detail(&resp.into_string().unwrap_or_default());
            let mut msg = format!("could not {what} — {url} returned HTTP {code}");
            if !status_text.is_empty() {
                msg.push(' ');
                msg.push_str(&status_text);
            }
            if !detail.is_empty() {
                msg.push_str(": ");
                msg.push_str(&detail);
            }
            if let Some(hint) = status_hint(code) {
                msg.push_str("\nhint: ");
                msg.push_str(hint);
            }
            anyhow!(msg)
        }
        ureq::Error::Transport(t) => {
            let kind = t.kind();
            let timed_out = is_timeout(&t);
            let detail = t
                .message()
                .map(str::to_string)
                .or_else(|| deepest_cause(&t))
                .unwrap_or_else(|| kind.to_string());
            let mut msg = if timed_out {
                format!(
                    "could not {what} — no response from {url} within {timeout_secs}s ({detail})"
                )
            } else {
                format!("could not {what} — {url}: {kind}: {detail}")
            };
            if let Some(hint) = transport_hint(kind, timed_out) {
                msg.push_str("\nhint: ");
                msg.push_str(hint);
            }
            anyhow!(msg)
        }
    }
}

/// Pull the human-readable reason out of an npm error body.
///
/// npm answers with `{"error":"version not found"}` (sometimes `message`);
/// anything else — an HTML proxy interstitial, say — is worth showing verbatim,
/// trimmed, because it usually names the middlebox that intercepted us.
fn registry_detail(body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        return String::new();
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        // Some registry endpoints answer with a bare JSON string
        // ("version not found: 9.9.9"); showing it raw would keep the quotes.
        if let Some(text) = v.as_str() {
            let text = text.trim();
            if !text.is_empty() {
                return snippet(text);
            }
        }
        for key in ["error", "message", "reason"] {
            if let Some(text) = v.get(key).and_then(|x| x.as_str()) {
                let text = text.trim();
                if !text.is_empty() {
                    return snippet(text);
                }
            }
        }
    }
    snippet(body)
}

/// First line of `text`, capped at 200 characters (chars, not bytes — bodies
/// can be UTF-8 and slicing them by byte offset panics).
fn snippet(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default().trim();
    let mut out: String = line.chars().take(200).collect();
    if line.chars().count() > 200 {
        out.push('…');
    }
    out
}

fn status_hint(code: u16) -> Option<&'static str> {
    Some(match code {
        401 | 403 => {
            "the registry rejected the request — check ~/.npmrc auth and any HTTPS_PROXY in your environment"
        }
        404 => {
            "that package or version isn't published for this platform — see https://www.npmjs.com/package/@ganglia/cli, or reinstall with: npx @ganglia/cli@latest install --global"
        }
        408 | 429 => "npm is rate-limiting or timing out this client — wait a minute and retry",
        500..=599 => {
            "npm registry trouble on their side — check https://status.npmjs.org and retry"
        }
        _ => return None,
    })
}

fn transport_hint(kind: ureq::ErrorKind, timed_out: bool) -> Option<&'static str> {
    if timed_out {
        return Some("the connection stalled — retry, or check a slow proxy/VPN on this network");
    }
    Some(match kind {
        ureq::ErrorKind::Dns => {
            "the hostname did not resolve — check DNS and whether this machine is online"
        }
        ureq::ErrorKind::ConnectionFailed | ureq::ErrorKind::Io => {
            "could not reach the registry — check your network, firewall, or corporate TLS interception"
        }
        ureq::ErrorKind::InvalidProxyUrl
        | ureq::ErrorKind::ProxyConnect
        | ureq::ErrorKind::ProxyUnauthorized => {
            "the proxy from HTTPS_PROXY/ALL_PROXY refused the connection — check its URL and credentials"
        }
        _ => return None,
    })
}

/// True when a transport failure is really a timeout, which `ureq` reports as a
/// plain `Io` error with the deadline hidden in a nested `io::Error`.
fn is_timeout(t: &ureq::Transport) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(t);
    while let Some(e) = cur {
        if let Some(io_err) = e.downcast_ref::<io::Error>()
            && matches!(
                io_err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            )
        {
            return true;
        }
        cur = e.source();
    }
    t.message().is_some_and(|m| m.contains("timed out"))
}

/// Innermost cause in an error chain — the one that names the actual syscall or
/// TLS failure, rather than the wrapper.
fn deepest_cause(err: &dyn std::error::Error) -> Option<String> {
    let mut cur = err.source();
    let mut last = None;
    while let Some(e) = cur {
        last = Some(e.to_string());
        cur = e.source();
    }
    last
}

fn platform_pkg() -> Result<&'static str> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "cli-linux-x64",
        ("linux", "aarch64") => "cli-linux-arm64",
        ("macos", "x86_64") => "cli-darwin-x64",
        ("macos", "aarch64") => "cli-darwin-arm64",
        ("windows", "x86_64") => "cli-win32-x64",
        (os, arch) => bail!(
            "no pre-built binary for {}-{} yet; build from source or reinstall via npm",
            os,
            arch
        ),
    })
}

fn hooks_were_installed() -> bool {
    let Some(home) = dirs::home_dir() else {
        return false;
    };
    let path = home.join(".claude").join("settings.json");
    std::fs::read_to_string(path)
        .map(|s| s.contains("# ganglia-hooks"))
        .unwrap_or(false)
}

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

#[cfg(test)]
mod tests {
    use super::{is_newer, registry_detail, snippet, status_hint, transport_hint};

    #[test]
    fn registry_detail_prefers_the_npm_error_field() {
        assert_eq!(
            registry_detail(r#"{"error":"version not found: 9.9.9"}"#),
            "version not found: 9.9.9"
        );
        assert_eq!(registry_detail(r#"{"message":"Not Found"}"#), "Not Found");
        // npm's /<pkg>/<version> endpoint answers with a bare JSON string.
        assert_eq!(
            registry_detail(r#""version not found: 99.99.99""#),
            "version not found: 99.99.99"
        );
    }

    #[test]
    fn registry_detail_falls_back_to_the_raw_body() {
        assert_eq!(
            registry_detail("<html>blocked by proxy</html>"),
            "<html>blocked by proxy</html>"
        );
        assert_eq!(registry_detail("   "), "");
        assert_eq!(registry_detail(r#"{"other":"x"}"#), r#"{"other":"x"}"#);
    }

    #[test]
    fn snippet_truncates_on_char_boundaries() {
        let long = "é".repeat(300);
        let out = snippet(&long);
        assert_eq!(out.chars().count(), 201); // 200 chars + ellipsis
        assert!(out.ends_with('…'));
        assert_eq!(snippet("one\ntwo"), "one");
    }

    #[test]
    fn hints_cover_the_failures_users_actually_hit() {
        assert!(status_hint(404).unwrap().contains("published"));
        assert!(status_hint(503).unwrap().contains("status.npmjs.org"));
        assert!(status_hint(429).is_some());
        assert!(status_hint(418).is_none());
        assert!(
            transport_hint(ureq::ErrorKind::Dns, false)
                .unwrap()
                .contains("resolve")
        );
        assert!(
            transport_hint(ureq::ErrorKind::ProxyConnect, false)
                .unwrap()
                .contains("proxy")
        );
        assert!(
            transport_hint(ureq::ErrorKind::Dns, true)
                .unwrap()
                .contains("stalled")
        );
        assert!(transport_hint(ureq::ErrorKind::BadHeader, false).is_none());
    }

    #[test]
    fn version_compare() {
        assert!(is_newer("0.7.3", "0.7.4"));
        assert!(is_newer("0.7.3", "v0.8.0"));
        assert!(!is_newer("0.7.3", "0.7.3"));
        assert!(!is_newer("0.8.0", "0.7.9"));
        assert!(is_newer("0.9.8", "0.9.9"));
        assert!(!is_newer("0.10.0", "0.9.9"));
    }
}
