// Codex CLI writer — ~/.codex/config.toml
//
// OpenAI's Codex CLI uses TOML for its config. MCP servers live under
// `[mcp_servers.<name>]` tables:
//
// [mcp_servers.ganglia]
// command = "gng"
// args = ["mcp"]
//
// We use the `toml` crate to read/edit/write — same Value-tree pattern as
// serde_json — so existing tables and comments-adjacent layout survive a
// round-trip as best the crate can manage. Round-trip stability isn't
// perfect (toml's serializer reorders keys), so we only rewrite when the
// ganglia entry actually changed.

use std::path::PathBuf;

use super::{ConfigWriter, WriteResult, home_dir};

pub struct Codex;

impl ConfigWriter for Codex {
    fn name(&self) -> &'static str {
        "Codex CLI"
    }

    fn config_path(&self) -> Option<PathBuf> {
        home_dir().map(|h| h.join(".codex").join("config.toml"))
    }

    fn is_installed(&self) -> bool {
        let Some(home) = home_dir() else {
            return false;
        };
        home.join(".codex").is_dir() || which("codex")
    }

    /// Codex config is TOML, not JSON — probe [mcp_servers.ganglia] directly.
    fn check_ganglia(&self) -> super::ConfigState {
        use super::ConfigState;
        let Some(path) = self.config_path() else {
            return ConfigState::NoConfigFile;
        };
        if !path.exists() {
            return ConfigState::NoConfigFile;
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => return ConfigState::Malformed(e.to_string()),
        };
        match raw.parse::<toml::Value>() {
            Ok(doc) => {
                if doc
                    .get("mcp_servers")
                    .and_then(|t| t.get("ganglia"))
                    .is_some()
                {
                    ConfigState::Configured
                } else {
                    ConfigState::MissingEntry
                }
            }
            Err(e) => ConfigState::Malformed(format!("invalid TOML: {}", e)),
        }
    }

    fn write_ganglia(&self) -> WriteResult {
        let Some(path) = self.config_path() else {
            return WriteResult::Failed("HOME not set".into());
        };

        let existed = path.exists();
        let mut doc: toml::Value = if existed {
            let raw = match std::fs::read_to_string(&path) {
                Ok(s) => s,
                Err(e) => return WriteResult::Failed(format!("read: {}", e)),
            };
            match raw.parse::<toml::Value>() {
                Ok(v) => v,
                Err(e) => return WriteResult::Failed(format!("parse: {}", e)),
            }
        } else {
            if let Some(parent) = path.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                return WriteResult::Failed(format!("mkdir: {}", e));
            }
            toml::Value::Table(toml::value::Table::new())
        };

        let table = match doc.as_table_mut() {
            Some(t) => t,
            None => {
                return WriteResult::Failed("root is not a TOML table".into());
            }
        };

        // Ensure [mcp_servers] exists.
        let servers = table
            .entry("mcp_servers".to_string())
            .or_insert_with(|| toml::Value::Table(toml::value::Table::new()));
        let servers_tbl = match servers.as_table_mut() {
            Some(t) => t,
            None => {
                *servers = toml::Value::Table(toml::value::Table::new());
                servers.as_table_mut().unwrap()
            }
        };

        // Desired [mcp_servers.ganglia] entry.
        let mut desired = toml::value::Table::new();
        desired.insert(
            "command".to_string(),
            toml::Value::String("gng".to_string()),
        );
        desired.insert(
            "args".to_string(),
            toml::Value::Array(vec![toml::Value::String("mcp".to_string())]),
        );
        let desired_v = toml::Value::Table(desired);

        let was_present = servers_tbl.contains_key("ganglia");
        if servers_tbl.get("ganglia") == Some(&desired_v) {
            return WriteResult::AlreadyConfigured;
        }
        servers_tbl.insert("ganglia".to_string(), desired_v);

        let out = match toml::to_string_pretty(&doc) {
            Ok(s) => s,
            Err(e) => return WriteResult::Failed(format!("serialize: {}", e)),
        };
        if let Err(e) = std::fs::write(&path, out) {
            return WriteResult::Failed(format!("write: {}", e));
        }

        match (existed, was_present) {
            (false, _) => WriteResult::Created,
            (true, true) => WriteResult::Added,
            (true, false) => WriteResult::Added,
        }
    }
}

fn which(bin: &str) -> bool {
    // Test-only override — see install::claude::which() for why this
    // exists instead of blanking the real process PATH.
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
