// Zed writer — ~/.config/zed/settings.json
//
// Zed names MCP servers under `context_servers` (not mcpServers). Schema:
//
// {
//   "context_servers": {
//     "ganglia": {
//       "command": {
//         "path": "gng",
//         "args": ["mcp"],
//         "env": {}
//       },
//       "settings": {}
//     }
//   }
// }
//
// Zed's settings.json is technically JSON-with-comments (JSONC). serde_json
// rejects // comments, so if parsing fails we fall back to a fresh object
// — which would clobber the user's settings. To avoid that risk: only
// write if the file parses cleanly or doesn't exist yet.

use std::path::PathBuf;

use super::{ConfigWriter, WriteResult, home_dir};

pub struct Zed;

impl ConfigWriter for Zed {
    fn name(&self) -> &'static str {
        "Zed"
    }

    fn config_path(&self) -> Option<PathBuf> {
        home_dir().map(|h| h.join(".config").join("zed").join("settings.json"))
    }

    fn is_installed(&self) -> bool {
        let Some(home) = home_dir() else {
            return false;
        };
        home.join(".config").join("zed").is_dir() || which("zed")
    }

    fn ganglia_pointer(&self) -> &'static str {
        "/context_servers/ganglia"
    }

    /// Zed's settings.json is JSONC — serde_json rejects // comments. Fall
    /// back to a substring probe so a commented config isn't reported broken.
    fn check_ganglia(&self) -> super::ConfigState {
        use super::ConfigState;
        let Some(path) = self.config_path() else {
            return ConfigState::NoConfigFile;
        };
        let state = super::json_entry_state(&path, self.ganglia_pointer());
        if let ConfigState::Malformed(_) = state
            && let Ok(raw) = std::fs::read_to_string(&path)
        {
            if raw.contains("ganglia") {
                return ConfigState::Configured;
            }
            return ConfigState::MissingEntry;
        }
        state
    }

    fn write_ganglia(&self) -> WriteResult {
        let Some(path) = self.config_path() else {
            return WriteResult::Failed("HOME not set".into());
        };
        let existed = path.exists();

        // Read or initialize. If existing JSON has // comments, bail rather
        // than overwriting the user's hand-edited config.
        let mut value: serde_json::Value = if existed {
            let raw = match std::fs::read_to_string(&path) {
                Ok(s) => s,
                Err(e) => return WriteResult::Failed(format!("read: {}", e)),
            };
            match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(_) => {
                    return WriteResult::Failed(
                        "settings.json contains comments — edit manually".into(),
                    );
                }
            }
        } else {
            if let Some(parent) = path.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                return WriteResult::Failed(format!("mkdir: {}", e));
            }
            serde_json::json!({})
        };

        let obj = match value.as_object_mut() {
            Some(o) => o,
            None => {
                value = serde_json::json!({});
                value.as_object_mut().unwrap()
            }
        };
        let servers = obj
            .entry("context_servers")
            .or_insert_with(|| serde_json::json!({}));
        let servers_obj = match servers.as_object_mut() {
            Some(o) => o,
            None => {
                *servers = serde_json::json!({});
                servers.as_object_mut().unwrap()
            }
        };

        let desired = serde_json::json!({
            "command": {
                "path": "gng",
                "args": ["mcp"],
                "env": {}
            },
            "settings": {}
        });

        if servers_obj.get("ganglia") == Some(&desired) {
            return WriteResult::AlreadyConfigured;
        }
        let was_present = servers_obj.contains_key("ganglia");
        servers_obj.insert("ganglia".to_string(), desired);

        let out = match serde_json::to_string_pretty(&value) {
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
