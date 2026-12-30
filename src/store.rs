//! FalkorDB graph store - writes graph data to FalkorDB.

use crate::config::Config;
use crate::graph::{GraphChanges, GraphEdge, GraphNode};
use anyhow::Result;
use redis::aio::ConnectionManager;
use std::collections::HashMap;
use std::time::Duration;
use tracing::{debug, error, info, warn};

const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_RETRIES: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_millis(500);

/// Graph store backed by FalkorDB
#[derive(Clone)]
#[allow(dead_code)]
pub struct GraphStore {
    conn: ConnectionManager,
    graph_name: String,
    redis_url: String,
    /// Pending CALLS edges to resolve after all nodes are indexed.
    /// (caller_id, method_name, call_site_line)
    pending_calls: std::sync::Arc<std::sync::Mutex<Vec<(String, String, usize)>>>,
}

impl GraphStore {
    pub async fn new(config: &Config) -> Result<Self> {
        let url = config.redis_url();
        let conn = Self::connect_with_retry(&url).await?;

        let store = Self {
            conn,
            graph_name: config.graph_name.clone(),
            redis_url: url,
            pending_calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        };

        // Initialize graph if needed
        store.init_graph().await?;

        Ok(store)
    }

    /// Connect to FalkorDB with retry logic
    async fn connect_with_retry(url: &str) -> Result<ConnectionManager> {
        let client = redis::Client::open(url)?;
        let mut last_err = None;

        for attempt in 1..=CONNECT_RETRIES {
            match ConnectionManager::new(client.clone()).await {
                Ok(conn) => {
                    if attempt > 1 {
                        info!("Connected to graph service on attempt {}", attempt);
                    }
                    return Ok(conn);
                }
                Err(e) => {
                    warn!(
                        "Graph service connection attempt {}/{} failed: {}",
                        attempt, CONNECT_RETRIES, e
                    );
                    last_err = Some(e);
                    if attempt < CONNECT_RETRIES {
                        tokio::time::sleep(RETRY_DELAY * attempt).await;
                    }
                }
            }
        }

        Err(last_err.unwrap().into())
    }

    /// Reconnect if the connection dropped
    #[allow(dead_code)]
    async fn ensure_connected(&mut self) -> Result<()> {
        // Quick health check - try a PING
        let mut conn = self.conn.clone();
        let cmd = redis::cmd("PING");
        let ping: redis::RedisResult<String> = cmd.query_async(&mut conn).await;

        if ping.is_err() {
            warn!("Graph service connection lost, reconnecting...");
            self.conn = Self::connect_with_retry(&self.redis_url).await?;
            info!("Graph service reconnected");
        }

        Ok(())
    }

    async fn init_graph(&self) -> Result<()> {
        // Create indexes for faster queries (FalkorDB syntax)
        let labels = [
            "FILE",
            "CLASS",
            "FUNCTION",
            "METHOD",
            "STRUCT",
            "IMPORT",
            "CONTROLLER",
            "SERVICE",
            "REPOSITORY",
            "ROUTE",
            "TYPE",
            "ENUM",
            "INTERFACE",
            "KNOWLEDGE",
        ];

        for label in labels {
            // FalkorDB index syntax: CREATE INDEX FOR (n:Label) ON (n.property)
            let query = format!("CREATE INDEX FOR (n:{}) ON (n.id)", label);
            let _ = self.execute_query_silent(&query).await;

            // Also index by name for faster symbol lookups
            let name_idx = format!("CREATE INDEX FOR (n:{}) ON (n.name)", label);
            let _ = self.execute_query_silent(&name_idx).await;

            // Index by file_path for file-based queries
            let file_idx = format!("CREATE INDEX FOR (n:{}) ON (n.file_path)", label);
            let _ = self.execute_query_silent(&file_idx).await;
        }

        // Index for framework roles
        let role_idx = "CREATE INDEX FOR (n:FUNCTION) ON (n.framework_role)";
        let _ = self.execute_query_silent(role_idx).await;

        info!("Graph store initialized: {}", self.graph_name);
        Ok(())
    }

    /// Apply graph changes (nodes and edges)
    pub async fn apply_changes(&self, changes: &GraphChanges) -> Result<()> {
        // First, delete existing data for this file
        self.delete_file_data(&changes.file_path).await?;

        // Then add new nodes
        for node in &changes.nodes {
            self.upsert_node(node).await?;
        }

        // Then add edges
        for edge in &changes.edges {
            self.upsert_edge(edge).await?;
        }

        debug!(
            "Applied {} nodes, {} edges for {}",
            changes.nodes.len(),
            changes.edges.len(),
            changes.file_path
        );

        Ok(())
    }

    // Fast path for fresh-from-empty index: skips the per-file DETACH DELETE.
    // Safe only when the graph started empty for this file. Falkor's DETACH
    // already cascades, so no orphan sweep is needed.
    pub async fn apply_changes_insert_only(&self, changes: &GraphChanges) -> Result<()> {
        for node in &changes.nodes {
            self.upsert_node(node).await?;
        }
        for edge in &changes.edges {
            self.upsert_edge(edge).await?;
        }
        Ok(())
    }

    /// Delete all data associated with a file
    pub async fn delete_file_data(&self, file_path: &str) -> Result<()> {
        let query = format!(
            "MATCH (n {{file_path: '{}'}}) DETACH DELETE n",
            self.escape_string(file_path)
        );

        self.execute_query(&query).await?;
        Ok(())
    }

