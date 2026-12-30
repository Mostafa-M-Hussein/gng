//! Web server for live graph visualization. Backend-agnostic — works against
//! both the embedded local store and the shared graph service.

use crate::backend::{self, Store};
use crate::config::Config;
use crate::project::ProjectRegistry;
use axum::{
    Router,
    extract::{Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Json},
    routing::get,
};
use serde::Serialize;
use std::collections::HashMap as StdHashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tower_http::cors::{Any, CorsLayer};
use tracing::info;

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<RwLock<Store>>,
    #[allow(dead_code)]
    pub config: Config,
}

#[derive(Serialize)]
struct GraphData {
    nodes: Vec<NodeData>,
    edges: Vec<EdgeData>,
    stats: StatsData,
}

#[derive(Serialize)]
struct NodeData {
    id: String,
    label: String,
    #[serde(rename = "type")]
    node_type: String,
    file_path: String,
    start_line: i64,
    end_line: i64,
}

#[derive(Serialize)]
struct EdgeData {
    from: String,
    to: String,
    label: String,
}

#[derive(Serialize)]
struct StatsData {
    total_nodes: usize,
    total_edges: usize,
    files: usize,
    functions: usize,
    classes: usize,
    methods: usize,
}

pub async fn run_server(config: Config, store: Store, port: u16) -> anyhow::Result<()> {
    let state = AppState {
        store: Arc::new(RwLock::new(store)),
        config,
    };

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/graph", get(graph_handler))
        .route("/api/stats", get(stats_handler))
        .route("/api/projects", get(projects_handler))
        .layer(cors)
        .with_state(state);

    // Default to loopback: a bare `gng serve` must not expose every indexed
    // project's code-graph metadata (file paths, symbol names) to the whole
    // network. Opt into all interfaces with GL_SERVE_HOST=0.0.0.0 for an
    // intentionally shared dashboard.
    let host = std::env::var("GL_SERVE_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let addr = format!("{host}:{}", port);
    info!("Starting visualization server, binding {}", addr);
    info!("Open http://localhost:{} in your browser", port);

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

async fn index_handler() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn graph_handler(
    State(state): State<AppState>,
    Query(params): Query<StdHashMap<String, String>>,
) -> impl IntoResponse {
    if let Some(graph_name) = params.get("graph") {
        if let Ok(registry) = ProjectRegistry::load().await
            && let Some(project) = registry
                .projects
                .iter()
                .find(|p| &p.graph_name == graph_name)
        {
            // Read the target project's backend selection.
            let project_config =
                match crate::project::ProjectConfig::load_or_create(&project.path).await {
                    Ok(c) => c,
                    Err(e) => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("Could not read project config: {}", e),
                        )
                            .into_response();
                    }
                };
            let cfg = crate::config::Config {
                watch_path: project.path.clone(),
                redis_host: project_config.redis_host.clone(),
                redis_port: project.redis_port,
                graph_name: graph_name.clone(),
                flush_interval_ms: 100,
                exclude_patterns: vec![],
            };
            match backend::open_store(&project_config.backend, &project.path, &cfg).await {
                Ok(temp_store) => {
                    return match fetch_graph_data(&temp_store).await {
                        Ok(data) => Json(data).into_response(),
                        Err(e) => {
                            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
                        }
                    };
                }
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Could not open graph: {}", e),
                    )
                        .into_response();
                }
            }
        }
        return (
            StatusCode::NOT_FOUND,
            format!("Graph '{}' not found", graph_name),
        )
            .into_response();
    }

    let store = state.store.read().await;
    match fetch_graph_data(&store).await {
        Ok(data) => Json(data).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn stats_handler(State(state): State<AppState>) -> impl IntoResponse {
    let store = state.store.read().await;

    match store.get_stats().await {
        Ok(stats) => Json(serde_json::json!({
            "nodes": stats.nodes,
            "edges": stats.edges,
        }))
        .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn projects_handler() -> impl IntoResponse {
    match ProjectRegistry::load().await {
        Ok(registry) => {
            let projects: Vec<_> = registry
                .projects
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "name": p.name,
                        "path": p.path.to_string_lossy(),
                        "graph_name": p.graph_name,
                        "redis_port": p.redis_port,
                    })
                })
                .collect();
            Json(serde_json::json!({ "projects": projects })).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn fetch_graph_data(store: &Store) -> anyhow::Result<GraphData> {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();

    // Fetch nodes
    let node_data = store.query_all_nodes().await?;
    let mut files = 0;
    let mut functions = 0;
    let mut classes = 0;
    let mut methods = 0;

    for (id, name, node_type, file_path, start_line, end_line) in node_data {
        match node_type.as_str() {
            "FILE" => files += 1,
            "FUNCTION" => functions += 1,
            "CLASS" => classes += 1,
            "METHOD" => methods += 1,
            _ => {}
        }

        nodes.push(NodeData {
            id,
            label: name,
            node_type,
            file_path,
            start_line,
            end_line,
        });
    }

    // Fetch edges
    let edge_data = store.query_all_edges().await?;
    for (from, to, relation, _) in edge_data {
        edges.push(EdgeData {
            from,
            to,
            label: relation,
        });
    }

    Ok(GraphData {
        stats: StatsData {
            total_nodes: nodes.len(),
            total_edges: edges.len(),
            files,
            functions,
            classes,
            methods,
        },
        nodes,
        edges,
    })
}

const INDEX_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Code Graph Visualizer</title>
    <script src="https://unpkg.com/vis-network/standalone/umd/vis-network.min.js"></script>
    <style>
        * { margin: 0; padding: 0; box-sizing: border-box; }
        body {
            font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif;
            background: #0d1117;
            color: #c9d1d9;
            height: 100vh;
            display: flex;
            flex-direction: column;
        }
        .header {
            background: #161b22;
            padding: 12px 20px;
            display: flex;
            justify-content: space-between;
            align-items: center;
            border-bottom: 1px solid #30363d;
        }
        .header h1 {
            font-size: 18px;
            font-weight: 600;
            color: #f0f6fc;
        }
        .controls {
            display: flex;
            gap: 12px;
            align-items: center;
        }
        .search-box {
            background: #0d1117;
            border: 1px solid #30363d;
            border-radius: 6px;
            padding: 6px 12px;
            color: #c9d1d9;
            width: 250px;
        }
        .search-box:focus {
            outline: none;
            border-color: #58a6ff;
        }
        .btn {
            background: #21262d;
            border: 1px solid #30363d;
            border-radius: 6px;
            padding: 6px 12px;
            color: #c9d1d9;
            cursor: pointer;
            font-size: 13px;
        }
        .btn:hover { background: #30363d; }
        .btn.active { background: #238636; border-color: #238636; }
        .stats {
            display: flex;
            gap: 16px;
            font-size: 13px;
        }
        .stat {
            display: flex;
            align-items: center;
            gap: 4px;
        }
        .stat-value {
            font-weight: 600;
            color: #58a6ff;
        }
        .main {
            display: flex;
            flex: 1;
            overflow: hidden;
        }
        .sidebar {
            width: 280px;
            background: #161b22;
            border-right: 1px solid #30363d;
            display: flex;
            flex-direction: column;
            overflow: hidden;
        }
        .sidebar-section {
            padding: 12px;
            border-bottom: 1px solid #30363d;
        }
        .sidebar-title {
            font-size: 12px;
            font-weight: 600;
            text-transform: uppercase;
            color: #8b949e;
            margin-bottom: 8px;
        }
        .filter-group {
            display: flex;
            flex-wrap: wrap;
            gap: 6px;
        }
        .filter-btn {
            background: #21262d;
            border: 1px solid #30363d;
            border-radius: 12px;
            padding: 4px 10px;
            font-size: 12px;
            color: #8b949e;
            cursor: pointer;
        }
        .filter-btn:hover { border-color: #8b949e; }
        .filter-btn.active { background: #388bfd26; border-color: #58a6ff; color: #58a6ff; }
        .node-list {
            flex: 1;
            overflow-y: auto;
            padding: 8px;
        }
        .node-item {
            padding: 8px 10px;
            border-radius: 6px;
            cursor: pointer;
            font-size: 13px;
            display: flex;
            align-items: center;
            gap: 8px;
        }
        .node-item:hover { background: #21262d; }
        .node-item.selected { background: #388bfd26; }
        .node-icon {
            width: 8px;
            height: 8px;
            border-radius: 50%;
        }
        .graph-container {
            flex: 1;
            position: relative;
        }
        #graph {
            width: 100%;
            height: 100%;
        }
        .details-panel {
            position: absolute;
            bottom: 20px;
            right: 20px;
            width: 320px;
            background: #161b22;
            border: 1px solid #30363d;
            border-radius: 8px;
            padding: 16px;
            display: none;
        }
        .details-panel.visible { display: block; }
        .details-title {
            font-size: 14px;
            font-weight: 600;
            color: #f0f6fc;
            margin-bottom: 12px;
        }
        .details-row {
            display: flex;
            justify-content: space-between;
            font-size: 13px;
            padding: 4px 0;
        }
        .details-label { color: #8b949e; }
        .details-value { color: #c9d1d9; font-family: monospace; }
        .legend {
            display: flex;
            gap: 12px;
            flex-wrap: wrap;
        }
        .legend-item {
            display: flex;
            align-items: center;
            gap: 6px;
            font-size: 12px;
        }
        .legend-color {
            width: 12px;
            height: 12px;
            border-radius: 3px;
        }
        .refresh-indicator {
            display: none;
            align-items: center;
            gap: 6px;
            font-size: 12px;
            color: #3fb950;
        }
        .refresh-indicator.active { display: flex; }
        .spinner {
            width: 12px;
            height: 12px;
            border: 2px solid #30363d;
            border-top-color: #3fb950;
            border-radius: 50%;
            animation: spin 1s linear infinite;
        }
        @keyframes spin { to { transform: rotate(360deg); } }
    </style>
</head>
<body>
    <div class="header">
        <h1>Code Graph Visualizer</h1>
        <div class="controls">
            <select class="search-box" id="projectSelect" style="width:180px" title="Registered projects (read-only)">
                <option value="">Loading projects...</option>
            </select>
            <span id="projectPath" style="font-size:11px;color:#8b949e;max-width:200px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap" title=""></span>
            <input type="text" class="search-box" id="search" placeholder="Search nodes...">
            <button class="btn" id="autoRefresh">Auto-refresh</button>
            <button class="btn" id="fitBtn">Fit View</button>
            <button class="btn" id="physicsBtn">Physics: ON</button>
            <div class="refresh-indicator" id="refreshIndicator">
                <div class="spinner"></div>
                <span>Refreshing...</span>
            </div>
        </div>
        <div class="stats" id="stats">
            <div class="stat">Nodes: <span class="stat-value" id="nodeCount">0</span></div>
            <div class="stat">Edges: <span class="stat-value" id="edgeCount">0</span></div>
            <div class="stat">Files: <span class="stat-value" id="fileCount">0</span></div>
            <div class="stat">Functions: <span class="stat-value" id="funcCount">0</span></div>
        </div>
    </div>
    <div class="main">
        <div class="sidebar">
            <div class="sidebar-section">
                <div class="sidebar-title">Filter by Type</div>
                <div class="filter-group" id="filters">
                    <button class="filter-btn active" data-type="all">All</button>
                    <button class="filter-btn" data-type="FILE">Files</button>
                    <button class="filter-btn" data-type="CLASS">Classes</button>
                    <button class="filter-btn" data-type="FUNCTION">Functions</button>
                    <button class="filter-btn" data-type="METHOD">Methods</button>
                    <button class="filter-btn" data-type="STRUCT">Structs</button>
                    <button class="filter-btn" data-type="IMPORT">Imports</button>
                </div>
            </div>
            <div class="sidebar-section">
                <div class="sidebar-title">Legend</div>
                <div class="legend">
                    <div class="legend-item"><div class="legend-color" style="background:#f97316"></div>File</div>
                    <div class="legend-item"><div class="legend-color" style="background:#8b5cf6"></div>Class</div>
                    <div class="legend-item"><div class="legend-color" style="background:#3b82f6"></div>Function</div>
                    <div class="legend-item"><div class="legend-color" style="background:#06b6d4"></div>Method</div>
                    <div class="legend-item"><div class="legend-color" style="background:#10b981"></div>Struct</div>
                    <div class="legend-item"><div class="legend-color" style="background:#6b7280"></div>Import</div>
                </div>
            </div>
            <div class="sidebar-title" style="padding:12px 12px 0">Nodes</div>
            <div class="node-list" id="nodeList"></div>
        </div>
        <div class="graph-container">
            <div id="graph"></div>
            <div class="details-panel" id="details">
                <div class="details-title" id="detailsTitle">Node Details</div>
                <div class="details-row"><span class="details-label">Type</span><span class="details-value" id="detailsType">-</span></div>
                <div class="details-row"><span class="details-label">File</span><span class="details-value" id="detailsFile">-</span></div>
                <div class="details-row"><span class="details-label">Lines</span><span class="details-value" id="detailsLines">-</span></div>
            </div>
        </div>
    </div>
    <script>
        const TYPE_COLORS = {
            FILE: '#f97316',
            CLASS: '#8b5cf6',
            FUNCTION: '#3b82f6',
            METHOD: '#06b6d4',
            STRUCT: '#10b981',
            ENUM: '#ec4899',
            INTERFACE: '#f59e0b',
            IMPORT: '#6b7280',
        };

        let network = null;
        let allNodes = [];
        let allEdges = [];
        let autoRefreshEnabled = false;
        let refreshInterval = null;
        let physicsEnabled = true;

        async function fetchGraph(graphName = null) {
            document.getElementById('refreshIndicator').classList.add('active');
            try {
                const url = graphName ? `/api/graph?graph=${encodeURIComponent(graphName)}` : '/api/graph';
                const res = await fetch(url);
                const data = await res.json();
                updateGraph(data);
            } catch (e) {
                console.error('Failed to fetch graph:', e);
            }
            document.getElementById('refreshIndicator').classList.remove('active');
        }

        function updateGraph(data) {
            // Update stats
            document.getElementById('nodeCount').textContent = data.stats.total_nodes;
            document.getElementById('edgeCount').textContent = data.stats.total_edges;
            document.getElementById('fileCount').textContent = data.stats.files;
            document.getElementById('funcCount').textContent = data.stats.functions;

            // Store data
            allNodes = data.nodes.map(n => ({
                id: n.id,
                label: n.label.length > 30 ? n.label.slice(-30) : n.label,
                title: `${n.type}: ${n.label}\n${n.file_path}:${n.start_line}`,
                color: TYPE_COLORS[n.type] || '#6b7280',
                type: n.type,
                file_path: n.file_path,
                start_line: n.start_line,
                end_line: n.end_line,
                fullLabel: n.label,
            }));

            allEdges = data.edges.map((e, i) => ({
                id: i,
                from: e.from,
                to: e.to,
                label: e.label,
                arrows: 'to',
                color: { color: '#30363d', highlight: '#58a6ff' },
            }));

            // Update node list
            updateNodeList(allNodes);

            // Create or update network
            if (!network) {
                createNetwork();
            } else {
                network.setData({
                    nodes: new vis.DataSet(allNodes),
                    edges: new vis.DataSet(allEdges)
                });
            }
        }

        function createNetwork() {
            const container = document.getElementById('graph');
            const options = {
                nodes: {
                    shape: 'dot',
                    size: 12,
                    font: { size: 11, color: '#c9d1d9' },
                    borderWidth: 2,
                    shadow: true,
                },
                edges: {
                    width: 1,
                    font: { size: 9, color: '#8b949e', strokeWidth: 0 },
                    smooth: { type: 'continuous' },
                },
                physics: {
                    enabled: true,
                    solver: 'forceAtlas2Based',
                    forceAtlas2Based: {
                        gravitationalConstant: -30,
                        centralGravity: 0.005,
                        springLength: 100,
                        damping: 0.5,
                    },
                    stabilization: { iterations: 100 },
                },
                interaction: {
                    hover: true,
                    tooltipDelay: 100,
                },
            };

            network = new vis.Network(container, {
                nodes: new vis.DataSet(allNodes),
                edges: new vis.DataSet(allEdges)
            }, options);

            network.on('click', (params) => {
                if (params.nodes.length > 0) {
                    const nodeId = params.nodes[0];
                    const node = allNodes.find(n => n.id === nodeId);
                    showDetails(node);
                } else {
                    hideDetails();
                }
            });
        }

        function updateNodeList(nodes) {
            const list = document.getElementById('nodeList');
            const filter = document.querySelector('.filter-btn.active').dataset.type;
            const search = document.getElementById('search').value.toLowerCase();

            const filtered = nodes.filter(n => {
                if (filter !== 'all' && n.type !== filter) return false;
                if (search && !n.fullLabel.toLowerCase().includes(search)) return false;
                return true;
            });

            list.innerHTML = filtered.slice(0, 100).map(n => `
                <div class="node-item" data-id="${n.id}">
                    <div class="node-icon" style="background:${n.color}"></div>
                    <span>${n.fullLabel.length > 25 ? '...' + n.fullLabel.slice(-25) : n.fullLabel}</span>
                </div>
            `).join('');

            list.querySelectorAll('.node-item').forEach(item => {
                item.addEventListener('click', () => {
                    const nodeId = item.dataset.id;
                    network.selectNodes([nodeId]);
                    network.focus(nodeId, { scale: 1.5, animation: true });
                    const node = allNodes.find(n => n.id === nodeId);
                    showDetails(node);
                });
            });
        }

        function showDetails(node) {
            if (!node) return;
            document.getElementById('details').classList.add('visible');
            document.getElementById('detailsTitle').textContent = node.fullLabel;
            document.getElementById('detailsType').textContent = node.type;
            document.getElementById('detailsFile').textContent = node.file_path.split('/').pop();
            document.getElementById('detailsLines').textContent = `${node.start_line} - ${node.end_line}`;
        }

        function hideDetails() {
            document.getElementById('details').classList.remove('visible');
        }

        // Filter buttons
        document.querySelectorAll('.filter-btn').forEach(btn => {
            btn.addEventListener('click', () => {
                document.querySelectorAll('.filter-btn').forEach(b => b.classList.remove('active'));
                btn.classList.add('active');
                applyFilters();
            });
        });

        function applyFilters() {
            const filter = document.querySelector('.filter-btn.active').dataset.type;
            const search = document.getElementById('search').value.toLowerCase();

            // Filter nodes for display
            const filteredNodes = allNodes.filter(n => {
                if (filter !== 'all' && n.type !== filter) return false;
                if (search && !n.fullLabel.toLowerCase().includes(search)) return false;
                return true;
            });

            // Filter edges - only show edges between visible nodes
            const visibleIds = new Set(filteredNodes.map(n => n.id));
            const filteredEdges = allEdges.filter(e =>
                visibleIds.has(e.from) && visibleIds.has(e.to)
            );

            // Update network
            network.setData({
                nodes: new vis.DataSet(filteredNodes),
                edges: new vis.DataSet(filteredEdges)
            });

            // Update node list
            updateNodeList(filteredNodes);
        }

        // Search
        document.getElementById('search').addEventListener('input', () => {
            applyFilters();
        });

        // Fit view
        document.getElementById('fitBtn').addEventListener('click', () => {
            network.fit({ animation: true });
        });

        // Physics toggle
        document.getElementById('physicsBtn').addEventListener('click', () => {
            physicsEnabled = !physicsEnabled;
            network.setOptions({ physics: { enabled: physicsEnabled } });
            document.getElementById('physicsBtn').textContent = `Physics: ${physicsEnabled ? 'ON' : 'OFF'}`;
        });

        // Auto-refresh toggle
        document.getElementById('autoRefresh').addEventListener('click', () => {
            autoRefreshEnabled = !autoRefreshEnabled;
            const btn = document.getElementById('autoRefresh');
            btn.classList.toggle('active', autoRefreshEnabled);

            if (autoRefreshEnabled) {
                refreshInterval = setInterval(fetchGraph, 3000);
            } else {
                clearInterval(refreshInterval);
            }
        });

        // Store projects data globally
        let projectsData = [];
        let currentProject = null;

        // Load projects list
        async function loadProjects() {
            try {
                const res = await fetch('/api/projects');
                const data = await res.json();
                projectsData = data.projects;
                const select = document.getElementById('projectSelect');

                // Find current project (match by checking which one the server is serving)
                // Include graph_name in options for API calls
                select.innerHTML = data.projects.map((p, i) =>
                    `<option value="${p.graph_name}" data-name="${p.name}" data-path="${p.path}" data-port="${p.redis_port}">${p.name}</option>`
                ).join('');

                // Set title and path for first project
                if (data.projects.length > 0) {
                    currentProject = data.projects[0];
                    document.title = `${currentProject.name} - Code Graph`;
                    updateProjectPath(currentProject);
                    // Load graph data for first project
                    fetchGraph(currentProject.graph_name);
                }
            } catch (e) {
                console.error('Failed to load projects:', e);
                document.getElementById('projectSelect').innerHTML = '<option>Current Project</option>';
            }
        }

        // Update path display
        function updateProjectPath(project) {
            const pathEl = document.getElementById('projectPath');
            if (project) {
                const shortPath = project.path.length > 30 ? '...' + project.path.slice(-30) : project.path;
                pathEl.textContent = shortPath;
                pathEl.title = project.path;
            }
        }

        // Project selector - load graph data for selected project
        document.getElementById('projectSelect').addEventListener('change', (e) => {
            const graphName = e.target.value;
            const selected = projectsData.find(p => p.graph_name === graphName);
            if (selected) {
                currentProject = selected;
                document.title = `${selected.name} - Code Graph`;
                updateProjectPath(selected);
                // Fetch graph data for the selected project
                fetchGraph(graphName);
            }
        });

        // Initial load - loadProjects will call fetchGraph after getting project list
        loadProjects();
    </script>
</body>
</html>
"##;

#[cfg(test)]
mod server_tests {
    use super::*;

    #[test]
    fn node_data_renames_type_field() {
        let n = NodeData {
            id: "f1".into(),
            label: "main".into(),
            node_type: "FUNCTION".into(),
            file_path: "src/main.rs".into(),
            start_line: 10,
            end_line: 20,
        };
        let v = serde_json::to_value(&n).unwrap();
        // #[serde(rename = "type")] — JSON key must be "type", not "node_type".
        assert_eq!(v["type"], "FUNCTION");
        assert!(v.get("node_type").is_none());
        assert_eq!(v["label"], "main");
        assert_eq!(v["start_line"], 10);
        assert_eq!(v["end_line"], 20);
    }

    #[test]
    fn edge_data_serializes_fields() {
        let e = EdgeData {
            from: "a".into(),
            to: "b".into(),
            label: "CALLS".into(),
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["from"], "a");
        assert_eq!(v["to"], "b");
        assert_eq!(v["label"], "CALLS");
    }

    #[test]
    fn stats_data_serializes_all_counts() {
        let s = StatsData {
            total_nodes: 5,
            total_edges: 4,
            files: 1,
            functions: 2,
            classes: 1,
            methods: 1,
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["total_nodes"], 5);
        assert_eq!(v["total_edges"], 4);
        assert_eq!(v["files"], 1);
        assert_eq!(v["functions"], 2);
        assert_eq!(v["classes"], 1);
        assert_eq!(v["methods"], 1);
    }

    #[test]
    fn graph_data_nests_nodes_edges_stats() {
        let data = GraphData {
            nodes: vec![NodeData {
                id: "n1".into(),
                label: "x".into(),
                node_type: "CLASS".into(),
                file_path: "src/x.rs".into(),
                start_line: 1,
                end_line: 2,
            }],
            edges: vec![EdgeData {
                from: "n1".into(),
                to: "n2".into(),
                label: "EXTENDS".into(),
            }],
            stats: StatsData {
                total_nodes: 1,
                total_edges: 1,
                files: 0,
                functions: 0,
                classes: 1,
                methods: 0,
            },
        };
        let v = serde_json::to_value(&data).unwrap();
        assert_eq!(v["nodes"].as_array().unwrap().len(), 1);
        assert_eq!(v["edges"].as_array().unwrap().len(), 1);
        // Nested NodeData still honours the rename.
        assert_eq!(v["nodes"][0]["type"], "CLASS");
        assert_eq!(v["edges"][0]["label"], "EXTENDS");
        assert_eq!(v["stats"]["classes"], 1);
    }

    #[test]
    fn index_html_exposes_api_routes_used_by_frontend() {
        // The SPA fetches these endpoints; they must match routes registered
        // in run_server(). A renamed route would silently break the UI.
        assert!(INDEX_HTML.contains("/api/graph"));
        assert!(INDEX_HTML.contains("/api/projects"));
    }

    #[test]
    fn index_html_has_expected_dom_anchors() {
        assert!(INDEX_HTML.contains("id=\"nodeCount\""));
        assert!(INDEX_HTML.contains("id=\"graph\""));
        assert!(INDEX_HTML.contains("Code Graph Visualizer"));
    }
}
