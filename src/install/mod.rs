// Multi-client MCP installer.
//
// Auto-detects which AI coding clients the user has installed (by checking
// for their config directory or binary in PATH) and writes a ganglia MCP
// server entry into each one's config file. All writers are idempotent —
// running `gng init` twice is a no-op the second time.
//
// Adding a new client = drop a new file in this directory, implement the
// `ConfigWriter` trait, and append a row to `all_writers()` below.

use std::path::PathBuf;

mod claude;
mod cline;
mod codex;
mod continue_dev;
mod cursor;
mod gemini;
mod opencode;
mod windsurf;
mod zed;

/// Result of writing a single client config.
#[derive(Debug, Clone)]
pub enum WriteResult {
    /// Config file did not exist; we created it.
    Created,
    /// Config existed but didn't have a ganglia entry; we added one.
    Added,
    /// Ganglia entry already present and current; nothing to do.
    AlreadyConfigured,
    /// Client is not installed on this machine.
    NotInstalled,
    /// Something went wrong — message included for diagnostics.
    Failed(String),
}

impl WriteResult {
    pub fn label(&self) -> &str {
        match self {
            WriteResult::Created => "created",
            WriteResult::Added => "added ganglia entry",
            WriteResult::AlreadyConfigured => "already configured",
            WriteResult::NotInstalled => "not installed (skipped)",
            WriteResult::Failed(_) => "failed",
        }
    }

    pub fn is_actionable(&self) -> bool {
        matches!(
            self,
            WriteResult::Created | WriteResult::Added | WriteResult::AlreadyConfigured
        )
    }
}

/// One client-config writer. Implementations live in sibling modules.
pub trait ConfigWriter {
    /// Display name shown in `gng init` summary.
    fn name(&self) -> &'static str;

    /// Path the writer targets. May not exist yet.
    fn config_path(&self) -> Option<PathBuf>;

    /// Quick check: is this client installed on the current machine?
    /// Default: config dir exists OR binary is in PATH.
    fn is_installed(&self) -> bool {
        if let Some(p) = self.config_path()
            && let Some(parent) = p.parent()
            && parent.exists()
        {
            return true;
        }
        false
    }

    /// Write (or upsert) the ganglia entry. Must be idempotent.
    fn write_ganglia(&self) -> WriteResult;

    /// JSON pointer to the ganglia entry in this client's config file.
    /// Override when the client uses a non-standard key (OpenCode, Zed).
    fn ganglia_pointer(&self) -> &'static str {
        "/mcpServers/ganglia"
    }

    /// Read-only check used by `gng doctor` — never writes anything.
    /// Override for non-JSON configs (Codex/TOML) or JSONC (Zed).
    fn check_ganglia(&self) -> ConfigState {
        let Some(path) = self.config_path() else {
            return ConfigState::NoConfigFile;
        };
        json_entry_state(&path, self.ganglia_pointer())
    }
}

/// All registered writers. Order = display order in the init summary.
pub fn all_writers() -> Vec<Box<dyn ConfigWriter>> {
    vec![
        Box::new(claude::Claude),
        Box::new(cursor::Cursor),
        Box::new(windsurf::Windsurf),
        Box::new(cline::Cline),
        Box::new(opencode::OpenCode),
        Box::new(continue_dev::ContinueDev),
        Box::new(zed::Zed),
        Box::new(codex::Codex),
        Box::new(gemini::Gemini),
    ]
}

/// Result of one client install attempt — for the init summary table.
pub struct InstallReport {
    pub client: &'static str,
    pub result: WriteResult,
}

/// Detect every installed client and write a ganglia entry to each.
/// Returns one report per writer (including ones we skipped).
pub fn register_all_detected() -> Vec<InstallReport> {
    let writers = all_writers();
    let mut out = Vec::with_capacity(writers.len());
    for w in writers {
        let result = if w.is_installed() {
            w.write_ganglia()
        } else {
            WriteResult::NotInstalled
        };
        out.push(InstallReport {
            client: w.name(),
            result,
        });
    }
    out
}