    /// Check if a file has any nodes in the graph
    #[allow(dead_code)]
    pub async fn file_has_nodes(&self, file_path: &str) -> Result<bool> {
        let query = format!(
            "MATCH (n {{file_path: '{}'}}) RETURN count(n) as cnt",
            self.escape_string(file_path)
        );

        let mut conn = self.conn.clone();
        let result: redis::RedisResult<redis::Value> = redis::cmd("GRAPH.QUERY")
            .arg(&self.graph_name)
            .arg(&query)
            .query_async(&mut conn)
            .await;

        match result {
            Ok(redis::Value::Bulk(arr)) => {
                // Parse result - format: [headers, [data], stats]
                if arr.len() >= 2
                    && let redis::Value::Bulk(rows) = &arr[1]
                    && let Some(redis::Value::Bulk(row)) = rows.first()
                    && let Some(redis::Value::Int(count)) = row.first()
                {
                    return Ok(*count > 0);
                }
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    /// Get list of files that have nodes in the graph
    pub async fn get_indexed_files(&self) -> Result<Vec<String>> {
        let query = "MATCH (n:FILE) RETURN DISTINCT n.file_path";

        let mut conn = self.conn.clone();
        let result: redis::RedisResult<redis::Value> = redis::cmd("GRAPH.QUERY")
            .arg(&self.graph_name)
            .arg(query)
            .query_async(&mut conn)
            .await;

        let mut files = Vec::new();
        if let Ok(redis::Value::Bulk(arr)) = result
            && arr.len() >= 2
            && let redis::Value::Bulk(rows) = &arr[1]
        {
            for row in rows {
                if let redis::Value::Bulk(cols) = row
                    && let Some(redis::Value::Data(path)) = cols.first()
                    && let Ok(s) = String::from_utf8(path.clone())
                {
                    files.push(s);
                }
            }
        }
        Ok(files)
    }

    /// Upsert a node
    async fn upsert_node(&self, node: &GraphNode) -> Result<()> {
        // Build optional property assignments
        let sig_prop = node
            .signature
            .as_ref()
            .map(|s| format!(", n.signature = '{}'", self.escape_string(s)))
            .unwrap_or_default();
        let ret_prop = node
            .return_type
            .as_ref()
            .map(|t| format!(", n.return_type = '{}'", self.escape_string(t)))
            .unwrap_or_default();
        let role_prop = node
            .framework_role
            .as_ref()
            .map(|r| format!(", n.framework_role = '{}'", self.escape_string(r)))
            .unwrap_or_default();
        let decorators_prop = if node.decorators.is_empty() {
            String::new()
        } else {
            format!(
                ", n.decorators = [{}]",
                node.decorators
                    .iter()
                    .map(|d| format!("'{}'", self.escape_string(d)))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };

        let query = format!(
            "MERGE (n:{} {{id: '{}'}}) \
             ON CREATE SET n.name = '{}', n.file_path = '{}', n.start_line = {}, n.end_line = {}, \
             n.start_col = {}, n.end_col = {}{}{}{}{} \
             ON MATCH SET n.name = '{}', n.file_path = '{}', n.start_line = {}, n.end_line = {}, \
             n.start_col = {}, n.end_col = {}{}{}{}{}",
            node.kind,
            self.escape_string(&node.id),
            self.escape_string(&node.name),
            self.escape_string(&node.file_path),
            node.start_line,
            node.end_line,
            node.start_col,
            node.end_col,
            sig_prop,
            ret_prop,
            role_prop,
            decorators_prop,
            self.escape_string(&node.name),
            self.escape_string(&node.file_path),
            node.start_line,
            node.end_line,
            node.start_col,
            node.end_col,
            sig_prop,
            ret_prop,
            role_prop,
            decorators_prop,
        );

        self.execute_query(&query).await
    }

    /// Upsert an edge
    async fn upsert_edge(&self, edge: &GraphEdge) -> Result<()> {
        use crate::graph::EdgeRelation;

        // For CALLS edges: try ID-based first, then name-based for cross-file resolution
        if edge.relation == EdgeRelation::Calls {
            if let Some(ref callee_name) = edge.target_name {
                let raw_method = callee_name.rsplit("::").next().unwrap_or(callee_name);
                let method_name = raw_method
                    .rsplit('.')
                    .next()
                    .unwrap_or(raw_method)
                    .to_lowercase();
                // Skip macros, very short names, and overly common names
                if method_name.ends_with('!')
                    || method_name.len() < 2
                    || matches!(
                        method_name.as_str(),
                        "new"
                            | "default"
                            | "from"
                            | "into"
                            | "clone"
                            | "fmt"
                            | "drop"
                            | "eq"
                            | "ne"
                            | "hash"
                            | "as_str"
                            | "as_ref"
                            | "to_string"
                            | "to_owned"
                            | "unwrap"
                            | "expect"
                            | "map"
                            | "ok"
                            | "err"
                            | "is_empty"
                            | "len"
                            | "push"
                            | "pop"
                            | "insert"
                            | "get"
                            | "set"
                            | "read"
                            | "write"
                            | "flush"
                            | "close"
                            | "and_then"
                    )
                {
                    return Ok(());
                }

                // Try ID-based match first (same-file calls). `r.call_line`
                // is set on the first match and left alone afterwards — keeps
                // the first call site we see if the same (caller,callee) pair
                // gets indexed twice. Matches the Cozo behaviour where the
                // primary key (source,target,relation) collapses duplicates.
                let id_query = format!(
                    "MATCH (a {{id: '{}'}}) \
                     MATCH (b {{id: '{}'}}) \
                     MERGE (a)-[r:CALLS]->(b) \
                     ON CREATE SET r.call_line = {}",
                    self.escape_string(&edge.source_id),
                    self.escape_string(&edge.target_id),
                    edge.call_line as i64,
                );
                let _ = self.execute_query_silent(&id_query).await;

                // Queue for batch name-based resolution (cross-file calls)
                // Store both method name and qualified name (Type::method) for better matching
                if let Ok(mut pending) = self.pending_calls.lock() {
                    // If callee was qualified (e.g. Compressor::compress), also try matching
                    // against the parent type's methods
                    let qualified =
                        if callee_name.contains("::") && !callee_name.starts_with("impl::") {
                            Some(callee_name.to_lowercase())
                        } else {
                            None
                        };
                    pending.push((edge.source_id.clone(), method_name, edge.call_line));

                    // For qualified names, also try matching parent type
                    if let Some(q) = qualified {
                        let parts: Vec<&str> = q.split("::").collect();
                        if parts.len() == 2 {
                            // Store as "type_name::method_name" for smarter resolution
                            pending.push((
                                edge.source_id.clone(),
                                format!("{}::{}", parts[0], parts[1]),
                                edge.call_line,
                            ));
                        }
                    }
                }
            }
            return Ok(());
        }

        // Standard ID-based edge creation
        let query = format!(
            "MATCH (a {{id: '{}'}}) \
             MATCH (b {{id: '{}'}}) \
             MERGE (a)-[r:{}]->(b)",
            self.escape_string(&edge.source_id),
            self.escape_string(&edge.target_id),
            edge.relation.as_str(),
        );

        // Don't fail if nodes don't exist yet
        if let Err(e) = self.execute_query(&query).await {
            warn!(
                "Edge creation failed: {} - source: {}, target: {}",
                e, edge.source_id, edge.target_id
            );
        }

        Ok(())
    }

    /// Execute a Cypher query with timeout
    async fn execute_query(&self, query: &str) -> Result<()> {
        let mut conn = self.conn.clone();
        let mut cmd = redis::cmd("GRAPH.QUERY");
        cmd.arg(&self.graph_name).arg(query);

        match tokio::time::timeout(QUERY_TIMEOUT, cmd.query_async::<_, redis::Value>(&mut conn))
            .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => {
                error!("Query failed: {} - Query: {}", e, query);
                Err(e.into())
            }
            Err(_) => {
                error!("Query timed out after {:?}: {}", QUERY_TIMEOUT, query);
                Err(anyhow::anyhow!("Query timed out after {:?}", QUERY_TIMEOUT))
            }
        }
    }

    /// Execute query without logging errors (for expected failures like index exists)
    async fn execute_query_silent(&self, query: &str) -> Result<()> {
        let mut conn = self.conn.clone();
        let mut cmd = redis::cmd("GRAPH.QUERY");
        cmd.arg(&self.graph_name).arg(query);

        match tokio::time::timeout(QUERY_TIMEOUT, cmd.query_async::<_, redis::Value>(&mut conn))
            .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(anyhow::anyhow!("Query timed out")),
        }
    }

    /// Execute a read query and return raw Value (with timeout)
    async fn query_raw(&self, query: &str) -> Result<redis::Value> {
        let mut conn = self.conn.clone();
        let mut cmd = redis::cmd("GRAPH.QUERY");
        cmd.arg(&self.graph_name).arg(query);

        match tokio::time::timeout(QUERY_TIMEOUT, cmd.query_async::<_, redis::Value>(&mut conn))
            .await
        {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(e)) => {
                warn!("Query failed: {}", e);
                Err(e.into())
            }
            Err(_) => {
                warn!("Query timed out: {}", crate::mcp::safe_prefix(query, 80));
                Err(anyhow::anyhow!("Query timed out"))
            }
        }
    }

    /// Escape a string for Cypher
    pub fn escape_string(&self, s: &str) -> String {
        s.replace('\\', "\\\\")
            .replace('\'', "\\'")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t") // handle tabs
    }

    /// Query functions that call a specific function
    pub async fn get_callers(&self, function_name: &str) -> Result<Vec<String>> {
        let query = format!(
            "MATCH (caller)-[:CALLS]->(callee) \
             WHERE callee.name = '{}' \
             RETURN caller.name",
            self.escape_string(function_name)
        );

        self.query_names(&query).await
    }

    /// Same as get_callers but also returns each caller's file_path + start_line.
    /// Lets the MCP wrapper render `name (file:line)` so the answer is
    /// self-contained.
    pub async fn get_callers_with_locations(
        &self,
        function_name: &str,
    ) -> Result<Vec<(String, String, i64, i64)>> {
        let query = format!(
            "MATCH (caller)-[r:CALLS]->(callee) \
             WHERE callee.name = '{}' \
             RETURN caller.name, caller.file_path, caller.start_line, coalesce(r.call_line, 0)",
            self.escape_string(function_name)
        );
        self.query_name_file_line_callsite(&query).await
    }

    /// Query functions that a specific function calls
    pub async fn get_callees(&self, function_name: &str) -> Result<Vec<String>> {
        let query = format!(
            "MATCH (caller)-[:CALLS]->(callee) \
             WHERE caller.name = '{}' \
             RETURN callee.name",
            self.escape_string(function_name)
        );

        self.query_names(&query).await
    }

    pub async fn get_callees_with_locations(
        &self,
        function_name: &str,
    ) -> Result<Vec<(String, String, i64, i64)>> {
        let query = format!(
            "MATCH (caller)-[r:CALLS]->(callee) \
             WHERE caller.name = '{}' \
             RETURN callee.name, callee.file_path, callee.start_line, coalesce(r.call_line, 0)",
            self.escape_string(function_name)
        );
        self.query_name_file_line_callsite(&query).await
    }

    /// Same as cozo_store::get_cross_file_call_edges — returns every distinct
    /// (source_file, target_file) pair where a function in source_file calls
    /// a function in target_file. Cycle detection runs on top of this.
    pub async fn get_cross_file_call_edges(&self) -> Result<Vec<(String, String)>> {
        let query = "MATCH (src)-[:CALLS]->(tgt) \
                     WHERE src.file_path <> tgt.file_path \
                       AND src.file_path <> '' \
                       AND tgt.file_path <> '' \
                     RETURN DISTINCT src.file_path, tgt.file_path";
        let mut conn = self.conn.clone();
        let mut cmd = redis::cmd("GRAPH.QUERY");
        cmd.arg(&self.graph_name).arg(query);
        let result: redis::RedisResult<redis::Value> = match tokio::time::timeout(
            QUERY_TIMEOUT,
            cmd.query_async::<_, redis::Value>(&mut conn),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => return Ok(vec![]),
        };
        match result {
            Ok(redis::Value::Bulk(arr)) => {
                let mut out = Vec::new();
                if arr.len() >= 2
                    && let redis::Value::Bulk(data) = &arr[1]
                {
                    for row in data {
                        if let redis::Value::Bulk(cols) = row
                            && cols.len() >= 2
                        {
                            let s = self.extract_string(&cols[0]);
                            let t = self.extract_string(&cols[1]);
                            if !s.is_empty() && !t.is_empty() && s != t {
                                out.push((s, t));
                            }
                        }
                    }
                }
                Ok(out)
            }
            _ => Ok(vec![]),
        }
    }

    /// Query all elements in a file
    #[allow(dead_code)]
    pub async fn get_file_elements(&self, file_path: &str) -> Result<Vec<String>> {
        let query = format!(
            "MATCH (f:FILE {{file_path: '{}'}})-[:CONTAINS|:HAS_METHOD*]->(elem) \
             RETURN elem.name, labels(elem)",
            self.escape_string(file_path)
        );

        self.query_names(&query).await
    }

    /// Query related elements (up to 2 hops)
    #[allow(dead_code)]
    pub async fn get_related(
        &self,
        element_name: &str,
        max_depth: u32,
    ) -> Result<Vec<HashMap<String, String>>> {
        let query = format!(
            "MATCH (n {{name: '{}'}})-[r*1..{}]-(related) \
             RETURN DISTINCT related.name AS name, related.id AS id, labels(related) AS type",
            self.escape_string(element_name),
            max_depth
        );

        match self.query_raw(&query).await {
            Ok(value) => {
                debug!("Query result: {:?}", value);
                Ok(vec![])
            }
            Err(e) => {
                warn!("Query failed: {}", e);
                Ok(vec![])
            }
        }
    }

    /// Get graph statistics
    /// Get access to pending calls queue (for background resolution thread)
    pub fn get_pending_calls(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<(String, String, usize)>>> {
        self.pending_calls.clone()
    }

    /// After all files are indexed, resolve pending CALLS edges.
    /// Drains the internal pending queue and creates edges by matching callee names
    /// against existing node names in the graph.
    pub async fn resolve_pending_calls(&self) -> Result<usize> {
        let pending: Vec<(String, String, usize)> = {
            let mut queue = self
                .pending_calls
                .lock()
                .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?;
            std::mem::take(&mut *queue)
        };

        if pending.is_empty() {
            return Ok(0);
        }

        // Common names that match too many nodes — skip to avoid noise edges
        let overly_common: std::collections::HashSet<&str> = [
            "new",
            "default",
            "from",
            "into",
            "clone",
            "fmt",
            "drop",
            "eq",
            "ne",
            "hash",
            "cmp",
            "partial_cmp",
            "as_str",
            "as_ref",
            "to_string",
            "to_owned",
            "ok",
            "err",
            "unwrap",
            "expect",
            "map",
            "and_then",
            "is_empty",
            "len",
            "push",
            "pop",
            "insert",
            "get",
            "set",
            "read",
            "write",
            "flush",
            "close",
        ]
        .iter()
        .copied()
        .collect();

        // Deduplicate: same (caller, callee) pair only once
        let mut seen = std::collections::HashSet::new();
        let unique: Vec<_> = pending
            .iter()
            .filter(|(caller, method, _line)| {
                !overly_common.contains(method.as_str())
                    && seen.insert((caller.clone(), method.clone()))
            })
            .collect();

        info!(
            "Resolving CALLS edges: {} unique from {} total ({} common-name skipped)",
            unique.len(),
            pending.len(),
            pending.len() - unique.len()
        );

        let mut created = 0;
        for (caller_id, method_name, call_line) in &unique {
            // For qualified names (type::method), try type-aware matching first.
            // ON CREATE SET r.call_line = ... preserves the call site only on
            // first-time edge creation; if the (caller,callee) pair already
            // exists, the earlier call_line wins (same semantics as the Cozo
            // primary-key collapse).
            if method_name.contains("::") {
                let parts: Vec<&str> = method_name.split("::").collect();
                if parts.len() == 2 {
                    let type_name = parts[0];
                    let method = parts[1];
                    let query = format!(
                        "MATCH (a {{id: '{}'}}) \
                         MATCH (parent)-[:HAS_METHOD]->(b) \
                         WHERE toLower(parent.name) = '{}' AND toLower(b.name) = '{}' AND a <> b \
                         MERGE (a)-[r:CALLS]->(b) \
                         ON CREATE SET r.call_line = {}",
                        self.escape_string(caller_id),
                        self.escape_string(type_name),
                        self.escape_string(method),
                        *call_line as i64,
                    );
                    if self.execute_query_silent(&query).await.is_ok() {
                        created += 1;
                        continue;
                    }
                }
            }

            // Simple name-based match (cross-file only)
            let query = format!(
                "MATCH (a {{id: '{}'}}) \
                 MATCH (b) WHERE toLower(b.name) = '{}' AND a <> b AND a.file_path <> b.file_path \
                 MERGE (a)-[r:CALLS]->(b) \
                 ON CREATE SET r.call_line = {}",
                self.escape_string(caller_id),
                self.escape_string(method_name),
                *call_line as i64,
            );

            if self.execute_query_silent(&query).await.is_ok() {
                created += 1;
            }
        }

        info!(
            "Resolved {} CALLS edges from {} unique calls",
            created,
            unique.len()
        );
        Ok(created)
    }

    /// Return a dummy (always-empty) pending-inheritance queue.
    /// FalkorDB uses MERGE queries that match by node id at insert time, so
    /// cross-file parent resolution would need a separate Cypher pass.  That
    /// pass is not yet implemented — this stub satisfies the backend dispatch
    /// interface and returns 0 resolved edges.
    pub fn get_pending_inheritance(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>> {
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()))
    }

    /// FalkorDB stub — see `get_pending_inheritance`.
    pub async fn resolve_pending_inheritance(&self) -> Result<usize> {
        Ok(0)
    }

    pub async fn get_stats(&self) -> Result<GraphStats> {
        let node_query = "MATCH (n) RETURN count(n) as count";
        let edge_query = "MATCH ()-[r]->() RETURN count(r) as count";

        let nodes: i64 = {
            let result = self
                .query_raw(node_query)
                .await
                .map(Ok)
                .unwrap_or(Ok(redis::Value::Nil));
            self.extract_count(result).unwrap_or(0)
        };

        let edges: i64 = {
            let result = self
                .query_raw(edge_query)
                .await
                .map(Ok)
                .unwrap_or(Ok(redis::Value::Nil));
            self.extract_count(result).unwrap_or(0)
        };

        Ok(GraphStats {
            nodes: nodes as usize,
            edges: edges as usize,
        })
    }

    fn extract_count(&self, result: redis::RedisResult<redis::Value>) -> Option<i64> {
        match result {
            Ok(redis::Value::Bulk(arr)) => {
                // FalkorDB returns [[headers], [data], [stats]]
                if arr.len() >= 2
                    && let redis::Value::Bulk(data) = &arr[1]
                    && !data.is_empty()
                    && let redis::Value::Bulk(row) = &data[0]
                    && !row.is_empty()
                    && let redis::Value::Int(count) = &row[0]
                {
                    return Some(*count);
                }
                Some(0)
            }
            _ => None,
        }
    }

    async fn query_names(&self, query: &str) -> Result<Vec<String>> {
        let mut conn = self.conn.clone();
        let mut cmd = redis::cmd("GRAPH.QUERY");
        cmd.arg(&self.graph_name).arg(query);

        let result: redis::RedisResult<redis::Value> = match tokio::time::timeout(
            QUERY_TIMEOUT,
            cmd.query_async::<_, redis::Value>(&mut conn),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => {
                warn!("query_names timed out");
                return Ok(vec![]);
            }
        };

        match result {
            Ok(redis::Value::Bulk(arr)) => {
                let mut names = Vec::new();
                if arr.len() >= 2
                    && let redis::Value::Bulk(data) = &arr[1]
                {
                    for row in data {
                        if let redis::Value::Bulk(cols) = row
                            && !cols.is_empty()
                            && let redis::Value::Data(name) = &cols[0]
                        {
                            names.push(String::from_utf8_lossy(name).to_string());
                        }
                    }
                }
                Ok(names)
            }
            Ok(_) => Ok(vec![]),
            Err(e) => {
                warn!("Query failed: {}", e);
                Ok(vec![])
            }
        }
    }

    /// Like query_names but pulls (name, file_path, start_line, call_line) per row.
    /// The 4th column projects the `r.call_line` property on the CALLS edge
    /// (0 when missing — happens on edges written before this property was added).
    async fn query_name_file_line_callsite(
        &self,
        query: &str,
    ) -> Result<Vec<(String, String, i64, i64)>> {
        let mut conn = self.conn.clone();
        let mut cmd = redis::cmd("GRAPH.QUERY");
        cmd.arg(&self.graph_name).arg(query);

        let result: redis::RedisResult<redis::Value> = match tokio::time::timeout(
            QUERY_TIMEOUT,
            cmd.query_async::<_, redis::Value>(&mut conn),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => {
                warn!("query_name_file_line_callsite timed out");
                return Ok(vec![]);
            }
        };

        match result {
            Ok(redis::Value::Bulk(arr)) => {
                let mut out = Vec::new();
                if arr.len() >= 2
                    && let redis::Value::Bulk(data) = &arr[1]
                {
                    for row in data {
                        if let redis::Value::Bulk(cols) = row
                            && cols.len() >= 4
                        {
                            let name = self.extract_string(&cols[0]);
                            let file = self.extract_string(&cols[1]);
                            let line = self.extract_int(&cols[2]);
                            let call_site = self.extract_int(&cols[3]);
                            out.push((name, file, line, call_site));
                        }
                    }
                }
                Ok(out)
            }
            Ok(_) => Ok(vec![]),
            Err(e) => {
                warn!("Query failed: {}", e);
                Ok(vec![])
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct GraphStats {
    pub nodes: usize,
    pub edges: usize,
}

impl GraphStore {
    /// Query all nodes for visualization
    pub async fn query_all_nodes(&self) -> Result<Vec<(String, String, String, String, i64, i64)>> {
        let query = "MATCH (n) RETURN n.id, n.name, labels(n), n.file_path, n.start_line, n.end_line LIMIT 2000";

        let mut nodes = Vec::new();

        if let Ok(redis::Value::Bulk(arr)) = self.query_raw(query).await
            && arr.len() >= 2
            && let redis::Value::Bulk(data) = &arr[1]
        {
            for row in data {
                if let redis::Value::Bulk(cols) = row
                    && cols.len() >= 6
                {
                    let id = self.extract_string(&cols[0]);
                    let name = self.extract_string(&cols[1]);
                    let labels = self.extract_labels(&cols[2]);
                    let file_path = self.extract_string(&cols[3]);
                    let start_line = self.extract_int(&cols[4]);
                    let end_line = self.extract_int(&cols[5]);

                    nodes.push((id, name, labels, file_path, start_line, end_line));
                }
            }
        }

        Ok(nodes)
    }

    /// Query only FUNCTION/METHOD nodes — much faster than query_all_nodes for deadgame scan
    pub async fn query_fn_nodes(&self) -> Result<Vec<(String, String, String, i64, i64)>> {
        let mut nodes = Vec::new();
        for label in &["FUNCTION", "METHOD"] {
            let query = format!(
                "MATCH (n:{}) RETURN n.id, n.name, n.file_path, n.start_line, n.end_line LIMIT 1000",
                label
            );
            if let Ok(redis::Value::Bulk(arr)) = self.query_raw(&query).await
                && arr.len() >= 2
                && let redis::Value::Bulk(data) = &arr[1]
            {
                for row in data {
                    if let redis::Value::Bulk(cols) = row
                        && cols.len() >= 5
                    {
                        let id = self.extract_string(&cols[0]);
                        let name = self.extract_string(&cols[1]);
                        let file_path = self.extract_string(&cols[2]);
                        let start_line = self.extract_int(&cols[3]);
                        let end_line = self.extract_int(&cols[4]);
                        nodes.push((id, name, file_path, start_line, end_line));
                    }
                }
            }
        }
        Ok(nodes)
    }

    /// Query only CALLS edges — much faster than query_all_edges for deadgame scan
    pub async fn query_calls_edges(&self) -> Result<Vec<(String, String, i64)>> {
        let query =
            "MATCH (a)-[r:CALLS]->(b) RETURN a.id, b.id, coalesce(r.call_line, 0) LIMIT 5000";
        let mut edges = Vec::new();
        if let Ok(redis::Value::Bulk(arr)) = self.query_raw(query).await
            && arr.len() >= 2
            && let redis::Value::Bulk(data) = &arr[1]
        {
            for row in data {
                if let redis::Value::Bulk(cols) = row
                    && cols.len() >= 3
                {
                    let from = self.extract_string(&cols[0]);
                    let to = self.extract_string(&cols[1]);
                    let call_line = self.extract_int(&cols[2]);
                    edges.push((from, to, call_line));
                }
            }
        }
        Ok(edges)
    }

    /// Query all edges for visualization
    pub async fn query_all_edges(&self) -> Result<Vec<(String, String, String, i64)>> {
        let query = "MATCH (a)-[r]->(b) RETURN a.id, b.id, type(r) LIMIT 5000";

        let mut edges = Vec::new();

        if let Ok(redis::Value::Bulk(arr)) = self.query_raw(query).await
            && arr.len() >= 2
            && let redis::Value::Bulk(data) = &arr[1]
        {
            for row in data {
                if let redis::Value::Bulk(cols) = row
                    && cols.len() >= 3
                {
                    let from = self.extract_string(&cols[0]);
                    let to = self.extract_string(&cols[1]);
                    let relation = self.extract_string(&cols[2]);

                    // Falkor doesn't persist call_line yet.
                    edges.push((from, to, relation, 0));
                }
            }
        }

        Ok(edges)
    }

    fn extract_string(&self, value: &redis::Value) -> String {
        match value {
            redis::Value::Data(data) => String::from_utf8_lossy(data).to_string(),
            redis::Value::Status(s) => s.clone(),
            redis::Value::Int(i) => i.to_string(),
            _ => String::new(),
        }
    }

    fn extract_int(&self, value: &redis::Value) -> i64 {
        match value {
            redis::Value::Int(i) => *i,
            redis::Value::Data(data) => String::from_utf8_lossy(data).parse().unwrap_or(0),
            _ => 0,
        }
    }

    fn extract_labels(&self, value: &redis::Value) -> String {
        let raw = match value {
            redis::Value::Bulk(arr) => {
                if let Some(first) = arr.first() {
                    self.extract_string(first)
                } else {
                    "UNKNOWN".to_string()
                }
            }
            redis::Value::Data(data) => String::from_utf8_lossy(data).to_string(),
            _ => "UNKNOWN".to_string(),
        };

        // FalkorDB returns labels as "[LABEL]" - strip brackets
        raw.trim_matches(|c| c == '[' || c == ']').to_string()
    }

    /// Find all references to a symbol (callers, type usages, etc.)
    pub async fn find_all_references(&self, name: &str) -> Result<Vec<SymbolReference>> {
        let query = format!(
            "MATCH (caller)-[r:CALLS|USES_TYPE|REFERENCES]->(target) \
             WHERE target.name = '{}' \
             RETURN caller.name, caller.file_path, caller.start_line, caller.start_col, \
                    caller.end_line, caller.end_col, type(r)",
            self.escape_string(name)
        );

        let mut refs = Vec::new();
        if let Ok(redis::Value::Bulk(arr)) = self.query_raw(&query).await
            && arr.len() >= 2
            && let redis::Value::Bulk(data) = &arr[1]
        {
            for row in data {
                if let redis::Value::Bulk(cols) = row
                    && cols.len() >= 7
                {
                    refs.push(SymbolReference {
                        name: self.extract_string(&cols[0]),
                        file_path: self.extract_string(&cols[1]),
                        start_line: self.extract_int(&cols[2]) as usize,
                        start_col: self.extract_int(&cols[3]) as usize,
                        end_line: self.extract_int(&cols[4]) as usize,
                        end_col: self.extract_int(&cols[5]) as usize,
                        ref_type: self.extract_string(&cols[6]),
                    });
                }
            }
        }
        Ok(refs)
    }

    /// Get impact analysis - find all affected code when a symbol changes
    pub async fn get_impact_analysis(&self, name: &str, depth: u32) -> Result<ImpactAnalysis> {
        // Find the target node first
        let target_query = format!(
            "MATCH (n) WHERE n.name = '{}' \
             RETURN n.name, n.file_path, n.start_line, labels(n), n.framework_role LIMIT 1",
            self.escape_string(name)
        );

        let mut analysis = ImpactAnalysis {
            target_name: name.to_string(),
            target_file: String::new(),
            target_line: 0,
            target_kind: String::new(),
            affected: Vec::new(),
            total_score: 0,
        };

        // Extract target info
        if let Ok(redis::Value::Bulk(arr)) = self.query_raw(&target_query).await
            && arr.len() >= 2
            && let redis::Value::Bulk(data) = &arr[1]
            && let Some(redis::Value::Bulk(cols)) = data.first()
            && cols.len() >= 4
        {
            analysis.target_file = self.extract_string(&cols[1]);
            analysis.target_line = self.extract_int(&cols[2]) as usize;
            analysis.target_kind = self.extract_labels(&cols[3]);
        }

        // Find all callers up to depth
        let impact_query = format!(
            "MATCH path = (target)<-[:CALLS|HAS_METHOD*1..{}]-(affected) \
             WHERE target.name = '{}' \
             RETURN affected.name, affected.file_path, affected.start_line, \
                    labels(affected), affected.framework_role, length(path) as dist",
            depth,
            self.escape_string(name)
        );

        if let Ok(redis::Value::Bulk(arr)) = self.query_raw(&impact_query).await
            && arr.len() >= 2
            && let redis::Value::Bulk(data) = &arr[1]
        {
            for row in data {
                if let redis::Value::Bulk(cols) = row
                    && cols.len() >= 6
                {
                    let kind = self.extract_labels(&cols[3]);
                    let role = self.extract_string(&cols[4]);
                    let distance = self.extract_int(&cols[5]) as u32;

                    // Calculate impact score
                    let distance_score = match distance {
                        1 => 40,
                        2 => 25,
                        _ => 15,
                    };
                    let role_score = match role.as_str() {
                        "Controller" | "Route" => 30,
                        "Service" => 25,
                        "Repository" => 20,
                        _ => 10,
                    };
                    let score = distance_score + role_score;

                    let severity = if score >= 80 {
                        "CRITICAL"
                    } else if score >= 60 {
                        "HIGH"
                    } else if score >= 40 {
                        "MEDIUM"
                    } else {
                        "LOW"
                    };

                    analysis.affected.push(AffectedNode {
                        name: self.extract_string(&cols[0]),
                        file_path: self.extract_string(&cols[1]),
                        start_line: self.extract_int(&cols[2]) as usize,
                        kind,
                        framework_role: if role.is_empty() { None } else { Some(role) },
                        distance,
                        confidence: impact_confidence(distance, None),
                        impact_score: score,
                        severity: severity.to_string(),
                        // Falkor uses a variable-length path query that does not
                        // expose the individual hop relation; set to None here.
                        // The CozoStore backend populates this accurately.
                        via_relation: None,
                    });

                    analysis.total_score += score;
                }
            }
        }

        // Sort by impact score descending
        analysis
            .affected
            .sort_by(|a, b| b.impact_score.cmp(&a.impact_score));

        Ok(analysis)
    }

    /// Get route handler trace - traces from HTTP route to database
    pub async fn get_route_trace(&self, route: &str, method: Option<&str>) -> Result<RouteTrace> {
        let method_filter = method
            .map(|m| format!(" AND n.framework_role CONTAINS '{}'", m))
            .unwrap_or_default();

        // Find route handler
        let handler_query = format!(
            "MATCH (n) WHERE n.framework_role CONTAINS '{}'{} \
             RETURN n.name, n.file_path, n.start_line, labels(n) LIMIT 1",
            self.escape_string(route),
            method_filter
        );

        let mut trace = RouteTrace {
            route: route.to_string(),
            method: method.map(String::from),
            handler: None,
            layers: Vec::new(),
        };

        // Extract handler
        if let Ok(redis::Value::Bulk(arr)) = self.query_raw(&handler_query).await
            && arr.len() >= 2
            && let redis::Value::Bulk(data) = &arr[1]
            && let Some(redis::Value::Bulk(cols)) = data.first()
            && cols.len() >= 4
        {
            trace.handler = Some(TraceNode {
                name: self.extract_string(&cols[0]),
                file_path: self.extract_string(&cols[1]),
                start_line: self.extract_int(&cols[2]) as usize,
                kind: self.extract_labels(&cols[3]),
                layer: "controller".to_string(),
            });
        }

        // Trace call chain from handler
        if let Some(handler) = &trace.handler {
            let trace_query = format!(
                "MATCH path = (start {{name: '{}'}})-[:CALLS*1..5]->(called) \
                 RETURN called.name, called.file_path, called.start_line, \
                        labels(called), called.framework_role",
                self.escape_string(&handler.name)
            );

            if let Ok(redis::Value::Bulk(arr)) = self.query_raw(&trace_query).await
                && arr.len() >= 2
                && let redis::Value::Bulk(data) = &arr[1]
            {
                for row in data {
                    if let redis::Value::Bulk(cols) = row
                        && cols.len() >= 5
                    {
                        let role = self.extract_string(&cols[4]);
                        let layer = self.classify_layer(&role, &self.extract_labels(&cols[3]));

                        trace.layers.push(TraceNode {
                            name: self.extract_string(&cols[0]),
                            file_path: self.extract_string(&cols[1]),
                            start_line: self.extract_int(&cols[2]) as usize,
                            kind: self.extract_labels(&cols[3]),
                            layer,
                        });
                    }
                }
            }
        }

        Ok(trace)
    }

    fn classify_layer(&self, role: &str, kind: &str) -> String {
        match role {
            r if r.contains("Controller") => "controller",
            r if r.contains("Service") => "service",
            r if r.contains("Repository") => "repository",
            _ => match kind {
                "CLASS" | "STRUCT" => "model",
                "FUNCTION" | "METHOD" => "logic",
                _ => "unknown",
            },
        }
        .to_string()
    }

    /// Find type usages - where a type/interface is used
    pub async fn get_type_usages(
        &self,
        type_name: &str,
        usage_kind: Option<&str>,
    ) -> Result<Vec<TypeUsage>> {
        let kind_filter = match usage_kind {
            Some("parameter") => " AND usage.context = 'parameter'",
            Some("return") => " AND usage.context = 'return'",
            Some("variable") => " AND usage.context = 'variable'",
            _ => "",
        };

        // Find direct type references
        let query = format!(
            "MATCH (user)-[:USES_TYPE]->(type {{name: '{}'}}) {} \
             RETURN user.name, user.file_path, user.start_line, labels(user)",
            self.escape_string(type_name),
            kind_filter
        );

        let mut usages = Vec::new();
        if let Ok(redis::Value::Bulk(arr)) = self.query_raw(&query).await
            && arr.len() >= 2
            && let redis::Value::Bulk(data) = &arr[1]
        {
            for row in data {
                if let redis::Value::Bulk(cols) = row
                    && cols.len() >= 4
                {
                    usages.push(TypeUsage {
                        user_name: self.extract_string(&cols[0]),
                        file_path: self.extract_string(&cols[1]),
                        start_line: self.extract_int(&cols[2]) as usize,
                        user_kind: self.extract_labels(&cols[3]),
                        usage_context: usage_kind.map(String::from),
                    });
                }
            }
        }
        Ok(usages)
    }

    // =====================================================================
    // KNOWLEDGE LAYER — Graph-backed persistent memory
    // =====================================================================

    /// Save a knowledge entry as a KNOWLEDGE node, linked to code nodes via ABOUT edges
    pub async fn knowledge_save(
        &self,
        subject: &str,
        note: &str,
        links: &[String],
        tags: &[String],
    ) -> Result<usize> {
        let esc_subj = self.escape_string(subject);
        let esc_note = self.escape_string(note);
        let tags_str = self.escape_string(&tags.join(","));
        let now = chrono::Utc::now().to_rfc3339();

        // MERGE: update if exists, create if not
        // FalkorDB doesn't support ON CREATE SET, so we do it in two steps
        let id_slug = esc_subj.replace(' ', "_").to_lowercase();
        let query = format!(
            "MERGE (k:KNOWLEDGE {{subject: '{}'}}) \
             SET k.note = '{}', k.tags = '{}', k.updated_at = '{}', \
             k.name = '{}', k.id = 'knowledge_{}' \
             RETURN k.subject",
            esc_subj, esc_note, tags_str, now, esc_subj, id_slug
        );
        self.execute_query(&query).await?;

        // Set created_at only if missing
        let created_q = format!(
            "MATCH (k:KNOWLEDGE {{subject: '{}'}}) \
             WHERE k.created_at IS NULL \
             SET k.created_at = '{}' \
             RETURN k.subject",
            esc_subj, now
        );
        let _ = self.execute_query_silent(&created_q).await;

        // Create ABOUT edges to linked code nodes
        for link in links {
            let esc_link = self.escape_string(link);
            // Match any node type by name, create edge from knowledge to it
            let edge_q = format!(
                "MATCH (k:KNOWLEDGE {{subject: '{}'}}), (n) \
                 WHERE n.name = '{}' AND NOT n:KNOWLEDGE \
                 MERGE (k)-[:ABOUT]->(n)",
                esc_subj, esc_link
            );
            let _ = self.execute_query_silent(&edge_q).await;
        }

        // Return total count
        let count_q = "MATCH (k:KNOWLEDGE) RETURN count(k)";
        let val = self.query_raw(count_q).await?;
        let count = self.extract_single_int(&val) as usize;
        Ok(count)
    }

    /// Read a single knowledge entry by subject, including linked nodes
    pub async fn knowledge_read(&self, subject: &str) -> Result<Option<KnowledgeNode>> {
        let esc = self.escape_string(subject);
        let query = format!(
            "MATCH (k:KNOWLEDGE {{subject: '{}'}}) \
             OPTIONAL MATCH (k)-[:ABOUT]->(linked) \
             RETURN k.subject, k.note, k.tags, k.created_at, k.updated_at, \
                    collect(DISTINCT linked.name)",
            esc
        );
        let val = self.query_raw(&query).await?;
        let mut nodes = self.parse_knowledge_rows(&val);
        Ok(nodes.pop())
    }

    /// Search knowledge entries by substring match in subject, note, or tags
    pub async fn knowledge_search(&self, query: &str) -> Result<Vec<KnowledgeNode>> {
        let esc = self.escape_string(&query.to_lowercase());
        let cypher = format!(
            "MATCH (k:KNOWLEDGE) \
             WHERE toLower(k.subject) CONTAINS '{}' \
                OR toLower(k.note) CONTAINS '{}' \
                OR toLower(k.tags) CONTAINS '{}' \
             OPTIONAL MATCH (k)-[:ABOUT]->(linked) \
             RETURN k.subject, k.note, k.tags, k.created_at, k.updated_at, \
                    collect(DISTINCT linked.name) \
             ORDER BY k.updated_at DESC",
            esc, esc, esc
        );
        let val = self.query_raw(&cypher).await?;
        Ok(self.parse_knowledge_rows(&val))
    }

    /// List all knowledge entries
    pub async fn knowledge_list(&self) -> Result<Vec<KnowledgeNode>> {
        let cypher = "MATCH (k:KNOWLEDGE) \
             OPTIONAL MATCH (k)-[:ABOUT]->(linked) \
             RETURN k.subject, k.note, k.tags, k.created_at, k.updated_at, \
                    collect(DISTINCT linked.name) \
             ORDER BY k.updated_at DESC";
        let val = self.query_raw(cypher).await?;
        Ok(self.parse_knowledge_rows(&val))
    }

    /// Delete a knowledge entry and all its edges
    pub async fn knowledge_delete(&self, subject: &str) -> Result<bool> {
        let esc = self.escape_string(subject);
        // First check if it exists
        let check = format!("MATCH (k:KNOWLEDGE {{subject: '{}'}}) RETURN count(k)", esc);
        let val = self.query_raw(&check).await?;
        let count = self.extract_single_int(&val);
        if count == 0 {
            return Ok(false);
        }
        let query = format!("MATCH (k:KNOWLEDGE {{subject: '{}'}}) DETACH DELETE k", esc);
        self.execute_query(&query).await?;
        Ok(true)
    }

    /// Get knowledge nodes linked to a specific code symbol
    pub async fn knowledge_for_symbol(&self, symbol_name: &str) -> Result<Vec<KnowledgeNode>> {
        let esc = self.escape_string(symbol_name);
        let cypher = format!(
            "MATCH (k:KNOWLEDGE)-[:ABOUT]->(n) \
             WHERE n.name = '{}' \
             OPTIONAL MATCH (k)-[:ABOUT]->(other) \
             RETURN k.subject, k.note, k.tags, k.created_at, k.updated_at, \
                    collect(DISTINCT other.name)",
            esc
        );
        let val = self.query_raw(&cypher).await?;
        Ok(self.parse_knowledge_rows(&val))
    }

    /// Parse knowledge rows from FalkorDB Bulk response
    fn parse_knowledge_rows(&self, val: &redis::Value) -> Vec<KnowledgeNode> {
        let mut results = Vec::new();
        if let redis::Value::Bulk(arr) = val
            && arr.len() >= 2
            && let redis::Value::Bulk(data) = &arr[1]
        {
            for row in data {
                if let redis::Value::Bulk(cols) = row
                    && cols.len() >= 6
                {
                    let subject = self.extract_string(&cols[0]);
                    if subject.is_empty() {
                        continue;
                    }
                    let tags_raw = self.extract_string(&cols[2]);
                    let tags: Vec<String> = if tags_raw.is_empty() {
                        vec![]
                    } else {
                        tags_raw
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    };
                    let linked = self.extract_string_list(&cols[5]);
                    results.push(KnowledgeNode {
                        subject,
                        note: self.extract_string(&cols[1]),
                        tags,
                        linked_nodes: linked,
                        created_at: self.extract_string(&cols[3]),
                        updated_at: self.extract_string(&cols[4]),
                    });
                }
            }
        }
        results
    }

    /// Extract a list of strings from a FalkorDB Bulk array (collect() results)
    fn extract_string_list(&self, val: &redis::Value) -> Vec<String> {
        match val {
            redis::Value::Bulk(arr) => arr
                .iter()
                .filter_map(|v| {
                    let s = self.extract_string(v);
                    if s.is_empty() || s == "NULL" {
                        None
                    } else {
                        Some(s)
                    }
                })
                .collect(),
            _ => vec![],
        }
    }

    /// Extract a single integer from a query result (for count queries)
    fn extract_single_int(&self, val: &redis::Value) -> i64 {
        if let redis::Value::Bulk(arr) = val
            && arr.len() >= 2
            && let redis::Value::Bulk(data) = &arr[1]
            && let Some(redis::Value::Bulk(cols)) = data.first()
            && let Some(col) = cols.first()
        {
            return self.extract_int(col);
        }
        0
    }

    // =========================================================================
    // SMELT — INSIGHT node CRUD
    // =========================================================================

    /// Save a smelted insight as an INSIGHT node, optionally linked to code nodes
    pub async fn insight_save(&self, triple: &SmeltTriple, source_hash: &str) -> Result<bool> {
        // Dedup: skip if same source_hash + subject + object already exists
        let esc_hash = self.escape_string(source_hash);
        let esc_subj = self.escape_string(&triple.subject);
        let esc_obj = self.escape_string(&triple.object);
        let esc_pred = self.escape_string(&triple.predicate);

        let dedup_q = format!(
            "MATCH (i:INSIGHT {{source_hash: '{}', subject: '{}', object: '{}'}}) RETURN count(i)",
            esc_hash, esc_subj, esc_obj
        );
        let val = self.query_raw(&dedup_q).await?;
        if self.extract_single_int(&val) > 0 {
            return Ok(false); // already smelted
        }

        // Determine tier based on confidence
        let tier: u8 = if triple.confidence > 0.8 {
            1
        } else if triple.confidence >= 0.5 {
            2
        } else {
            return Ok(false); // tier 3 = discard
        };

        let now = chrono::Utc::now().to_rfc3339();
        let id_slug = format!(
            "insight_{}_{}",
            esc_subj.replace(' ', "_"),
            esc_obj.replace(' ', "_")
        )
        .to_lowercase();
        let esc_id = self.escape_string(&id_slug);

        let query = format!(
            "CREATE (i:INSIGHT {{ \
                id: '{}', subject: '{}', predicate: '{}', object: '{}', \
                confidence: {}, tier: {}, recall_count: 0, \
                source_hash: '{}', created_at: '{}', \
                name: '{} {} {}' \
            }})",
            esc_id,
            esc_subj,
            esc_pred,
            esc_obj,
            triple.confidence,
            tier,
            esc_hash,
            now,
            esc_subj,
            esc_pred,
            esc_obj
        );
        self.execute_query(&query).await?;

        // Link to existing code nodes by exact name match (tier 1 only)
        if tier == 1 {
            for entity in [&triple.subject, &triple.object] {
                let esc_entity = self.escape_string(entity);
                let link_q = format!(
                    "MATCH (i:INSIGHT {{id: '{}'}}), (n) \
                     WHERE n.name = '{}' AND NOT n:INSIGHT AND NOT n:KNOWLEDGE \
                     MERGE (i)-[:ABOUT]->(n)",
                    esc_id, esc_entity
                );
                let _ = self.execute_query_silent(&link_q).await;
            }
        }

        Ok(true)
    }

    /// Query insights, optionally filtered by topic
    pub async fn insight_search(
        &self,
        query: &str,
        min_confidence: f64,
    ) -> Result<Vec<InsightNode>> {
        let cypher = if query.is_empty() {
            format!(
                "MATCH (i:INSIGHT) WHERE i.confidence >= {} \
                 OPTIONAL MATCH (i)-[:ABOUT]->(linked) \
                 RETURN i.id, i.subject, i.predicate, i.object, i.confidence, \
                        i.tier, i.recall_count, i.source_hash, i.created_at, \
                        collect(DISTINCT linked.name) \
                 ORDER BY i.confidence DESC, i.created_at DESC \
                 LIMIT 50",
                min_confidence
            )
        } else {
            let esc = self.escape_string(&query.to_lowercase());
            format!(
                "MATCH (i:INSIGHT) WHERE i.confidence >= {} \
                 AND (toLower(i.subject) CONTAINS '{}' \
                   OR toLower(i.object) CONTAINS '{}' \
                   OR toLower(i.predicate) CONTAINS '{}') \
                 OPTIONAL MATCH (i)-[:ABOUT]->(linked) \
                 RETURN i.id, i.subject, i.predicate, i.object, i.confidence, \
                        i.tier, i.recall_count, i.source_hash, i.created_at, \
                        collect(DISTINCT linked.name) \
                 ORDER BY i.confidence DESC, i.created_at DESC \
                 LIMIT 50",
                min_confidence, esc, esc, esc
            )
        };

        let val = self.query_raw(&cypher).await?;
        Ok(self.parse_insight_rows(&val))
    }

    /// Get insights linked to a specific code symbol (for code_related integration)
    pub async fn insights_for_symbol(&self, symbol_name: &str) -> Result<Vec<InsightNode>> {
        let esc = self.escape_string(symbol_name);
        let cypher = format!(
            "MATCH (i:INSIGHT)-[:ABOUT]->(n) \
             WHERE n.name = '{}' AND i.tier = 1 \
             OPTIONAL MATCH (i)-[:ABOUT]->(other) \
             RETURN i.id, i.subject, i.predicate, i.object, i.confidence, \
                    i.tier, i.recall_count, i.source_hash, i.created_at, \
                    collect(DISTINCT other.name) \
             ORDER BY i.confidence DESC",
            esc
        );
        let val = self.query_raw(&cypher).await?;

        // Increment recall_count for surfaced insights
        let insights = self.parse_insight_rows(&val);
        for insight in &insights {
            let bump_q = format!(
                "MATCH (i:INSIGHT {{id: '{}'}}) SET i.recall_count = i.recall_count + 1",
                self.escape_string(&insight.id)
            );
            let _ = self.execute_query_silent(&bump_q).await;
        }
        Ok(insights)
    }

    /// Prune old, never-recalled insights
    pub async fn insight_prune(&self, _max_age_days: u32, min_confidence: f64) -> Result<usize> {
        // Count before
        let count_q = "MATCH (i:INSIGHT) RETURN count(i)";
        let val = self.query_raw(count_q).await?;
        let before = self.extract_single_int(&val) as usize;

        // Delete tier-2 insights that were never recalled
        // Tier 1 (high confidence, linked) is always protected from pruning
        let prune_t2 = "MATCH (i:INSIGHT) \
             WHERE i.tier >= 2 AND i.recall_count = 0 \
             DETACH DELETE i";
        self.execute_query(prune_t2).await?;

        // Delete tier-1 insights below the confidence threshold that were never recalled
        let prune_low_conf = format!(
            "MATCH (i:INSIGHT) \
             WHERE i.tier = 1 AND i.recall_count = 0 AND i.confidence < {} \
             DETACH DELETE i",
            min_confidence
        );
        self.execute_query(&prune_low_conf).await?;

        let val2 = self.query_raw(count_q).await?;
        let after = self.extract_single_int(&val2) as usize;
        Ok(before.saturating_sub(after))
    }

    /// Get insight stats
    pub async fn insight_stats(&self) -> Result<(usize, usize, usize)> {
        let t1_q = "MATCH (i:INSIGHT {tier: 1}) RETURN count(i)";
        let t2_q = "MATCH (i:INSIGHT {tier: 2}) RETURN count(i)";
        let linked_q = "MATCH (i:INSIGHT)-[:ABOUT]->() RETURN count(DISTINCT i)";

        let t1 = self.extract_single_int(&self.query_raw(t1_q).await?) as usize;
        let t2 = self.extract_single_int(&self.query_raw(t2_q).await?) as usize;
        let linked = self.extract_single_int(&self.query_raw(linked_q).await?) as usize;
        Ok((t1, t2, linked))
    }

    /// Parse INSIGHT rows from FalkorDB response
    fn parse_insight_rows(&self, val: &redis::Value) -> Vec<InsightNode> {
        let mut results = Vec::new();
        if let redis::Value::Bulk(arr) = val
            && arr.len() >= 2
            && let redis::Value::Bulk(data) = &arr[1]
        {
            for row in data {
                if let redis::Value::Bulk(cols) = row
                    && cols.len() >= 10
                {
                    let id = self.extract_string(&cols[0]);
                    if id.is_empty() {
                        continue;
                    }
                    results.push(InsightNode {
                        id,
                        subject: self.extract_string(&cols[1]),
                        predicate: self.extract_string(&cols[2]),
                        object: self.extract_string(&cols[3]),
                        confidence: {
                            let v = self.extract_string(&cols[4]);
                            v.parse::<f64>().unwrap_or(0.0)
                        },
                        tier: self.extract_int(&cols[5]) as u8,
                        recall_count: self.extract_int(&cols[6]) as u32,
                        source_hash: self.extract_string(&cols[7]),
                        created_at: self.extract_string(&cols[8]),
                        linked_nodes: self.extract_string_list(&cols[9]),
                    });
                }
            }
        }
        results
    }

    // ────────────────────────────────────────────────────────────
    //  Embeddings for FalkorDB
    //
    //  Stored as `:Embedding` nodes with a JSON-serialized vector in the
    //  `vector_json` property. Brute-force cosine is computed client-side —
    //  same approach as Cozo. FalkorDB's native vector type could give us
    //  server-side cosine via `vec.cosineDistance(...)` but JSON strings
    //  work universally and keep the API simple for v1.
    // ────────────────────────────────────────────────────────────

    pub async fn upsert_embedding(
        &self,
        symbol_id: &str,
        model: &str,
        vector: &[f32],
        hash: &str,
    ) -> Result<()> {
        let vec_json = serde_json::to_string(vector)?;
        let now = chrono::Utc::now().to_rfc3339();
        let query = format!(
            "MERGE (e:Embedding {{symbol_id: '{}'}}) \
             SET e.model = '{}', e.vector_json = '{}', e.hash = '{}', \
                 e.dim = {}, e.updated_at = '{}'",
            self.escape_string(symbol_id),
            self.escape_string(model),
            self.escape_string(&vec_json),
            self.escape_string(hash),
            vector.len(),
            self.escape_string(&now),
        );
        self.query_raw(&query).await?;
        Ok(())
    }

    pub async fn get_embedding_hash(&self, symbol_id: &str, model: &str) -> Result<Option<String>> {
        let query = format!(
            "MATCH (e:Embedding {{symbol_id: '{}', model: '{}'}}) RETURN e.hash LIMIT 1",
            self.escape_string(symbol_id),
            self.escape_string(model)
        );
        let result = self.query_raw(&query).await?;
        Ok(Self::extract_first_string_cell(&result))
    }

    pub async fn load_embeddings_for_model(&self, model: &str) -> Result<Vec<(String, Vec<f32>)>> {
        let query = format!(
            "MATCH (e:Embedding {{model: '{}'}}) RETURN e.symbol_id, e.vector_json",
            self.escape_string(model)
        );
        let result = self.query_raw(&query).await?;
        let mut out = Vec::new();
        if let redis::Value::Bulk(arr) = result
            && arr.len() >= 2
            && let redis::Value::Bulk(rows) = &arr[1]
        {
            for row in rows {
                if let redis::Value::Bulk(cols) = row
                    && cols.len() >= 2
                {
                    let sid = self.extract_string(&cols[0]);
                    let vec_json = self.extract_string(&cols[1]);
                    if !sid.is_empty()
                        && !vec_json.is_empty()
                        && let Ok(vec) = serde_json::from_str::<Vec<f32>>(&vec_json)
                    {
                        out.push((sid, vec));
                    }
                }
            }
        }
        Ok(out)
    }

    pub async fn embedding_count(&self, model: &str) -> Result<usize> {
        let query = format!(
            "MATCH (e:Embedding {{model: '{}'}}) RETURN count(e)",
            self.escape_string(model)
        );
        let result = self.query_raw(&query).await?;
        if let redis::Value::Bulk(arr) = result
            && arr.len() >= 2
            && let redis::Value::Bulk(rows) = &arr[1]
            && let Some(redis::Value::Bulk(cols)) = rows.first()
            && let Some(v) = cols.first()
        {
            return Ok(self.extract_int(v) as usize);
        }
        Ok(0)
    }

    pub async fn wipe_embeddings(&self) -> Result<()> {
        self.query_raw("MATCH (e:Embedding) DELETE e").await?;
        Ok(())
    }

    /// Pull symbols suitable for embedding — functions, methods, classes, structs.
    pub async fn query_symbols_for_embedding(
        &self,
    ) -> Result<Vec<(String, String, String, String, String)>> {
        let query = "MATCH (n) \
                     WHERE labels(n)[0] IN ['FUNCTION', 'METHOD', 'CLASS', 'STRUCT'] \
                     RETURN n.id, n.name, labels(n)[0], n.file_path, n.signature \
                     LIMIT 5000";
        let result = self.query_raw(query).await?;
        let mut out = Vec::new();
        if let redis::Value::Bulk(arr) = result
            && arr.len() >= 2
            && let redis::Value::Bulk(rows) = &arr[1]
        {
            for row in rows {
                if let redis::Value::Bulk(cols) = row
                    && cols.len() >= 5
                {
                    let id = self.extract_string(&cols[0]);
                    let name = self.extract_string(&cols[1]);
                    let kind = self.extract_string(&cols[2]);
                    let file = self.extract_string(&cols[3]);
                    let sig = self.extract_string(&cols[4]);
                    if !id.is_empty() && !name.is_empty() {
                        out.push((id, name, kind, file, sig));
                    }
                }
            }
        }
        Ok(out)
    }

    pub async fn get_symbol_meta(
        &self,
        symbol_id: &str,
    ) -> Result<Option<(String, String, String, i64, String)>> {
        let query = format!(
            "MATCH (n {{id: '{}'}}) \
             RETURN n.name, labels(n)[0], n.file_path, n.start_line, n.signature \
             LIMIT 1",
            self.escape_string(symbol_id)
        );
        let result = self.query_raw(&query).await?;
        if let redis::Value::Bulk(arr) = result
            && arr.len() >= 2
            && let redis::Value::Bulk(rows) = &arr[1]
            && let Some(redis::Value::Bulk(cols)) = rows.first()
            && cols.len() >= 5
        {
            let name = self.extract_string(&cols[0]);
            let kind = self.extract_string(&cols[1]);
            let file = self.extract_string(&cols[2]);
            let line = self.extract_int(&cols[3]);
            let sig = self.extract_string(&cols[4]);
            return Ok(Some((name, kind, file, line, sig)));
        }
        Ok(None)
    }

    /// Helper: extract a single string cell from a `RETURN x LIMIT 1` result.
    fn extract_first_string_cell(result: &redis::Value) -> Option<String> {
        if let redis::Value::Bulk(arr) = result
            && arr.len() >= 2
            && let redis::Value::Bulk(rows) = &arr[1]
            && let Some(redis::Value::Bulk(cols)) = rows.first()
            && let Some(cell) = cols.first()
        {
            return match cell {
                redis::Value::Data(b) => {
                    let s = String::from_utf8_lossy(b).to_string();
                    if s.is_empty() { None } else { Some(s) }
                }
                _ => None,
            };
        }
        None
    }

    // ────────────────────────────────────────────────────────────
    //  Biographies — one `:Biography` node per (entity_id, level).
    //  The narrative vector is stored as a JSON string, mirroring the
    //  `:Embedding` node's `vector_json` approach.
    // ────────────────────────────────────────────────────────────

    /// Insert or replace the biography for an entity at a given level.
    pub async fn upsert_biography(
        &self,
        entity_id: &str,
        level: &str,
        bio_text: &str,
        bio_vector: &[f32],
        bio_hash: &str,
        bio_model: &str,
    ) -> Result<()> {
        let vec_json = serde_json::to_string(bio_vector)?;
        let now = chrono::Utc::now().to_rfc3339();
        let query = format!(
            "MERGE (b:Biography {{entity_id: '{}', level: '{}'}}) \
             SET b.bio_text = '{}', b.bio_vector_json = '{}', b.bio_hash = '{}', \
                 b.bio_model = '{}', b.bio_updated_at = '{}'",
            self.escape_string(entity_id),
            self.escape_string(level),
            self.escape_string(bio_text),
            self.escape_string(&vec_json),
            self.escape_string(bio_hash),
            self.escape_string(bio_model),
            self.escape_string(&now),
        );
        self.query_raw(&query).await?;
        Ok(())
    }

    /// Fetch the stored biography for an entity at a given level, if any.
    pub async fn get_biography(
        &self,
        entity_id: &str,
        level: &str,
    ) -> Result<Option<crate::backend::Biography>> {
        let query = format!(
            "MATCH (b:Biography {{entity_id: '{}', level: '{}'}}) \
             RETURN b.bio_text, b.bio_vector_json, b.bio_hash, b.bio_model, b.bio_updated_at \
             LIMIT 1",
            self.escape_string(entity_id),
            self.escape_string(level),
        );
        let result = self.query_raw(&query).await?;
        if let redis::Value::Bulk(arr) = result
            && arr.len() >= 2
            && let redis::Value::Bulk(rows) = &arr[1]
            && let Some(redis::Value::Bulk(cols)) = rows.first()
            && cols.len() >= 5
        {
            let bio_text = self.extract_string(&cols[0]);
            let vec_json = self.extract_string(&cols[1]);
            let bio_hash = self.extract_string(&cols[2]);
            let bio_model = self.extract_string(&cols[3]);
            let bio_updated_at = self.extract_string(&cols[4]);
            let bio_vector = serde_json::from_str::<Vec<f32>>(&vec_json).unwrap_or_default();
            return Ok(Some(crate::backend::Biography {
                entity_id: entity_id.to_string(),
                level: level.to_string(),
                bio_text,
                bio_vector,
                bio_hash,
                bio_model,
                bio_updated_at,
            }));
        }
        Ok(None)
    }

    /// Fetch just the stored `bio_hash` — the cheap gating primitive.
    pub async fn get_biography_hash(&self, entity_id: &str, level: &str) -> Result<Option<String>> {
        let query = format!(
            "MATCH (b:Biography {{entity_id: '{}', level: '{}'}}) RETURN b.bio_hash LIMIT 1",
            self.escape_string(entity_id),
            self.escape_string(level),
        );
        let result = self.query_raw(&query).await?;
        Ok(Self::extract_first_string_cell(&result))
    }
}

/// Knowledge node stored in graph
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct KnowledgeNode {
    pub subject: String,
    pub note: String,
    pub tags: Vec<String>,
    pub linked_nodes: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Smelted insight — auto-extracted from prose, stored as graph node
#[derive(Debug, Clone, serde::Serialize)]
pub struct InsightNode {
    pub id: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub confidence: f64,
    pub tier: u8, // 1=high (linked, surfaces), 2=medium (stored, no auto-surface), 3=discarded
    pub recall_count: u32,
    pub source_hash: String,
    pub linked_nodes: Vec<String>,
    pub created_at: String,
}

/// A single triple extracted by the LLM from prose
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct SmeltTriple {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    #[serde(default = "default_confidence")]
    pub confidence: f64,
}

fn default_confidence() -> f64 {
    0.7
}

/// Reference to a symbol in code
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct SymbolReference {
    pub name: String,
    pub file_path: String,
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub ref_type: String,
}

/// Impact analysis result
#[derive(Debug, Clone)]
pub struct ImpactAnalysis {
    pub target_name: String,
    pub target_file: String,
    pub target_line: usize,
    pub target_kind: String,
    pub affected: Vec<AffectedNode>,
    pub total_score: u32,
}

/// A node affected by a change
#[derive(Debug, Clone)]
pub struct AffectedNode {
    pub name: String,
    pub file_path: String,
    pub start_line: usize,
    pub kind: String,
    pub framework_role: Option<String>,
    pub distance: u32,
    pub impact_score: u32,
    pub severity: String,
    /// The edge relation type through which this node was reached during BFS
    /// (e.g. "CALLS", "HAS_METHOD", "EXTENDS", "IMPLEMENTS"). None when the
    /// backend does not surface per-hop relation (e.g. Falkor path queries).
    pub via_relation: Option<String>,
    pub confidence: f32,
}

/// Certainty (0.0-1.0) that an impacted node is genuinely affected: decays with BFS
/// distance and weights by the edge relation it was reached through. Distinct from
/// severity (how bad) and impact_score (how much).
pub(crate) fn impact_confidence(distance: u32, via_relation: Option<&str>) -> f32 {
    let distance_decay: f32 = match distance {
        0 | 1 => 1.0,
        2 => 0.7,
        3 => 0.45,
        _ => 0.3,
    };
    let relation_base: f32 = match via_relation {
        Some("CALLS") => 1.0,
        Some("HAS_METHOD") => 0.95,
        Some("EXTENDS") | Some("IMPLEMENTS") => 0.9,
        Some(_) => 0.8,
        None => 0.7,
    };
    (relation_base * distance_decay).clamp(0.05, 1.0)
}

/// Route trace from HTTP handler to database
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct RouteTrace {
    pub route: String,
    pub method: Option<String>,
    pub handler: Option<TraceNode>,
    pub layers: Vec<TraceNode>,
}

/// Node in a trace
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TraceNode {
    pub name: String,
    pub file_path: String,
    pub start_line: usize,
    pub kind: String,
    pub layer: String,
}

/// Type usage location
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TypeUsage {
    pub user_name: String,
    pub file_path: String,
    pub start_line: usize,
    pub user_kind: String,
    pub usage_context: Option<String>,
}

#[cfg(test)]
mod store_tests {
    use super::*;

    fn data(s: &str) -> redis::Value {
        redis::Value::Data(s.as_bytes().to_vec())
    }

    // ---- extract_first_string_cell: parses `RETURN x LIMIT 1` shaped results ----

    #[test]
    fn first_string_cell_reads_data_value() {
        // FalkorDB shape: [header, [ [ Data("hello") ] ]]
        let val = redis::Value::Bulk(vec![
            redis::Value::Bulk(vec![]),
            redis::Value::Bulk(vec![redis::Value::Bulk(vec![data("hello")])]),
        ]);
        assert_eq!(
            GraphStore::extract_first_string_cell(&val),
            Some("hello".to_string())
        );
    }

    #[test]
    fn first_string_cell_empty_string_is_none() {
        let val = redis::Value::Bulk(vec![
            redis::Value::Bulk(vec![]),
            redis::Value::Bulk(vec![redis::Value::Bulk(vec![data("")])]),
        ]);
        assert_eq!(GraphStore::extract_first_string_cell(&val), None);
    }

    #[test]
    fn first_string_cell_non_data_cell_is_none() {
        // An Int cell must not match the Data arm.
        let val = redis::Value::Bulk(vec![
            redis::Value::Bulk(vec![]),
            redis::Value::Bulk(vec![redis::Value::Bulk(vec![redis::Value::Int(7)])]),
        ]);
        assert_eq!(GraphStore::extract_first_string_cell(&val), None);
    }

    #[test]
    fn first_string_cell_missing_rows_is_none() {
        // arr.len() < 2 — no data section.
        let val = redis::Value::Bulk(vec![redis::Value::Bulk(vec![])]);
        assert_eq!(GraphStore::extract_first_string_cell(&val), None);
    }

    #[test]
    fn first_string_cell_non_bulk_is_none() {
        assert_eq!(
            GraphStore::extract_first_string_cell(&redis::Value::Nil),
            None
        );
    }

    // ---- SmeltTriple serde + default confidence ----

    #[test]
    fn smelt_triple_defaults_confidence_when_absent() {
        let t: SmeltTriple =
            serde_json::from_str(r#"{"subject":"A","predicate":"calls","object":"B"}"#).unwrap();
        assert!((t.confidence - default_confidence()).abs() < f64::EPSILON);
        assert!((t.confidence - 0.7).abs() < 1e-9);
        assert_eq!(t.subject, "A");
        assert_eq!(t.predicate, "calls");
        assert_eq!(t.object, "B");
    }

    #[test]
    fn smelt_triple_uses_explicit_confidence() {
        let t: SmeltTriple = serde_json::from_str(
            r#"{"subject":"A","predicate":"calls","object":"B","confidence":0.92}"#,
        )
        .unwrap();
        assert!((t.confidence - 0.92).abs() < 1e-9);
    }

    #[test]
    fn smelt_triple_round_trips_through_json() {
        let t = SmeltTriple {
            subject: "Compressor".into(),
            predicate: "compresses".into(),
            object: "Payload".into(),
            confidence: 0.5,
        };
        let json = serde_json::to_string(&t).unwrap();
        let back: SmeltTriple = serde_json::from_str(&json).unwrap();
        assert_eq!(back.subject, t.subject);
        assert_eq!(back.predicate, t.predicate);
        assert_eq!(back.object, t.object);
        assert!((back.confidence - t.confidence).abs() < 1e-9);
    }

    #[test]
    fn smelt_triple_missing_required_field_errors() {
        // `subject` has no serde default, so this must fail to parse.
        let r = serde_json::from_str::<SmeltTriple>(r#"{"predicate":"x","object":"y"}"#);
        assert!(r.is_err());
    }

    // ---- InsightNode serialization ----

    #[test]
    fn insight_node_serializes_numeric_fields() {
        let n = InsightNode {
            id: "insight_a_b".into(),
            subject: "A".into(),
            predicate: "uses".into(),
            object: "B".into(),
            confidence: 0.83,
            tier: 1,
            recall_count: 3,
            source_hash: "deadbeef".into(),
            linked_nodes: vec!["foo".into()],
            created_at: "2026-01-01T00:00:00Z".into(),
        };
        let v = serde_json::to_value(&n).unwrap();
        assert_eq!(v["tier"], 1);
        assert_eq!(v["recall_count"], 3);
        assert!(v["confidence"].is_number());
        assert_eq!(v["linked_nodes"][0], "foo");
    }
}
