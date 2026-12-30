//! Export and import functionality for code graphs.

use anyhow::Result;
use redis::aio::ConnectionManager;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use tokio::fs;
use tracing::info;

/// Exported graph data
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphExport {
    pub version: String,
    pub project_name: String,
    pub graph_name: String,
    pub exported_at: String,
    pub stats: ExportStats,
    pub nodes: Vec<ExportedNode>,
    pub edges: Vec<ExportedEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportStats {
    pub total_nodes: usize,
    pub total_edges: usize,
    pub node_types: HashMap<String, usize>,
    pub edge_types: HashMap<String, usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedNode {
    pub id: String,
    pub name: String,
    pub node_type: String,
    pub file_path: String,
    pub start_line: i64,
    pub end_line: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedEdge {
    pub source_id: String,
    pub target_id: String,
    pub relation_type: String,
}

/// Export graph to JSON file
pub async fn export_graph(
    conn: &mut ConnectionManager,
    graph_name: &str,
    project_name: &str,
    output_path: &Path,
) -> Result<()> {
    info!("Exporting graph '{}' to {:?}", graph_name, output_path);

    // Query all nodes
    let nodes = query_all_nodes(conn, graph_name).await?;
    info!("Exported {} nodes", nodes.len());

    // Query all edges
    let edges = query_all_edges(conn, graph_name).await?;
    info!("Exported {} edges", edges.len());

    // Calculate stats
    let mut node_types: HashMap<String, usize> = HashMap::new();
    for node in &nodes {
        *node_types.entry(node.node_type.clone()).or_insert(0) += 1;
    }

    let mut edge_types: HashMap<String, usize> = HashMap::new();
    for edge in &edges {
        *edge_types.entry(edge.relation_type.clone()).or_insert(0) += 1;
    }

    let export = GraphExport {
        version: "1.0".to_string(),
        project_name: project_name.to_string(),
        graph_name: graph_name.to_string(),
        exported_at: chrono::Utc::now().to_rfc3339(),
        stats: ExportStats {
            total_nodes: nodes.len(),
            total_edges: edges.len(),
            node_types,
            edge_types,
        },
        nodes,
        edges,
    };

    // Write to file
    let json = serde_json::to_string_pretty(&export)?;
    fs::write(output_path, json).await?;

    info!("Graph exported successfully to {:?}", output_path);
    Ok(())
}

/// Import graph from JSON file
pub async fn import_graph(
    conn: &mut ConnectionManager,
    graph_name: &str,
    input_path: &Path,
) -> Result<()> {
    info!("Importing graph from {:?} to '{}'", input_path, graph_name);

    // Read file
    let json = fs::read_to_string(input_path).await?;
    let export: GraphExport = serde_json::from_str(&json)?;

    info!(
        "Importing {} nodes and {} edges from project '{}'",
        export.nodes.len(),
        export.edges.len(),
        export.project_name
    );

    // Clear existing graph
    let clear_query = "MATCH (n) DETACH DELETE n";
    execute_query(conn, graph_name, clear_query).await.ok();

    // Import nodes in batches
    for chunk in export.nodes.chunks(100) {
        for node in chunk {
            let query = format!(
                "CREATE (n:{} {{id: '{}', name: '{}', file_path: '{}', start_line: {}, end_line: {}}})",
                node.node_type,
                escape_string(&node.id),
                escape_string(&node.name),
                escape_string(&node.file_path),
                node.start_line,
                node.end_line
            );
            execute_query(conn, graph_name, &query).await.ok();
        }
    }
    info!("Imported {} nodes", export.nodes.len());

    // Import edges
    for edge in &export.edges {
        let query = format!(
            "MATCH (a {{id: '{}'}}), (b {{id: '{}'}}) CREATE (a)-[:{}]->(b)",
            escape_string(&edge.source_id),
            escape_string(&edge.target_id),
            edge.relation_type
        );
        execute_query(conn, graph_name, &query).await.ok();
    }
    info!("Imported {} edges", export.edges.len());

    info!("Graph import completed");
    Ok(())
}

/// Public query for nodes (used by visualize)
#[allow(dead_code)] // Public API surface for the graph visualizer.
pub async fn query_all_nodes_pub(
    conn: &mut ConnectionManager,
    graph_name: &str,
) -> Result<Vec<ExportedNode>> {
    query_all_nodes(conn, graph_name).await
}

/// Public query for edges (used by visualize)
#[allow(dead_code)] // Public API surface for the graph visualizer.
pub async fn query_all_edges_pub(
    conn: &mut ConnectionManager,
    graph_name: &str,
) -> Result<Vec<ExportedEdge>> {
    query_all_edges(conn, graph_name).await
}

async fn query_all_nodes(
    conn: &mut ConnectionManager,
    graph_name: &str,
) -> Result<Vec<ExportedNode>> {
    let query = "MATCH (n) RETURN n.id, n.name, labels(n), n.file_path, n.start_line, n.end_line";

    let result: redis::RedisResult<redis::Value> = redis::cmd("GRAPH.QUERY")
        .arg(graph_name)
        .arg(query)
        .query_async(conn)
        .await;

    let mut nodes = Vec::new();

    if let Ok(redis::Value::Bulk(arr)) = result
        && arr.len() >= 2
        && let redis::Value::Bulk(data) = &arr[1]
    {
        for row in data {
            if let redis::Value::Bulk(cols) = row
                && cols.len() >= 6
            {
                let id = extract_string(&cols[0]);
                let name = extract_string(&cols[1]);
                let node_type = extract_label(&cols[2]);
                let file_path = extract_string(&cols[3]);
                let start_line = extract_int(&cols[4]);
                let end_line = extract_int(&cols[5]);

                nodes.push(ExportedNode {
                    id,
                    name,
                    node_type,
                    file_path,
                    start_line,
                    end_line,
                });
            }
        }
    }

    Ok(nodes)
}

async fn query_all_edges(
    conn: &mut ConnectionManager,
    graph_name: &str,
) -> Result<Vec<ExportedEdge>> {
    let query = "MATCH (a)-[r]->(b) RETURN a.id, b.id, type(r)";

    let result: redis::RedisResult<redis::Value> = redis::cmd("GRAPH.QUERY")
        .arg(graph_name)
        .arg(query)
        .query_async(conn)
        .await;

    let mut edges = Vec::new();

    if let Ok(redis::Value::Bulk(arr)) = result
        && arr.len() >= 2
        && let redis::Value::Bulk(data) = &arr[1]
    {
        for row in data {
            if let redis::Value::Bulk(cols) = row
                && cols.len() >= 3
            {
                let source_id = extract_string(&cols[0]);
                let target_id = extract_string(&cols[1]);
                let relation_type = extract_string(&cols[2]);

                edges.push(ExportedEdge {
                    source_id,
                    target_id,
                    relation_type,
                });
            }
        }
    }

    Ok(edges)
}

fn extract_string(value: &redis::Value) -> String {
    match value {
        redis::Value::Data(bytes) => String::from_utf8_lossy(bytes).to_string(),
        redis::Value::Int(i) => i.to_string(),
        redis::Value::Bulk(arr) => {
            // Sometimes labels come as arrays
            if let Some(first) = arr.first() {
                extract_string(first)
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

fn extract_int(value: &redis::Value) -> i64 {
    match value {
        redis::Value::Int(i) => *i,
        redis::Value::Data(bytes) => String::from_utf8_lossy(bytes).parse().unwrap_or(0),
        _ => 0,
    }
}

fn extract_label(value: &redis::Value) -> String {
    // Labels come as an array, get the first one
    match value {
        redis::Value::Bulk(arr) => {
            if let Some(first) = arr.first() {
                extract_string(first)
            } else {
                "UNKNOWN".to_string()
            }
        }
        _ => extract_string(value),
    }
}

fn escape_string(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

async fn execute_query(conn: &mut ConnectionManager, graph_name: &str, query: &str) -> Result<()> {
    let _: redis::RedisResult<redis::Value> = redis::cmd("GRAPH.QUERY")
        .arg(graph_name)
        .arg(query)
        .query_async(conn)
        .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── escape_string ─────────────────────────────────────────────────────────

    #[test]
    fn escape_string_plain_text_unchanged() {
        assert_eq!(escape_string("hello world"), "hello world");
    }

    #[test]
    fn escape_string_escapes_backslash() {
        assert_eq!(escape_string("a\\b"), "a\\\\b");
    }

    #[test]
    fn escape_string_escapes_single_quote() {
        assert_eq!(escape_string("it's"), "it\\'s");
    }

    #[test]
    fn escape_string_escapes_newline() {
        assert_eq!(escape_string("line1\nline2"), "line1\\nline2");
    }

    #[test]
    fn escape_string_escapes_carriage_return() {
        assert_eq!(escape_string("line1\rline2"), "line1\\rline2");
    }

    #[test]
    fn escape_string_combined() {
        assert_eq!(escape_string("a\\b'c\nd"), "a\\\\b\\'c\\nd");
    }

    #[test]
    fn escape_string_empty() {
        assert_eq!(escape_string(""), "");
    }

    // ── extract_string ────────────────────────────────────────────────────────

    #[test]
    fn extract_string_from_data_bytes() {
        let v = redis::Value::Data(b"hello".to_vec());
        assert_eq!(extract_string(&v), "hello");
    }

    #[test]
    fn extract_string_from_int() {
        let v = redis::Value::Int(42);
        assert_eq!(extract_string(&v), "42");
    }

    #[test]
    fn extract_string_from_bulk_uses_first() {
        let v = redis::Value::Bulk(vec![
            redis::Value::Data(b"first".to_vec()),
            redis::Value::Data(b"second".to_vec()),
        ]);
        assert_eq!(extract_string(&v), "first");
    }

    #[test]
    fn extract_string_from_empty_bulk_returns_empty() {
        let v = redis::Value::Bulk(vec![]);
        assert_eq!(extract_string(&v), "");
    }

    #[test]
    fn extract_string_from_nil_returns_empty() {
        let v = redis::Value::Nil;
        assert_eq!(extract_string(&v), "");
    }

    // ── extract_int ───────────────────────────────────────────────────────────

    #[test]
    fn extract_int_from_int_value() {
        let v = redis::Value::Int(99);
        assert_eq!(extract_int(&v), 99);
    }

    #[test]
    fn extract_int_from_data_bytes_parses() {
        let v = redis::Value::Data(b"123".to_vec());
        assert_eq!(extract_int(&v), 123);
    }

    #[test]
    fn extract_int_from_data_non_numeric_returns_zero() {
        let v = redis::Value::Data(b"abc".to_vec());
        assert_eq!(extract_int(&v), 0);
    }

    #[test]
    fn extract_int_from_nil_returns_zero() {
        let v = redis::Value::Nil;
        assert_eq!(extract_int(&v), 0);
    }

    // ── extract_label ─────────────────────────────────────────────────────────

    #[test]
    fn extract_label_from_bulk_with_data() {
        let v = redis::Value::Bulk(vec![redis::Value::Data(b"MyLabel".to_vec())]);
        assert_eq!(extract_label(&v), "MyLabel");
    }

    #[test]
    fn extract_label_from_empty_bulk_returns_unknown() {
        let v = redis::Value::Bulk(vec![]);
        assert_eq!(extract_label(&v), "UNKNOWN");
    }

    #[test]
    fn extract_label_from_data_value_falls_through_to_extract_string() {
        let v = redis::Value::Data(b"NotABulk".to_vec());
        assert_eq!(extract_label(&v), "NotABulk");
    }
}
