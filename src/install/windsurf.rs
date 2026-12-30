// Windsurf writer — ~/.codeium/windsurf/mcp_config.json
//
// Same shape as Cursor.

use std::path::PathBuf;

use super::{ConfigWriter, WriteResult, home_dir, standard_mcp_entry, upsert_json};

pub struct Windsurf;

impl ConfigWriter for Windsurf {
    fn name(&self) -> &'static str {
        "Windsurf"
    }

    fn config_path(&self) -> Option<PathBuf> {
        home_dir().map(|h| h.join(".codeium").join("windsurf").join("mcp_config.json"))
    }

    fn is_installed(&self) -> bool {
        let Some(home) = home_dir() else {
            return false;
        };
        home.join(".codeium").join("windsurf").is_dir() || home.join(".codeium").is_dir()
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
