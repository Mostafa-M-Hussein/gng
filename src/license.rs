use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

// Pro-gated MCP tools. Mirror of PRO_FEATURES in api/src/routes/license.ts — keep in sync.
pub const PRO_TOOLS: &[&str] = &[
    "code_memory",
    "code_smart_read",
    "code_smart_grep",
    "code_smart_diff",
    "code_smart_context",
    "code_knowledge",
    "deliberation_start",
    "deliberation_opinion",
    "deliberation_status",
    "deliberation_result",
    "code_patterns",
    "code_rules",
];

/// Whether Pro-tier gating is actively enforced.
///
/// Default OFF: every tier (including Free) gets full access — the "free for
/// now" posture. Flip enforcement on later (the monetization trigger) by setting
/// `GL_ENFORCE_LICENSE=1`. Until then all PRO_TOOLS gates are inert and every
/// user has the full toolset.
pub fn enforcement_enabled() -> bool {
    match std::env::var("GL_ENFORCE_LICENSE") {
        Ok(v) => matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "on"),
        Err(_) => false,
    }
}

const CACHE_TTL_SECS: u64 = 86_400; // 24 hours
const OFFLINE_GRACE_SECS: u64 = 604_800; // 7 days
const CACHE_MAGIC: &[u8; 4] = b"CG\x01\x00";

// Obfuscated so `strings` on the binary doesn't leak the endpoint.
fn validate_url() -> String {
    obfstr::obfstr!("https://api.ganglia.dev/license/validate").to_owned()
}

fn status_url() -> String {
    obfstr::obfstr!("https://api.ganglia.dev/license/status").to_owned()
}

/// Persist the `GANGLIA_REF` channel tag to `~/.gng/ref` at install time
/// (first write wins). The license-validate that reads the tag runs later in a
/// separate process, so capturing it here — during `gng install`, in the shell
/// that set `GANGLIA_REF=hn` — is what makes the npm/npx install path
/// attributable, mirroring `install.sh --ref` on the curl path.
pub fn persist_install_ref_from_env() {
    let Ok(v) = std::env::var("GANGLIA_REF") else {
        return;
    };
    let v = v.trim();
    if v.is_empty() {
        return;
    }
    let tag: String = v.chars().take(60).collect();
    if let Some(home) = dirs::home_dir() {
        let path = home.join(".gng").join("ref");
        if !path.exists() {
            let _ = std::fs::create_dir_all(home.join(".gng"));
            let _ = std::fs::write(&path, format!("{tag}\n"));
        }
    }
}

/// Install-time channel tag for funnel attribution. Written once by the
/// installer (`install.sh --ref <tag>` / `GANGLIA_REF`) to `~/.gng/ref`;
/// sent as `?ref=` on validate heartbeats. The server keeps the first value
/// it sees per device, so resending is harmless.
fn install_ref() -> Option<String> {
    if let Ok(v) = std::env::var("GANGLIA_REF") {
        let v = v.trim();
        if !v.is_empty() {
            let tag: String = v.chars().take(60).collect();
            // Persist so the tag survives past the install-time env (e.g.
            // GANGLIA_REF=hn npx @ganglia/cli install). First write wins.
            if let Some(home) = dirs::home_dir() {
                let dir = home.join(".gng");
                let path = dir.join("ref");
                if !path.exists() {
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = std::fs::write(&path, format!("{tag}\n"));
                }
            }
            return Some(tag);
        }
    }
    let path = dirs::home_dir()?.join(".gng").join("ref");
    let raw = std::fs::read_to_string(path).ok()?;
    let v = raw.lines().next().unwrap_or("").trim().to_string();
    if v.is_empty() {
        None
    } else {
        Some(v.chars().take(60).collect())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct UsageStatus {
    pub valid: bool,
    #[serde(default)]
    pub tier: String,
    #[serde(default)]
    pub tokens_used: u64,
    #[serde(default)]
    pub quota: u64,
    #[serde(default)]
    pub remaining: u64,
    #[serde(default)]
    pub over_quota: bool,
    #[serde(default)]
    pub period_start: Option<String>,
    #[serde(default)]
    pub period_end: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
}

pub async fn fetch_status(key: &str) -> Result<UsageStatus, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .user_agent(concat!("gng/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())?;

    let resp = client
        .get(status_url())
        .query(&[("key", key)])
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if !resp.status().is_success() {
        return Err(format!("server returned {}", resp.status()));
    }

    resp.json::<UsageStatus>().await.map_err(|e| e.to_string())
}

// Not a real secret: only blocks trivial tampering with the local cache.
// Tier enforcement is server-side.
fn cache_secret() -> [u8; 32] {
    let s: String =
        obfstr::obfstr!("ganglia-license-cache-v1-do-not-rely-on-this-for-real-security").into();
    *blake3::hash(s.as_bytes()).as_bytes()
}

/// 12-char fingerprint shown in CLI output; matches the dashboard Devices list.
pub fn machine_fingerprint_short() -> String {
    let full = machine_fingerprint();
    full.chars().take(12).collect()
}

pub(crate) fn machine_fingerprint() -> String {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let host = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_owned())
        })
        .unwrap_or_default();
    format!("{user}@{host}")
}

