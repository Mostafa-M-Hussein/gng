// Cline writer — VS Code globalStorage extension data.
//
// Path layout varies by OS:
//   Linux:   ~/.config/Code/User/globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json
//   macOS:   ~/Library/Application Support/Code/User/globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json
//   Windows: %APPDATA%/Code/User/globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json
//
// We probe a few candidate paths and pick the first whose parent dir
// exists. Cline's MCP config is the same shape as Cursor.

use std::path::PathBuf;

use super::{ConfigWriter, WriteResult, home_dir, standard_mcp_entry, upsert_json};

const RELATIVE: &str = "globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json";

pub struct Cline;

impl Cline {
    /// Return every candidate path that exists or whose VS Code root exists.
    fn candidates(&self) -> Vec<PathBuf> {
        let Some(home) = home_dir() else {
            return vec![];
        };
        let bases = [
            home.join(".config").join("Code").join("User"),
            home.join("Library")
                .join("Application Support")
                .join("Code")
                .join("User"),
            // VSCodium parallel install
            home.join(".config").join("VSCodium").join("User"),
            // Cursor's fork uses different storage; not handled here.
        ];
        bases.iter().map(|b| b.join(RELATIVE)).collect()
    }
}

impl Cline {
    /// VS Code "User" directory parent for each candidate file.
    /// candidate = .../User/globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json
    /// parent[4] = .../User
    fn user_dir(p: &PathBuf) -> Option<PathBuf> {
        let mut cur = p.as_path();
        for _ in 0..4 {
            cur = cur.parent()?;
        }
        Some(cur.to_path_buf())
    }
}

impl ConfigWriter for Cline {
    fn name(&self) -> &'static str {
        "Cline"
    }

    fn config_path(&self) -> Option<PathBuf> {
        // Pick the candidate whose VS Code User dir actually exists; fall
        // back to the first one for diagnostic purposes.
        self.candidates()
            .iter()
            .find(|p| Cline::user_dir(p).map(|d| d.exists()).unwrap_or(false))
            .cloned()
            .or_else(|| self.candidates().into_iter().next())
    }

    fn is_installed(&self) -> bool {
        self.candidates()
            .iter()
            .any(|p| Cline::user_dir(p).map(|d| d.exists()).unwrap_or(false))
    }

    fn write_ganglia(&self) -> WriteResult {
        let path = self
            .candidates()
            .into_iter()
            .find(|p| Cline::user_dir(p).map(|d| d.exists()).unwrap_or(false));
        let Some(path) = path else {
            return WriteResult::Failed("no VS Code user dir found".into());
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