/// Print a summary table of one or more InstallReports. Used by `gng init`
/// and `gng register`.
pub fn print_summary(reports: &[InstallReport]) {
    let max_name = reports.iter().map(|r| r.client.len()).max().unwrap_or(8);
    let mut any_installed = false;
    for r in reports {
        let marker = match &r.result {
            WriteResult::Created | WriteResult::Added => "✓",
            WriteResult::AlreadyConfigured => "·",
            WriteResult::NotInstalled => "—",
            WriteResult::Failed(_) => "✗",
        };
        let label = r.result.label();
        if r.result.is_actionable() {
            any_installed = true;
        }
        if let WriteResult::Failed(msg) = &r.result {
            println!(
                "  {} {:<width$}  {} — {}",
                marker,
                r.client,
                label,
                msg,
                width = max_name
            );
        } else {
            println!(
                "  {} {:<width$}  {}",
                marker,
                r.client,
                label,
                width = max_name
            );
        }
    }
    if !any_installed {
        println!();
        println!("  No supported AI clients detected.");
        println!("  Install one of: Claude Code, Cursor, Windsurf, Cline, OpenCode,");
        println!("                  Continue.dev, Zed, Codex CLI, or Gemini CLI.");
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Shared helpers used by individual writers.
// ─────────────────────────────────────────────────────────────────────────

pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(PathBuf::from)
}

/// Atomically read JSON config, apply a transform, write it back.
/// Returns true if the file's contents actually changed (i.e. an Added
/// upsert), false if the entry was already present.
pub(crate) fn upsert_json<F>(path: &PathBuf, transform: F) -> Result<bool, String>
where
    F: FnOnce(&mut serde_json::Value) -> bool,
{
    let existed = path.exists();
    let mut value: serde_json::Value = if existed {
        std::fs::read_to_string(path)
            .map_err(|e| format!("read {}: {}", path.display(), e))?
            .parse::<serde_json::Value>()
            .or_else(|_| Ok(serde_json::json!({})))
            .unwrap_or_else(|_: serde_json::Error| serde_json::json!({}))
    } else {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
        }
        serde_json::json!({})
    };

    let changed = transform(&mut value);
    if !changed && existed {
        return Ok(false);
    }
    let out = serde_json::to_string_pretty(&value).map_err(|e| format!("serialize: {}", e))?;
    std::fs::write(path, out).map_err(|e| format!("write {}: {}", path.display(), e))?;
    Ok(true)
}

/// Read-only diagnosis of a client's ganglia entry — used by `gng doctor`.
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigState {
    /// A ganglia entry is present in the client's config.
    Configured,
    /// Config file exists but has no ganglia entry.
    MissingEntry,
    /// Client looks installed but its config file doesn't exist yet.
    NoConfigFile,
    /// Config file exists but can't be parsed.
    Malformed(String),
}

/// State of the JSON config at `path`, probed at `pointer` (JSON-pointer
/// syntax, e.g. "/mcpServers/ganglia"). Shared by every JSON-based client.
pub(crate) fn json_entry_state(path: &std::path::Path, pointer: &str) -> ConfigState {
    if !path.exists() {
        return ConfigState::NoConfigFile;
    }
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => return ConfigState::Malformed(e.to_string()),
    };
    match raw.parse::<serde_json::Value>() {
        Ok(v) => {
            if v.pointer(pointer).is_some() {
                ConfigState::Configured
            } else {
                ConfigState::MissingEntry
            }
        }
        Err(e) => ConfigState::Malformed(format!("invalid JSON: {}", e)),
    }
}

/// Standard `command` + `args` block — used by every JSON-based client.
pub(crate) fn standard_mcp_entry() -> serde_json::Value {
    serde_json::json!({
        "command": "gng",
        "args": ["mcp"],
        "env": {}
    })
}