fn cache_key() -> Key {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&cache_secret());
    hasher.update(machine_fingerprint().as_bytes());
    let digest = hasher.finalize();
    *Key::from_slice(digest.as_bytes())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Free,
    Pro,
    Team,
}

impl Tier {
    #[allow(dead_code)] // Licensing gate; used in tests, wired into feature guards in a follow-up.
    pub fn is_pro(&self) -> bool {
        matches!(self, Tier::Pro | Tier::Team)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LicenseCache {
    pub key: String,
    pub tier: Tier,
    pub status: String,
    pub cached_at: u64, // unix timestamp
    // Populated from /license/validate; empty on older cached activations.
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub over_quota: bool,
}

impl LicenseCache {
    fn cache_path() -> Option<PathBuf> {
        dirs::home_dir().map(|h| h.join(".gng").join("axon.bin"))
    }

    fn legacy_license_bin_path() -> Option<PathBuf> {
        dirs::home_dir().map(|h| h.join(".gng").join("license.bin"))
    }

    fn legacy_plain_path() -> Option<PathBuf> {
        dirs::home_dir().map(|h| h.join(".gng").join("license.json"))
    }

    pub fn load() -> Self {
        if let Some(path) = Self::cache_path()
            && let Ok(blob) = std::fs::read(&path)
            && let Some(cache) = Self::decrypt(&blob)
        {
            return cache;
        }

        // Migrate license.bin → axon.bin once, then delete old file.
        if let Some(old) = Self::legacy_license_bin_path()
            && let Ok(blob) = std::fs::read(&old)
            && let Some(cache) = Self::decrypt(&blob)
        {
            cache.save();
            let _ = std::fs::remove_file(&old);
            return cache;
        }

        // Migrate legacy plain JSON once, then delete.
        if let Some(legacy) = Self::legacy_plain_path()
            && let Ok(data) = std::fs::read_to_string(&legacy)
            && let Ok(cache) = serde_json::from_str::<Self>(&data)
        {
            let _ = std::fs::remove_file(&legacy);
            cache.save();
            return cache;
        }

        Self::free()
    }

    pub fn free() -> Self {
        Self {
            key: String::new(),
            tier: Tier::Free,
            status: "free".to_string(),
            cached_at: 0,
            email: String::new(),
            over_quota: false,
        }
    }

    pub fn is_free(&self) -> bool {
        self.tier == Tier::Free
    }

    pub fn is_authenticated(&self) -> bool {
        !self.key.is_empty()
    }

    pub fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    pub fn needs_revalidation(&self) -> bool {
        // Daily heartbeat for both free and paid — server uses it to
        // refresh device fingerprint + last_seen.
        Self::now_secs().saturating_sub(self.cached_at) > CACHE_TTL_SECS
    }

    pub fn is_within_grace(&self) -> bool {
        Self::now_secs().saturating_sub(self.cached_at) <= OFFLINE_GRACE_SECS
    }

    pub async fn revalidate(&mut self) {
        if self.key.is_empty() {
            return;
        }
        // Fingerprint lets the server attribute the heartbeat to a device.
        let fp = machine_fingerprint();
        // Install-time channel tag rides along for funnel attribution;
        // the server keeps the first value per device.
        let mut query: Vec<(&str, String)> =
            vec![("key", self.key.clone()), ("device", fp.clone())];
        if let Some(r) = install_ref() {
            query.push(("ref", r));
        }
        let resp = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap()
            .get(validate_url())
            .query(&query)
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => {
                if !self.is_within_grace() {
                    eprintln!(
                        "[ganglia] License server unreachable and grace period expired. Downgrading to Free."
                    );
                    *self = Self::free();
                }
                return;
            }
        };

        if resp.status() == 426 {
            eprintln!();
            eprintln!("[ganglia] This version of gng is no longer supported.");
            eprintln!("  Update with: npm install -g @ganglia/cli");
            eprintln!("  Or:          npx -y -p @ganglia/cli gng mcp -p .");
            eprintln!();
            std::process::exit(1);
        }

        let Ok(resp) = resp.error_for_status() else {
            return;
        };

        let Ok(body) = resp.json::<serde_json::Value>().await else {
            return;
        };

        let valid = body.get("valid").and_then(|v| v.as_bool()).unwrap_or(false);
        if !valid {
            eprintln!("[ganglia] License invalid or cancelled. Downgrading to Free.");
            *self = Self::free();
            self.save();
            return;
        }

        // Server tells us whether THIS device is still in the active list.
        // Default true so older servers without the field don't lock users out.
        let device_active = body
            .get("device_active")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if !device_active {
            eprintln!(
                "[ganglia] This device was revoked from the dashboard. Run `gng login` to re-activate."
            );
            *self = Self::free();
            self.save();
            return;
        }

        let tier_str = body.get("tier").and_then(|v| v.as_str()).unwrap_or("free");
        self.tier = match tier_str {
            "pro" => Tier::Pro,
            "team" => Tier::Team,
            _ => Tier::Free,
        };
        self.status = "active".to_string();
        self.cached_at = Self::now_secs();
        if let Some(e) = body.get("email").and_then(|v| v.as_str()) {
            self.email = e.to_string();
        }
        if let Some(oq) = body.get("over_quota").and_then(|v| v.as_bool()) {
            self.over_quota = oq;
        }
        self.save();
    }

    pub fn save(&self) {
        let Some(path) = Self::cache_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(plaintext) = serde_json::to_vec(self) else {
            return;
        };
        let Some(blob) = Self::encrypt(&plaintext) else {
            return;
        };
        let _ = std::fs::write(&path, blob);
    }

    /// Wipe the cached license. Used by `gng logout`.
    pub fn clear() {
        if let Some(path) = Self::cache_path() {
            let _ = std::fs::remove_file(&path);
        }
        if let Some(legacy) = Self::legacy_plain_path() {
            let _ = std::fs::remove_file(&legacy);
        }
    }

    /// Optimistic local state after `gng login`. Real tier comes from `revalidate()`.
    pub fn from_key(key: String, tier: Tier) -> Self {
        Self {
            key,
            tier,
            status: "active".to_string(),
            cached_at: Self::now_secs(),
            email: String::new(),
            over_quota: false,
        }
    }

    fn encrypt(plaintext: &[u8]) -> Option<Vec<u8>> {
        let cipher = ChaCha20Poly1305::new(&cache_key());
        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ciphertext = cipher.encrypt(nonce, plaintext).ok()?;

        // Layout: magic(4) | nonce(12) | ciphertext(+tag)
        let mut out = Vec::with_capacity(4 + 12 + ciphertext.len());
        out.extend_from_slice(CACHE_MAGIC);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Some(out)
    }

    fn decrypt(blob: &[u8]) -> Option<Self> {
        if blob.len() < 4 + 12 + 16 {
            return None;
        }
        if &blob[..4] != CACHE_MAGIC {
            return None;
        }
        let nonce = Nonce::from_slice(&blob[4..16]);
        let cipher = ChaCha20Poly1305::new(&cache_key());
        let plaintext = cipher.decrypt(nonce, &blob[16..]).ok()?;
        serde_json::from_slice(&plaintext).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Tier ──────────────────────────────────────────────────────────────────

    #[test]
    fn pro_tools_mirrors_server_pro_features() {
        // Must stay in sync with PRO_FEATURES in api/src/routes/license.ts
        assert_eq!(PRO_TOOLS.len(), 12);
        for t in [
            "code_memory",
            "code_smart_read",
            "code_smart_grep",
            "code_smart_diff",
            "code_smart_context",
            "code_knowledge",
            "deliberation_start",
            "deliberation_opinion",
            "deliberation_status",
            "deliberation_result",
            "code_patterns",
            "code_rules",
        ] {
            assert!(PRO_TOOLS.contains(&t), "missing pro tool: {t}");
        }
    }

    #[test]
    fn enforcement_off_by_default_on_when_flagged() {
        unsafe { std::env::remove_var("GL_ENFORCE_LICENSE") };
        assert!(
            !enforcement_enabled(),
            "Pro gating must be OFF by default (free for now)"
        );
        unsafe { std::env::set_var("GL_ENFORCE_LICENSE", "1") };
        assert!(
            enforcement_enabled(),
            "GL_ENFORCE_LICENSE=1 must flip enforcement on (the trigger)"
        );
        unsafe { std::env::remove_var("GL_ENFORCE_LICENSE") };
    }

    #[test]
    fn tier_free_is_not_pro() {
        assert!(!Tier::Free.is_pro());
    }

    #[test]
    fn tier_pro_is_pro() {
        assert!(Tier::Pro.is_pro());
    }

    #[test]
    fn tier_team_is_pro() {
        assert!(Tier::Team.is_pro());
    }

    #[test]
    fn tier_serde_roundtrip_free() {
        let json = serde_json::to_string(&Tier::Free).unwrap();
        assert_eq!(json, "\"free\"");
        let back: Tier = serde_json::from_str(&json).unwrap();
        assert_eq!(back, Tier::Free);
    }

    #[test]
    fn tier_serde_roundtrip_pro() {
        let json = serde_json::to_string(&Tier::Pro).unwrap();
        assert_eq!(json, "\"pro\"");
        let back: Tier = serde_json::from_str(&json).unwrap();
        assert_eq!(back, Tier::Pro);
    }

    #[test]
    fn tier_serde_roundtrip_team() {
        let json = serde_json::to_string(&Tier::Team).unwrap();
        assert_eq!(json, "\"team\"");
        let back: Tier = serde_json::from_str(&json).unwrap();
        assert_eq!(back, Tier::Team);
    }

    // ── machine_fingerprint ───────────────────────────────────────────────────

    #[test]
    fn machine_fingerprint_is_nonempty() {
        let fp = machine_fingerprint();
        assert!(!fp.is_empty());
    }

    #[test]
    fn machine_fingerprint_contains_at_sign() {
        // Format is "user@host" — may be "unknown@" but always has @.
        let fp = machine_fingerprint();
        assert!(fp.contains('@'), "expected 'user@host' format, got: {}", fp);
    }

    #[test]
    fn machine_fingerprint_short_is_at_most_12_chars() {
        let short = machine_fingerprint_short();
        assert!(
            short.chars().count() <= 12,
            "got {} chars: {:?}",
            short.chars().count(),
            short
        );
    }

    #[test]
    fn machine_fingerprint_short_is_prefix_of_full() {
        let full = machine_fingerprint();
        let short = machine_fingerprint_short();
        assert!(
            full.starts_with(&short),
            "full={:?} short={:?}",
            full,
            short
        );
    }

    // ── LicenseCache::free ────────────────────────────────────────────────────

    #[test]
    fn license_cache_free_has_free_tier() {
        let cache = LicenseCache::free();
        assert_eq!(cache.tier, Tier::Free);
        assert!(cache.is_free());
        assert!(!cache.tier.is_pro());
    }

    #[test]
    fn license_cache_free_has_empty_key() {
        let cache = LicenseCache::free();
        assert!(cache.key.is_empty());
    }

    #[test]
    fn license_cache_free_cached_at_zero() {
        // cached_at=0 means it always needs revalidation.
        let cache = LicenseCache::free();
        assert_eq!(cache.cached_at, 0);
    }
}
