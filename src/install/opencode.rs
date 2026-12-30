// OpenCode writer — ~/.config/opencode/config.json
//
// OpenCode uses a different schema than the Claude-style clients:
//
// {
//   "mcp": {
//     "ganglia": {
//       "type": "local",
//       "command": ["gng", "mcp"],
//       "enabled": true
//     }
//   }
// }

use std::path::PathBuf;

use super::{ConfigWriter, WriteResult, home_dir, upsert_json};

pub struct OpenCode;

impl ConfigWriter for OpenCode {
    fn name(&self) -> &'static str {
        "OpenCode"
    }

    fn config_path(&self) -> Option<PathBuf> {
        home_dir().map(|h| h.join(".config").join("opencode").join("config.json"))
    }

    fn is_installed(&self) -> bool {
        let Some(home) = home_dir() else {
            return false;
        };
        home.join(".config").join("opencode").is_dir() || which("opencode") || which("oc")
    }

    fn ganglia_pointer(&self) -> &'static str {
        "/mcp/ganglia"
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
            let mcp = obj.entry("mcp").or_insert_with(|| serde_json::json!({}));
            let mcp_obj = match mcp.as_object_mut() {
                Some(o) => o,
                None => {
                    *mcp = serde_json::json!({});
                    mcp.as_object_mut().unwrap()
                }
            };
            let desired = serde_json::json!({
                "type": "local",
                "command": ["gng", "mcp"],
                "enabled": true
            });
            if mcp_obj.get("ganglia") == Some(&desired) {
                return false;
            }
            entry_was_present = mcp_obj.contains_key("ganglia");
            mcp_obj.insert("ganglia".to_string(), desired);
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
