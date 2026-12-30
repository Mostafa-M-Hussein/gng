// Claude Code writer.
//
// Claude Code is registered PROJECT-LOCALLY, never globally: `gng init` writes
// a `ganglia` entry to <project>/.mcp.json (see run_init in main.rs). We do NOT
// write ~/.claude.json or ~/.claude/settings.json, because a global `-p .` entry
// there makes Ganglia's tools + hooks activate in every folder (~ and unrelated
// repos) — the opposite of init-gating. So write_ganglia() is a deliberate
// no-op; this struct exists only for detection/reporting (is_installed,
// config_path, check_ganglia) in `gng doctor` and the init summary.

use std::path::PathBuf;

use super::{ConfigWriter, WriteResult, home_dir};

pub struct Claude;

impl ConfigWriter for Claude {
    fn name(&self) -> &'static str {
        "Claude Code"
    }

    fn config_path(&self) -> Option<PathBuf> {
        home_dir().map(|h| h.join(".claude.json"))
    }

    fn is_installed(&self) -> bool {
        let Some(home) = home_dir() else {
            return false;
        };
        // ~/.claude.json exists OR ~/.claude/ directory exists OR `claude` binary in PATH.
        home.join(".claude.json").exists() || home.join(".claude").is_dir() || which("claude")
    }

    fn write_ganglia(&self) -> WriteResult {
        // Deliberate no-op — Claude Code is registered project-locally via
        // <project>/.mcp.json (written by `gng init`), NOT globally. Writing a
        // global `-p .` entry to ~/.claude.json / ~/.claude/settings.json is the
        // bug that made Ganglia's tools + hooks fire in every folder. The init
        // summary reports Claude Code as project-scoped rather than "written".
        WriteResult::AlreadyConfigured
    }
}

/// Tiny `which` — checks $PATH directories for a binary.
fn which(bin: &str) -> bool {
    // Test-only override: lets install::mod's tests isolate `which()` from
    // the real machine PATH without ever touching the process's actual
    // PATH (which other, unrelated tests may depend on to spawn subprocesses
    // concurrently — see install::mod's HomeGuard for the incident this
    // avoids).
    #[cfg(test)]
    if let Ok(path) = std::env::var("GNG_TEST_WHICH_PATH") {
        return path
            .split(':')
            .any(|dir| !dir.is_empty() && std::path::Path::new(dir).join(bin).exists());
    }
    let Ok(path) = std::env::var("PATH") else {
        return false;
    };
    for dir in path.split(':') {
        if std::path::Path::new(dir).join(bin).exists() {
            return true;
        }
    }
    false
}
