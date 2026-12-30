//! Authorship graph layer: `file ─AUTHORED_BY→ author:agent:<id>` derived from
//! the append-only provenance log (`.gng/provenance.jsonl`). Mirrors
//! `crate::ownership`. File-level (the log records touched files, not lines).

use crate::graph::{EdgeRelation, GraphBuilder, GraphEdge, GraphNode};
use crate::provenance::{self, ProvenanceEntry};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{OnceLock, RwLock};

type FileAuthors = HashMap<String, BTreeSet<String>>;

/// Cache: repo_root -> (provenance.jsonl mtime nanos, file -> agents). The log
/// grows on every edit, so the cache is invalidated by the file's mtime.
fn cache() -> &'static RwLock<HashMap<String, (u128, FileAuthors)>> {
    static CACHE: OnceLock<RwLock<HashMap<String, (u128, FileAuthors)>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Modified-time of the provenance log in nanos (0 if absent/unreadable).
fn log_mtime(repo_root: &Path) -> u128 {
    std::fs::metadata(provenance::path(repo_root))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Parse the log into file -> set of agents that edited it (agent entries only).
fn parse_authors(repo_root: &Path) -> FileAuthors {
    let mut out: FileAuthors = HashMap::new();
    let Ok(raw) = std::fs::read_to_string(provenance::path(repo_root)) else {
        return out;
    };
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(e) = serde_json::from_str::<ProvenanceEntry>(line) else {
            continue;
        };
        if e.author_type != "agent" || e.agent.is_empty() {
            continue;
        }
        for f in &e.files {
            out.entry(f.clone()).or_default().insert(e.agent.clone());
        }
    }
    out
}

/// The agents that edited `file_rel`, from the mtime-cached log.
fn authors_for(file_rel: &str, repo_root: &Path) -> Vec<String> {
    let key = repo_root.to_string_lossy().to_string();
    let mtime = log_mtime(repo_root);
    if let Some((cached_mtime, map)) = cache().read().ok().and_then(|c| c.get(&key).cloned()) {
        if cached_mtime == mtime {
            return map
                .get(file_rel)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default();
        }
    }
    let map = parse_authors(repo_root);
    let result = map
        .get(file_rel)
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();
    if let Ok(mut c) = cache().write() {
        c.insert(key, (mtime, map));
    }
    result
}

/// `file ─AUTHORED_BY→ author:agent:<id>` for each agent that edited `file_rel`.
pub fn resolve(
    file_rel: &str,
    repo_root: &Path,
    builder: &GraphBuilder,
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let agents = authors_for(file_rel, repo_root);
    if agents.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let source_id = builder.file_node_id(file_rel);
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for agent in agents {
        let target_id = format!("author:agent:{agent}");
        nodes.push(GraphNode {
            id: target_id.clone(),
            name: agent.clone(),
            kind: "author".to_string(),
            file_path: file_rel.to_string(),
            ..Default::default()
        });
        edges.push(GraphEdge {
            source_id: source_id.clone(),
            target_id,
            relation: EdgeRelation::AuthoredBy,
            target_name: Some(agent.clone()),
            call_line: 0,
        });
    }
    (nodes, edges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::GraphBuilder;

    fn write_log(dir: &std::path::Path, lines: &[&str]) {
        std::fs::create_dir_all(dir.join(".gng")).unwrap();
        std::fs::write(dir.join(".gng").join("provenance.jsonl"), lines.join("\n")).unwrap();
    }

    #[test]
    fn agent_edited_file_gets_authored_by_edge() {
        let dir = std::env::temp_dir().join(format!("auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_log(
            &dir,
            &[
                r#"{"ts":"t","tool":"code_apply_batch","op_id":"1","author_type":"agent","agent":"claude@x","session":"s","message":"m","files":["a.py"],"edit_count":1,"status":"ok"}"#,
            ],
        );
        let builder = GraphBuilder;
        let (nodes, edges) = resolve("a.py", &dir, &builder);
        assert!(
            edges.iter().any(|e| e.relation == EdgeRelation::AuthoredBy
                && e.target_name.as_deref() == Some("claude@x")),
            "{edges:?}"
        );
        assert!(
            nodes
                .iter()
                .any(|n| n.kind == "author" && n.name == "claude@x")
        );
        let (_n, e2) = resolve("other.py", &dir, &builder);
        assert!(e2.is_empty(), "unlogged file has no authorship: {e2:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
