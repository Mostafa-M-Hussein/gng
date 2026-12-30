// Gemini CLI writer — ~/.gemini/settings.json
//
// Google's Gemini CLI uses `mcpServers` keyed by name:
//
// {
//   "mcpServers": {
//     "ganglia": {
//       "command": "gng",
//       "args": ["mcp"]
//     }
//   }
// }

use std::path::PathBuf;

use super::{ConfigWriter, WriteResult, home_dir, standard_mcp_entry, upsert_json};

pub struct Gemini;

impl ConfigWriter for Gemini {
    fn name(&self) -> &'static str {
        "Gemini CLI"
    }

    fn config_path(&self) -> Option<PathBuf> {
        home_dir().map(|h| h.join(".gemini").join("settings.json"))
    }

    fn is_installed(&self) -> bool {
        let Some(home) = home_dir() else {
            return false;
        };
        home.join(".gemini").is_dir() || which("gemini")
    }

    fn write_ganglia(&self) -> WriteResult {
        let Some(path) = self.config_path() else {
            return WriteResult::Failed("HOME not set".into());
        };
        let existed = path.exists();
        let mut entry_was_present = false;

        let res = upsert_json(&path, |v| {
            let obj = match v.as_object_mut() {
                Some(o) => o,
                None => {
                    *v = serde_json::json!({});
                    v.as_object_mut().unwrap()
                }
            };
            let servers = obj
                .entry("mcpServers")
                .or_insert_with(|| serde_json::json!({}));
            let servers_obj = match servers.as_object_mut() {
                Some(o) => o,
                None => {
                    *servers = serde_json::json!({});
                    servers.as_object_mut().unwrap()
                }
            };
            let desired = standard_mcp_entry();
            if servers_obj.get("ganglia") == Some(&desired) {
                return false;
            }
            entry_was_present = servers_obj.contains_key("ganglia");
            servers_obj.insert("ganglia".to_string(), desired);
            true
        });

        match res {
            Ok(true) if !existed => WriteResult::Created,
            Ok(true) if !entry_was_present => WriteResult::Added,
            Ok(true) => WriteResult::Added,
            Ok(false) => WriteResult::AlreadyConfigured,
            Err(e) => WriteResult::Failed(e),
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