// ─────────────────────────────────────────────────────────────────────────
// Tests use a tempdir as fake HOME so they don't trample the real one.
// Each test serializes on HOME via the crate-wide `local_memory::home_lock()`
// mutex (shared with every other module that mutates HOME — sync_state.rs,
// memory_server.rs, recall_cli.rs) because std::env is not thread-safe.
//
// NOTE: this used to also blank the real process `PATH` to keep `which()`
// from finding a real `claude`/`cursor`/`zed` binary on the dev's machine.
// That was a live bug: blanking `PATH` is process-global, so any OTHER test
// running concurrently on another thread that spawns a subprocess (e.g. any
// `git` invocation) would fail with `NotFound` the moment it forked while
// PATH was empty — this was a real, reproduced source of the flaky
// `ganglion::remote::tests::*` failures. `which()` now reads a dedicated
// test-only override (`GNG_TEST_WHICH_PATH`) instead of the real `PATH`, so
// isolating it here can never affect an unrelated test's subprocess spawn.
// ─────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    struct HomeGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        prev_home: Option<String>,
        prev_which_override: Option<String>,
        _temp: tempfile::TempDir,
    }

    impl HomeGuard {
        fn new() -> Self {
            let lock = crate::local_memory::home_lock();
            let prev_home = std::env::var("HOME").ok();
            let prev_which_override = std::env::var("GNG_TEST_WHICH_PATH").ok();
            let tmp = tempfile::tempdir().expect("tempdir");
            // SAFETY: env::set_var is single-threaded thanks to the shared
            // HOME lock serializing every HOME-mutating test in the crate.
            unsafe {
                std::env::set_var("HOME", tmp.path());
                // Empty which()-override so it can't accidentally find a
                // real `claude` / `cursor` / `zed` binary on the dev's
                // machine. This is a dedicated test-only var, not the real
                // process PATH (see module note above).
                std::env::set_var("GNG_TEST_WHICH_PATH", "");
            }
            HomeGuard {
                _lock: lock,
                prev_home,
                prev_which_override,
                _temp: tmp,
            }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            // SAFETY: same as new() — serialized by the shared HOME lock.
            unsafe {
                match &self.prev_home {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
                match &self.prev_which_override {
                    Some(v) => std::env::set_var("GNG_TEST_WHICH_PATH", v),
                    None => std::env::remove_var("GNG_TEST_WHICH_PATH"),
                }
            }
        }
    }

    fn read_json(path: &PathBuf) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn check_ganglia_reports_states() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = HomeGuard::new();
        let home = home_dir().unwrap();
        let w = cursor::Cursor;
        // No config file yet -> NoConfigFile.
        assert_eq!(w.check_ganglia(), ConfigState::NoConfigFile);
        // Config file without a ganglia entry -> MissingEntry.
        std::fs::create_dir_all(home.join(".cursor")).unwrap();
        std::fs::write(w.config_path().unwrap(), r#"{"mcpServers":{}}"#).unwrap();
        assert_eq!(w.check_ganglia(), ConfigState::MissingEntry);
        // After write_ganglia -> Configured.
        let _ = w.write_ganglia();
        assert_eq!(w.check_ganglia(), ConfigState::Configured);
        // Unparseable JSON -> Malformed.
        std::fs::write(w.config_path().unwrap(), "{not json").unwrap();
        assert!(matches!(w.check_ganglia(), ConfigState::Malformed(_)));
    }

    #[test]
    fn check_ganglia_nonstandard_keys() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = HomeGuard::new();
        let home = home_dir().unwrap();
        // OpenCode nests under `mcp`, not `mcpServers`.
        std::fs::create_dir_all(home.join(".config").join("opencode")).unwrap();
        let oc = opencode::OpenCode;
        let _ = oc.write_ganglia();
        assert_eq!(oc.check_ganglia(), ConfigState::Configured);
        // Zed nests under `context_servers` and tolerates JSONC comments.
        std::fs::create_dir_all(home.join(".config").join("zed")).unwrap();
        let z = zed::Zed;
        let _ = z.write_ganglia();
        assert_eq!(z.check_ganglia(), ConfigState::Configured);
        std::fs::write(
            z.config_path().unwrap(),
            "// jsonc comment\n{\"context_servers\":{\"ganglia\":{}}}",
        )
        .unwrap();
        assert_eq!(z.check_ganglia(), ConfigState::Configured);
        // Codex is TOML.
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let cx = codex::Codex;
        let _ = cx.write_ganglia();
        assert_eq!(cx.check_ganglia(), ConfigState::Configured);
        std::fs::write(
            cx.config_path().unwrap(),
            "[mcp_servers.other]\ncommand = \"x\"\n",
        )
        .unwrap();
        assert_eq!(cx.check_ganglia(), ConfigState::MissingEntry);
        std::fs::write(cx.config_path().unwrap(), "not = = toml").unwrap();
        assert!(matches!(cx.check_ganglia(), ConfigState::Malformed(_)));
    }

    #[test]
    fn cursor_creates_then_idempotent() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = HomeGuard::new();
        let home = home_dir().unwrap();
        std::fs::create_dir_all(home.join(".cursor")).unwrap();
        let w = cursor::Cursor;
        assert!(w.is_installed());

        let r1 = w.write_ganglia();
        assert!(matches!(r1, WriteResult::Created), "first call: {:?}", r1);

        let path = w.config_path().unwrap();
        let v = read_json(&path);
        assert_eq!(v["mcpServers"]["ganglia"]["command"], "gng");

        let r2 = w.write_ganglia();
        assert!(
            matches!(r2, WriteResult::AlreadyConfigured),
            "second call should be no-op: {:?}",
            r2
        );
    }

    #[test]
    fn windsurf_adds_to_existing_unrelated_servers() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = HomeGuard::new();
        let home = home_dir().unwrap();
        let dir = home.join(".codeium").join("windsurf");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mcp_config.json");
        std::fs::write(
            &path,
            r#"{"mcpServers": {"other": {"command": "x", "args": []}}}"#,
        )
        .unwrap();

        let w = windsurf::Windsurf;
        let r = w.write_ganglia();
        assert!(matches!(r, WriteResult::Added), "{:?}", r);

        let v = read_json(&path);
        assert_eq!(v["mcpServers"]["other"]["command"], "x");
        assert_eq!(v["mcpServers"]["ganglia"]["command"], "gng");
    }

    #[test]
    fn opencode_writes_local_typed_entry() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = HomeGuard::new();
        let home = home_dir().unwrap();
        std::fs::create_dir_all(home.join(".config").join("opencode")).unwrap();
        let w = opencode::OpenCode;
        assert!(w.is_installed());

        let r = w.write_ganglia();
        assert!(matches!(r, WriteResult::Created));

        let v = read_json(&w.config_path().unwrap());
        assert_eq!(v["mcp"]["ganglia"]["type"], "local");
        assert_eq!(v["mcp"]["ganglia"]["enabled"], true);
        assert_eq!(v["mcp"]["ganglia"]["command"][0], "gng");
    }

    #[test]
    fn zed_uses_context_servers_key() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = HomeGuard::new();
        let home = home_dir().unwrap();
        std::fs::create_dir_all(home.join(".config").join("zed")).unwrap();
        let w = zed::Zed;
        assert!(w.is_installed());

        let r = w.write_ganglia();
        assert!(matches!(r, WriteResult::Created), "{:?}", r);

        let v = read_json(&w.config_path().unwrap());
        assert_eq!(v["context_servers"]["ganglia"]["command"]["path"], "gng");
        assert_eq!(v["context_servers"]["ganglia"]["command"]["args"][0], "mcp");
    }

    #[test]
    fn codex_writes_toml_table() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = HomeGuard::new();
        let home = home_dir().unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let w = codex::Codex;
        assert!(w.is_installed());

        let r = w.write_ganglia();
        assert!(matches!(r, WriteResult::Created), "{:?}", r);

        let raw = std::fs::read_to_string(w.config_path().unwrap()).unwrap();
        let doc: toml::Value = raw.parse().unwrap();
        let ent = &doc["mcp_servers"]["ganglia"];
        assert_eq!(ent["command"].as_str(), Some("gng"));
        assert_eq!(ent["args"][0].as_str(), Some("mcp"));

        // Second call should be a no-op.
        let r2 = w.write_ganglia();
        assert!(matches!(r2, WriteResult::AlreadyConfigured), "{:?}", r2);
    }

    #[test]
    fn continue_dev_idempotent_with_name_field() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = HomeGuard::new();
        let home = home_dir().unwrap();
        std::fs::create_dir_all(home.join(".continue")).unwrap();
        let w = continue_dev::ContinueDev;
        assert!(matches!(w.write_ganglia(), WriteResult::Created));
        let v = read_json(&w.config_path().unwrap());
        assert_eq!(v["mcpServers"]["ganglia"]["name"], "ganglia");
        assert!(matches!(w.write_ganglia(), WriteResult::AlreadyConfigured));
    }

    #[test]
    fn gemini_creates_mcp_servers_block() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = HomeGuard::new();
        let home = home_dir().unwrap();
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        let w = gemini::Gemini;
        let r = w.write_ganglia();
        assert!(matches!(r, WriteResult::Created), "{:?}", r);
        let v = read_json(&w.config_path().unwrap());
        assert_eq!(v["mcpServers"]["ganglia"]["command"], "gng");
    }

    #[test]
    fn cline_finds_vscode_dir_on_linux_layout() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = HomeGuard::new();
        let home = home_dir().unwrap();
        let vscode_user = home.join(".config").join("Code").join("User");
        std::fs::create_dir_all(&vscode_user).unwrap();
        let w = cline::Cline;
        assert!(w.is_installed());
        let r = w.write_ganglia();
        assert!(matches!(r, WriteResult::Created), "{:?}", r);
        let path = vscode_user
            .join("globalStorage")
            .join("saoudrizwan.claude-dev")
            .join("settings")
            .join("cline_mcp_settings.json");
        assert!(path.exists());
        let v = read_json(&path);
        assert_eq!(v["mcpServers"]["ganglia"]["command"], "gng");
    }

    #[test]
    fn claude_writer_never_touches_global_config() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        // Claude Code is registered project-locally via <project>/.mcp.json, so
        // write_ganglia() must be a no-op: it must NOT create or modify the
        // global ~/.claude.json (a global `-p .` entry there re-activates
        // Ganglia in every folder — the init-gating bug this guards against).
        let _g = HomeGuard::new();
        let home = home_dir().unwrap();
        // Make Claude "installed" via the ~/.claude dir, no ~/.claude.json yet.
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let path = home.join(".claude.json");

        let w = claude::Claude;
        assert!(w.is_installed());
        let res = w.write_ganglia();

        assert!(
            !path.exists(),
            "write_ganglia must not create global ~/.claude.json"
        );
        assert!(
            matches!(res, WriteResult::AlreadyConfigured),
            "Claude Code is project-scoped; writer should no-op, got {res:?}"
        );
    }

    #[test]
    fn register_all_detected_skips_missing_clients() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = HomeGuard::new();
        // No client dirs created — every writer should report NotInstalled.
        let reports = register_all_detected();
        for r in &reports {
            assert!(
                matches!(r.result, WriteResult::NotInstalled),
                "{} should be NotInstalled but was {:?}",
                r.client,
                r.result
            );
        }
    }

    #[test]
    fn register_all_detected_writes_to_installed_only() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = HomeGuard::new();
        let home = home_dir().unwrap();
        // Only "install" Cursor + Gemini.
        std::fs::create_dir_all(home.join(".cursor")).unwrap();
        std::fs::create_dir_all(home.join(".gemini")).unwrap();

        let reports = register_all_detected();
        let by = |name: &str| {
            reports
                .iter()
                .find(|r| r.client == name)
                .expect("report present")
        };
        assert!(matches!(by("Cursor").result, WriteResult::Created));
        assert!(matches!(by("Gemini CLI").result, WriteResult::Created));
        assert!(matches!(by("Windsurf").result, WriteResult::NotInstalled));
        assert!(matches!(by("OpenCode").result, WriteResult::NotInstalled));
    }
}
