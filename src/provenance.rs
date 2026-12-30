// Append-only provenance log: which agent changed what, when, via which tool.
// Unlike snapshot::History (which is GC'd), this file is never truncated —
// it is the permanent audit record of every write that went through the MCP
// layer. Entries here feed the audit trail and per-agent reputation features;
// data not captured at write time can never be backfilled.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvenanceEntry {
    pub ts: String,
    pub tool: String,
    pub op_id: String,
    pub author_type: String,
    pub agent: String,
    pub session: String,
    pub message: String,
    pub files: Vec<String>,
    pub edit_count: usize,
    pub status: String,
}

pub fn path(project_root: &Path) -> std::path::PathBuf {
    project_root.join(".gng").join("provenance.jsonl")
}

pub fn append(project_root: &Path, entry: &ProvenanceEntry) -> Result<(), String> {
    let dir = project_root.join(".gng");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create .gng: {}", e))?;
    let line = serde_json::to_string(entry).map_err(|e| format!("serialize: {}", e))?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path(project_root))
        .map_err(|e| format!("open provenance.jsonl: {}", e))?;
    writeln!(f, "{}", line).map_err(|e| format!("append provenance.jsonl: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(tool: &str) -> ProvenanceEntry {
        ProvenanceEntry {
            ts: "2026-07-04T00:00:00Z".to_string(),
            tool: tool.to_string(),
            op_id: "op_test".to_string(),
            author_type: "agent".to_string(),
            agent: "test-client@1.0".to_string(),
            session: "s1".to_string(),
            message: "m".to_string(),
            files: vec!["a.rs".to_string()],
            edit_count: 1,
            status: "ok".to_string(),
        }
    }

    #[test]
    fn append_is_append_only_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), &entry("apply_batch")).unwrap();
        append(dir.path(), &entry("revert")).unwrap();
        let content = std::fs::read_to_string(path(dir.path())).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: ProvenanceEntry = serde_json::from_str(lines[0]).unwrap();
        let second: ProvenanceEntry = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(first.tool, "apply_batch");
        assert_eq!(second.tool, "revert");
        assert_eq!(first.agent, "test-client@1.0");
    }
}
