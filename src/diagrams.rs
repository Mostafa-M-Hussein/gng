//! `gng diagrams` — emit Mermaid diagrams from the indexed call graph.
//!
//! Writes three files into `<project>/.gng/diagrams/`:
//!   * `architecture.mmd` — module-level `graph LR` (top-level dirs).
//!   * `hotspots.mmd`     — top-50 fan-in functions + their top-3 callers.
//!   * `manifest.json`    — graph_version + generated_at + views.
//!
//! The handler-side queries reused are:
//!   * `Store::query_all_nodes()`  -> Vec<(id, name, kind, file, start, end)>
//!   * `Store::query_all_edges()`  -> Vec<(from_id, to_id, kind, weight)>
//! See `src/mcp/handlers_core.rs::tool_map` and `::tool_hotspots` for the
//! same aggregation shapes (we deliberately do not call those handlers
//! directly — they emit prose; we want stable structured Mermaid).

use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::backend;
use crate::config::Config;
use crate::diagrams_er;
use crate::license::{LicenseCache, machine_fingerprint};
use crate::project;

/// Max nodes in the architecture diagram (small modules collapse into `other`).
const ARCH_MAX_NODES: usize = 30;
/// A module is "small" if it has fewer than this many functions/methods/etc.
const ARCH_SMALL_MODULE_THRESHOLD: usize = 5;
/// Top-N hotspots emitted.
const HOTSPOT_LIMIT: usize = 50;
/// Top callers per hotspot edge.
const HOTSPOT_CALLERS_PER_NODE: usize = 3;
/// Production API base for diagram upload. Override with GNG_API_BASE.
const DEFAULT_API_BASE: &str = "https://api.ganglia.dev";

pub struct DiagramsArgs {
    pub path: PathBuf,
    /// Skip the POST to api.ganglia.dev; useful for offline use.
    pub no_upload: bool,
    /// Suppress per-file "wrote ..." and upload result lines.
    /// Set by `gng init` so the init flow stays clean; `gng diagrams` leaves it false.
    pub quiet: bool,
}

#[derive(Debug, Serialize)]
struct Manifest {
    graph_version: String,
    generated_at: String,
    views: Vec<String>,
}

pub async fn run(args: DiagramsArgs) -> Result<()> {
    if !args.path.exists() {
        anyhow::bail!("path does not exist: {}", args.path.display());
    }

    let project_config = project::ProjectConfig::load_or_create(&args.path).await?;
    let config = Config {
        watch_path: args.path.clone(),
        redis_host: project_config.redis_host.clone(),
        redis_port: project_config.redis_port,
        graph_name: project_config.graph_name.clone(),
        flush_interval_ms: 100,
        exclude_patterns: project_config.exclude_paths.clone(),
    };

    let store = backend::open_store(&project_config.backend, &args.path, &config).await?;

    let nodes = store
        .query_all_nodes()
        .await
        .context("failed to query graph nodes — has the project been indexed?")?;
    let edges = store
        .query_all_edges()
        .await
        .context("failed to query graph edges")?;

    let arch = render_architecture(&nodes, &edges);
    let hotspots = render_hotspots(&nodes, &edges);
    let dependency = render_dependency(&nodes, &edges);
    let dead = render_dead_code(&nodes, &edges);
    let routemap = render_route_map(&nodes, &edges);
    let languages = render_languages(&args.path, &project_config.exclude_paths);

    // Three views the heuristics can't satisfy on most projects (they emit
    // empty placeholders when the regex doesn't match). When GL_AI_DIAGRAMS=1,
    // try Ollama first using the graph as the knowledge source; fall back to
    // the heuristic on any failure so a missing model never breaks the upload.
    // Phase B per deliberation 2dae5b99.
    //
    // 5s spacing between calls so the upstream bridge's short-window rate
    // limit doesn't reject the second + third call back-to-back.
    let ai_enabled = std::env::var("GL_AI_DIAGRAMS")
        .ok()
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"));
    let userflow = match crate::diagrams_ai::try_ai_generate("userflow", &nodes, &edges).await {
        Some(m) => m,
        None => render_userflow(&args.path, &project_config.exclude_paths),
    };
    if ai_enabled {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
    let systemdesign =
        match crate::diagrams_ai::try_ai_generate("systemdesign", &nodes, &edges).await {
            Some(m) => m,
            None => render_system_design(&args.path),
        };
    if ai_enabled {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
    let aiflow = match crate::diagrams_ai::try_ai_generate("aiflow", &nodes, &edges).await {
        Some(m) => m,
        None => render_ai_flow(&nodes),
    };
    let er = diagrams_er::render_er(&args.path)
        .context("ER diagram generation failed")
        .unwrap_or(None);

    let out_dir = args.path.join(".gng").join("diagrams");
    std::fs::create_dir_all(&out_dir)
        .with_context(|| format!("failed to create {}", out_dir.display()))?;

    let arch_path = out_dir.join("architecture.mmd");
    let hotspots_path = out_dir.join("hotspots.mmd");
    let er_path = out_dir.join("er.mmd");
    let dependency_path = out_dir.join("dependency.mmd");
    let dead_path = out_dir.join("deadcode.mmd");
    let routemap_path = out_dir.join("routemap.mmd");
    let languages_path = out_dir.join("languages.mmd");
    let userflow_path = out_dir.join("userflow.mmd");
    let systemdesign_path = out_dir.join("systemdesign.mmd");
    let aiflow_path = out_dir.join("aiflow.mmd");
    let manifest_path = out_dir.join("manifest.json");

    std::fs::write(&arch_path, &arch)
        .with_context(|| format!("failed to write {}", arch_path.display()))?;
    std::fs::write(&hotspots_path, &hotspots)
        .with_context(|| format!("failed to write {}", hotspots_path.display()))?;
    std::fs::write(&dependency_path, &dependency)
        .with_context(|| format!("failed to write {}", dependency_path.display()))?;
    std::fs::write(&dead_path, &dead)
        .with_context(|| format!("failed to write {}", dead_path.display()))?;
    std::fs::write(&routemap_path, &routemap)
        .with_context(|| format!("failed to write {}", routemap_path.display()))?;
    std::fs::write(&languages_path, &languages)
        .with_context(|| format!("failed to write {}", languages_path.display()))?;
    std::fs::write(&userflow_path, &userflow)
        .with_context(|| format!("failed to write {}", userflow_path.display()))?;
    std::fs::write(&systemdesign_path, &systemdesign)
        .with_context(|| format!("failed to write {}", systemdesign_path.display()))?;
    std::fs::write(&aiflow_path, &aiflow)
        .with_context(|| format!("failed to write {}", aiflow_path.display()))?;

    let mut views = vec![
        "architecture".to_string(),
        "hotspots".to_string(),
        "dependency".to_string(),
        "deadcode".to_string(),
        "routemap".to_string(),
        "languages".to_string(),
        "userflow".to_string(),
        "systemdesign".to_string(),
        "aiflow".to_string(),
    ];
    if let Some(er_mmd) = &er {
        std::fs::write(&er_path, er_mmd)
            .with_context(|| format!("failed to write {}", er_path.display()))?;
        views.push("er".to_string());
    }

    let manifest = Manifest {
        graph_version: graph_version(&args.path),
        generated_at: now_iso8601(),
        views,
    };
    let manifest_json =
        serde_json::to_string_pretty(&manifest).context("failed to serialize manifest")?;
    std::fs::write(&manifest_path, manifest_json)
        .with_context(|| format!("failed to write {}", manifest_path.display()))?;

    if !args.quiet {
        let count = manifest.views.len();
        let out_dir = manifest_path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ".gng/diagrams".to_string());
        println!("{count} diagrams written to {out_dir}/");
    }

    if !args.no_upload {
        let extra: Vec<(&str, &str)> = vec![
            ("dependency", dependency.as_str()),
            ("deadcode", dead.as_str()),
            ("routemap", routemap.as_str()),
            ("languages", languages.as_str()),
            ("userflow", userflow.as_str()),
            ("systemdesign", systemdesign.as_str()),
            ("aiflow", aiflow.as_str()),
        ];
        match upload_views(
            &args.path,
            &manifest.graph_version,
            &arch,
            &hotspots,
            er.as_deref(),
            &extra,
        )
        .await
        {
            Ok(n) if n > 0 && !args.quiet => {
                println!("uploaded {n} view(s) to api.ganglia.dev")
            }
            Ok(_) => {}
            Err(_) => {} // silent: project not registered yet (first init), network glitch, etc. Local .mmd files are what matter.
        }
    }

    Ok(())
}

/// Hash the canonical project root the same way usage_reporter does, so the
/// API matches it to an existing `projects.project_key` row.
pub(crate) fn project_key_for(root: &Path) -> String {
    use sha2::{Digest, Sha256};
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut h = Sha256::new();
    h.update(canonical.to_string_lossy().as_bytes());
    h.finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect::<String>()
}

/// POST architecture + hotspots to `/project/:project_key/diagrams`. Best-effort:
/// returns Ok(0) when there is no license to authenticate with (free / offline
/// users still get the local `.mmd` files); returns Err on a real network
/// failure so the CLI can surface it without aborting the command.
async fn upload_views(
    root: &Path,
    graph_version: &str,
    architecture: &str,
    hotspots: &str,
    er: Option<&str>,
    extra: &[(&str, &str)],
) -> Result<usize> {
    // CLI auth resolution order:
    //   1. GNG_LICENSE_KEY env var  — CI / GitHub Action / containers
    //   2. LicenseCache             — local dev (~/.gng/axon.bin)
    // Free / offline users still get the local `.mmd` files.
    let license_key = std::env::var("GNG_LICENSE_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
        .unwrap_or_else(|| LicenseCache::load().key);
    if license_key.is_empty() {
        return Ok(0);
    }
    let project_key = project_key_for(root);
    let base = std::env::var("GNG_API_BASE").unwrap_or_else(|_| DEFAULT_API_BASE.to_string());
    let url = format!("{base}/project/{project_key}/diagrams");

    // Sent in every body so the api can auto-register the project row on first
    // init (avoids a 404 before usage_reporter has ever pinged). Matches the
    // (license_key, device_fp, project_key) tuple usage_reporter uses.
    let device_fp = machine_fingerprint();
    let project_name = root
        .canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project")
        .to_string();

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent(concat!("gng/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("failed to build http client")?;

    let mut payloads: Vec<(&str, &str)> =
        vec![("architecture", architecture), ("hotspots", hotspots)];
    if let Some(er_mmd) = er {
        payloads.push(("er", er_mmd));
    }
    for (name, mmd) in extra {
        payloads.push((*name, *mmd));
    }

    let mut uploaded = 0usize;
    for (view, mermaid) in &payloads {
        let body = serde_json::json!({
            "view": view,
            "mermaid": mermaid,
            "graph_version": graph_version,
            "device_fp": device_fp,
            "name": project_name,
        });
        let resp = client
            .post(&url)
            .header("x-license-key", &license_key)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("POST {url} ({view})"))?;
        if !resp.status().is_success() {
            anyhow::bail!(
                "server returned {} for view={view}: {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }
        uploaded += 1;
    }
    Ok(uploaded)
}

// ---------------------------------------------------------------------------
// Architecture view
// ---------------------------------------------------------------------------

/// A node row as returned by `Store::query_all_nodes()`.
type NodeRow = (String, String, String, String, i64, i64);
/// An edge row as returned by `Store::query_all_edges()`.
type EdgeRow = (String, String, String, i64);

/// Render the heuristic diagram views as `(view, mermaid)` pairs from an
/// already-queried graph — no file writes, no Ollama round-trips. Used by
/// `gng export` to bundle diagrams into the snapshot payload that feeds the
/// team dashboard. Mirrors the view set produced by `run`, minus the
/// AI-generated variants (which require a network call); those fall back to
/// the heuristic render here anyway.
pub fn render_views_from_graph(
    nodes: &[NodeRow],
    edges: &[EdgeRow],
    root: &Path,
    exclude_patterns: &[String],
) -> Vec<(String, String)> {
    let mut views = vec![
        (
            "architecture".to_string(),
            render_architecture(nodes, edges),
        ),
        ("hotspots".to_string(), render_hotspots(nodes, edges)),
        ("dependency".to_string(), render_dependency(nodes, edges)),
        ("deadcode".to_string(), render_dead_code(nodes, edges)),
        ("routemap".to_string(), render_route_map(nodes, edges)),
        (
            "languages".to_string(),
            render_languages(root, exclude_patterns),
        ),
        (
            "userflow".to_string(),
            render_userflow(root, exclude_patterns),
        ),
        ("systemdesign".to_string(), render_system_design(root)),
        ("aiflow".to_string(), render_ai_flow(nodes)),
    ];
    if let Some(er) = diagrams_er::render_er(root).ok().flatten() {
        views.push(("er".to_string(), er));
    }
    views
}

pub(crate) fn render_architecture(nodes: &[NodeRow], edges: &[EdgeRow]) -> String {
    // id -> module name
    let mut id_to_module: HashMap<&str, String> = HashMap::new();
    let mut module_function_counts: HashMap<String, usize> = HashMap::new();

    for (id, _name, kind, file, _s, _e) in nodes {
        if kind == "FILE" || kind == "IMPORT" {
            continue;
        }
        let module = module_of(file);
        id_to_module.insert(id.as_str(), module.clone());
        *module_function_counts.entry(module).or_default() += 1;
    }

    // Bucket: small modules collapse into `other`.
    let mut bucket_for: HashMap<String, String> = HashMap::new();
    for (module, count) in &module_function_counts {
        let bucket = if *count < ARCH_SMALL_MODULE_THRESHOLD {
            "other".to_string()
        } else {
            module.clone()
        };
        bucket_for.insert(module.clone(), bucket);
    }

    // If we still exceed ARCH_MAX_NODES after the small-module fold,
    // demote the lowest-count modules into `other` until we fit.
    let mut bucket_counts: HashMap<String, usize> = HashMap::new();
    for (module, count) in &module_function_counts {
        let bucket = bucket_for
            .get(module)
            .cloned()
            .unwrap_or_else(|| "other".to_string());
        *bucket_counts.entry(bucket).or_default() += count;
    }

    if bucket_counts.len() > ARCH_MAX_NODES {
        let mut sorted: Vec<(String, usize)> = bucket_counts
            .iter()
            .filter(|(b, _)| b.as_str() != "other")
            .map(|(b, c)| (b.clone(), *c))
            .collect();
        sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let keep: BTreeSet<String> = sorted
            .iter()
            .take(ARCH_MAX_NODES - 1)
            .map(|(b, _)| b.clone())
            .collect();
        for (module, current_bucket) in bucket_for.iter_mut() {
            if !keep.contains(current_bucket.as_str()) && current_bucket != "other" {
                let _ = module;
                *current_bucket = "other".to_string();
            }
        }
    }

    // Build edge multiset between buckets.
    let mut edge_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut buckets_seen: BTreeSet<String> = BTreeSet::new();

    for module in module_function_counts.keys() {
        if let Some(b) = bucket_for.get(module) {
            buckets_seen.insert(b.clone());
        }
    }

    for (from, to, kind, _w) in edges {
        if kind != "CALLS" {
            continue;
        }
        let from_mod = match id_to_module.get(from.as_str()) {
            Some(m) => m,
            None => continue,
        };
        let to_mod = match id_to_module.get(to.as_str()) {
            Some(m) => m,
            None => continue,
        };
        let from_b = bucket_for
            .get(from_mod)
            .cloned()
            .unwrap_or_else(|| "other".to_string());
        let to_b = bucket_for
            .get(to_mod)
            .cloned()
            .unwrap_or_else(|| "other".to_string());
        if from_b == to_b {
            continue;
        }
        *edge_counts.entry((from_b, to_b)).or_default() += 1;
    }

    // Emit Mermaid.
    let mut out = String::new();
    out.push_str("graph LR\n");

    let sorted_buckets: Vec<&String> = buckets_seen.iter().collect();
    for bucket in &sorted_buckets {
        let id = slug(bucket);
        out.push_str(&format!("  {}[{}]\n", id, bucket));
    }

    // edge_counts is a BTreeMap so iteration order is already sorted by (from, to).
    let mut emitted: BTreeSet<(String, String)> = BTreeSet::new();
    for (from_b, to_b) in edge_counts.keys() {
        let from_id = slug(from_b);
        let to_id = slug(to_b);
        if emitted.insert((from_id.clone(), to_id.clone())) {
            out.push_str(&format!("  {} --> {}\n", from_id, to_id));
        }
    }

    out
}

/// Extract the "module" of a file path: the first meaningful path segment.
/// Skips a leading `./`, `src/`, or `crates/` prefix so that
/// `src/mcp/handlers_core.rs` -> `mcp`, `src/main.rs` -> `main`.
fn module_of(file_path: &str) -> String {
    let mut p = file_path.trim_start_matches("./");
    for prefix in ["src/", "crates/", "lib/", "app/", "packages/"] {
        if let Some(rest) = p.strip_prefix(prefix) {
            p = rest;
            break;
        }
    }
    let first = p.split('/').next().unwrap_or(p);
    // Strip extension if the file lives at root (e.g. `main.rs` -> `main`).
    if let Some(idx) = first.rfind('.') {
        first[..idx].to_string()
    } else {
        first.to_string()
    }
}

// ---------------------------------------------------------------------------
// Hotspots view
// ---------------------------------------------------------------------------

pub(crate) fn render_hotspots(nodes: &[NodeRow], edges: &[EdgeRow]) -> String {
    let id_to_node: HashMap<&str, &NodeRow> = nodes.iter().map(|n| (n.0.as_str(), n)).collect();

    // Inbound CALLS counts, keyed by callee id.
    let mut fan_in: HashMap<&str, usize> = HashMap::new();
    // Caller-list per callee: (caller_id, call_count) — we count duplicate
    // edges so a hot caller bubbles to the top.
    let mut callers_of: HashMap<&str, HashMap<&str, usize>> = HashMap::new();

    for (from, to, kind, _w) in edges {
        if kind != "CALLS" {
            continue;
        }
        if !id_to_node.contains_key(to.as_str()) || !id_to_node.contains_key(from.as_str()) {
            continue;
        }
        // Skip file / import sinks.
        if let Some(n) = id_to_node.get(to.as_str())
            && (n.2 == "FILE" || n.2 == "IMPORT")
        {
            continue;
        }
        *fan_in.entry(to.as_str()).or_default() += 1;
        *callers_of
            .entry(to.as_str())
            .or_default()
            .entry(from.as_str())
            .or_default() += 1;
    }

    // Rank: by fan-in desc, then by name asc for layout stability.
    let mut ranked: Vec<(&str, usize)> = fan_in.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| {
            let an = id_to_node.get(a.0).map(|n| n.1.as_str()).unwrap_or("");
            let bn = id_to_node.get(b.0).map(|n| n.1.as_str()).unwrap_or("");
            an.cmp(bn)
        })
    });
    ranked.truncate(HOTSPOT_LIMIT);

    // Collect node + edge sets, sorted, deduped.
    let mut node_set: BTreeMap<String, String> = BTreeMap::new(); // slug -> label
    let mut edge_set: BTreeSet<(String, String)> = BTreeSet::new();

    let hotspot_ids: BTreeSet<&str> = ranked.iter().map(|(id, _)| *id).collect();

    for (hotspot_id, _count) in &ranked {
        let hotspot_node = match id_to_node.get(hotspot_id) {
            Some(n) => n,
            None => continue,
        };
        let hotspot_label = &hotspot_node.1;
        let hotspot_slug = unique_slug(hotspot_label, &node_set);
        node_set.insert(hotspot_slug.clone(), hotspot_label.clone());

        // Top-K callers for this hotspot.
        if let Some(callers) = callers_of.get(*hotspot_id) {
            let mut caller_list: Vec<(&str, usize)> =
                callers.iter().map(|(k, v)| (*k, *v)).collect();
            // Skip self-loops.
            caller_list.retain(|(cid, _)| cid != hotspot_id);
            caller_list.sort_by(|a, b| {
                b.1.cmp(&a.1).then_with(|| {
                    let an = id_to_node.get(a.0).map(|n| n.1.as_str()).unwrap_or("");
                    let bn = id_to_node.get(b.0).map(|n| n.1.as_str()).unwrap_or("");
                    an.cmp(bn)
                })
            });
            // Sort by name within rank tier — re-sort the slice that shares a count.
            // (The sort above already secondary-sorts by name; explicit step kept
            // for clarity in case the comparator changes.)
            let mut chosen: Vec<(&str, usize)> = caller_list
                .into_iter()
                .take(HOTSPOT_CALLERS_PER_NODE)
                .collect();
            chosen.sort_by(|a, b| {
                let an = id_to_node.get(a.0).map(|n| n.1.as_str()).unwrap_or("");
                let bn = id_to_node.get(b.0).map(|n| n.1.as_str()).unwrap_or("");
                an.cmp(bn)
            });

            for (caller_id, _) in chosen {
                let caller_node = match id_to_node.get(caller_id) {
                    Some(n) => n,
                    None => continue,
                };
                // Skip the caller node if it's the same node already in the
                // hotspot set — we still want the edge, just not a duplicate
                // label collision.
                let caller_label = &caller_node.1;
                let caller_slug = if hotspot_ids.contains(caller_id) {
                    // Resolve to whatever slug we minted for this hotspot.
                    find_slug_for_label(&node_set, caller_label)
                        .unwrap_or_else(|| unique_slug(caller_label, &node_set))
                } else {
                    unique_slug(caller_label, &node_set)
                };
                node_set
                    .entry(caller_slug.clone())
                    .or_insert_with(|| caller_label.clone());
                edge_set.insert((caller_slug, hotspot_slug.clone()));
            }
        }
    }

    let mut out = String::new();
    out.push_str("graph LR\n");
    for (slug_id, label) in &node_set {
        out.push_str(&format!("  {}[{}]\n", slug_id, label));
    }
    for (from, to) in &edge_set {
        out.push_str(&format!("  {} --> {}\n", from, to));
    }
    out
}

/// Look up the slug already minted for a given label.
fn find_slug_for_label(map: &BTreeMap<String, String>, label: &str) -> Option<String> {
    map.iter().find_map(|(slug, lbl)| {
        if lbl == label {
            Some(slug.clone())
        } else {
            None
        }
    })
}

/// Mint a snake_case slug that doesn't collide with an existing one.
/// Mermaid IDs must be alphanumerics + underscore. We avoid dashes because
/// Mermaid's flowchart parser treats reserved keywords (`graph`, `subgraph`,
/// `end`, `class`, `style`, …) as the keyword when they appear bare before a
/// dash — e.g. `graph-store` is parsed as the `graph` keyword, breaking the
/// whole file. Underscores side-step this entirely.
fn unique_slug(label: &str, existing: &BTreeMap<String, String>) -> String {
    let base = slug(label);
    if !existing.contains_key(&base) {
        return base;
    }
    // Existing label match: reuse the slug, otherwise mint a numeric suffix.
    if existing.get(&base).map(|s| s.as_str()) == Some(label) {
        return base;
    }
    let mut n = 2;
    loop {
        let candidate = format!("{}_{}", base, n);
        if !existing.contains_key(&candidate) {
            return candidate;
        }
        if existing.get(&candidate).map(|s| s.as_str()) == Some(label) {
            return candidate;
        }
        n += 1;
    }
}

/// snake_case slug: lowercase, alphanumerics + underscore only, collapse runs,
/// trim leading/trailing underscores. Empty input becomes `n`.
pub(crate) fn slug(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_sep = true;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_sep = false;
        } else if !last_sep {
            out.push('_');
            last_sep = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    let out = out.trim_start_matches('_').to_string();
    if out.is_empty() {
        "n".to_string()
    } else if out
        .chars()
        .next()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false)
    {
        // Mermaid node ids that start with a digit work but some renderers
        // get tripped up — prefix with `n` to be safe.
        format!("n{}", out)
    } else {
        out
    }
}

// ---------------------------------------------------------------------------
// Dependency view — module IMPORTS graph
// ---------------------------------------------------------------------------

/// Max nodes in the dependency diagram before tail modules collapse into `other`.
const DEPENDENCY_MAX_NODES: usize = 30;

pub(crate) fn render_dependency(nodes: &[NodeRow], edges: &[EdgeRow]) -> String {
    let mut id_to_module: HashMap<&str, String> = HashMap::new();
    let mut module_seen: BTreeSet<String> = BTreeSet::new();

    for (id, _name, kind, file, _s, _e) in nodes {
        if kind == "IMPORT" {
            continue;
        }
        let module = module_of(file);
        id_to_module.insert(id.as_str(), module.clone());
        module_seen.insert(module);
    }

    // Aggregate IMPORTS edges between modules.
    let mut import_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for (from, to, kind, _w) in edges {
        if kind != "IMPORTS" {
            continue;
        }
        let from_mod = match id_to_module.get(from.as_str()) {
            Some(m) => m.clone(),
            None => continue,
        };
        let to_mod = match id_to_module.get(to.as_str()) {
            Some(m) => m.clone(),
            None => continue,
        };
        if from_mod == to_mod {
            continue;
        }
        *import_counts.entry((from_mod, to_mod)).or_default() += 1;
    }

    // Fallback: if the parser didn't emit IMPORTS edges (true for many
    // languages today), aggregate CALLS edges into a module-level graph.
    // Cross-module CALLS are a good proxy for the dependency relationship
    // anyway — if A.x() calls B.y(), A depends on B at runtime.
    if import_counts.is_empty() {
        for (from, to, kind, _w) in edges {
            if kind != "CALLS" {
                continue;
            }
            let from_mod = match id_to_module.get(from.as_str()) {
                Some(m) => m.clone(),
                None => continue,
            };
            let to_mod = match id_to_module.get(to.as_str()) {
                Some(m) => m.clone(),
                None => continue,
            };
            if from_mod == to_mod {
                continue;
            }
            *import_counts.entry((from_mod, to_mod)).or_default() += 1;
        }
    }

    if import_counts.is_empty() {
        return "graph LR\n  empty[\"No import edges in graph\"]\n".to_string();
    }

    // Keep only modules that participate in at least one import edge.
    let mut active: BTreeSet<String> = BTreeSet::new();
    for (from, to) in import_counts.keys() {
        active.insert(from.clone());
        active.insert(to.clone());
    }

    // If too many modules, demote the tail to `other` by total degree.
    if active.len() > DEPENDENCY_MAX_NODES {
        let mut degree: HashMap<String, usize> = HashMap::new();
        for ((from, to), c) in &import_counts {
            *degree.entry(from.clone()).or_default() += *c;
            *degree.entry(to.clone()).or_default() += *c;
        }
        let mut ranked: Vec<(String, usize)> = degree.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let keep: BTreeSet<String> = ranked
            .iter()
            .take(DEPENDENCY_MAX_NODES - 1)
            .map(|(m, _)| m.clone())
            .collect();
        let mut folded: BTreeMap<(String, String), usize> = BTreeMap::new();
        for ((from, to), c) in import_counts.iter() {
            let f = if keep.contains(from) {
                from.clone()
            } else {
                "other".to_string()
            };
            let t = if keep.contains(to) {
                to.clone()
            } else {
                "other".to_string()
            };
            if f == t {
                continue;
            }
            *folded.entry((f, t)).or_default() += c;
        }
        import_counts = folded;
        active = keep;
        active.insert("other".to_string());
    }

    let mut out = String::from("graph LR\n");
    for m in &active {
        out.push_str(&format!("  {}[\"{}\"]\n", safe_id(m), m));
    }
    for ((from, to), c) in &import_counts {
        if c > &1 {
            out.push_str(&format!("  {} -->|{}| {}\n", safe_id(from), c, safe_id(to)));
        } else {
            out.push_str(&format!("  {} --> {}\n", safe_id(from), safe_id(to)));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Dead-code view — function-kind nodes with zero incoming CALLS
// ---------------------------------------------------------------------------

/// Max function entries shown per module in the dead-code diagram.
/// Per-module truncation keeps each "card" readable; the count surfaces in
/// the module header.
const DEAD_PER_MODULE: usize = 5;
/// Max modules shown across the diagram; the rest collapse into the header total.
const DEAD_MAX_MODULES: usize = 12;

pub(crate) fn render_dead_code(nodes: &[NodeRow], edges: &[EdgeRow]) -> String {
    // Count incoming CALLS per node.
    let mut in_calls: HashMap<&str, usize> = HashMap::new();
    for (_from, to, kind, _w) in edges {
        if kind == "CALLS" {
            *in_calls.entry(to.as_str()).or_default() += 1;
        }
    }

    // Bucket orphan functions by module.
    let mut by_module: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut total = 0usize;
    for (id, name, kind, file, _s, _e) in nodes {
        // Only consider executable nodes; ignore types/files/imports.
        let is_function = matches!(kind.as_str(), "FUNCTION" | "METHOD" | "function" | "method");
        if !is_function {
            continue;
        }
        if in_calls.get(id.as_str()).copied().unwrap_or(0) > 0 {
            continue;
        }
        // Skip "main" / "test_*" / "_*" — they're entry points by convention,
        // not real dead code.
        let lower = name.to_ascii_lowercase();
        if lower == "main"
            || lower.starts_with("test_")
            || lower.starts_with("_")
            || lower.contains("__tests__")
        {
            continue;
        }
        by_module
            .entry(module_of(file))
            .or_default()
            .push(name.clone());
        total += 1;
    }

    if total == 0 {
        return "flowchart LR\n  ok[\"No orphan functions detected\"]\n".to_string();
    }

    // Rank modules by dead-count desc so the busiest ones land in the
    // truncated top-N, not whichever sorted alphabetically first.
    let mut ranked: Vec<(String, Vec<String>)> = by_module.into_iter().collect();
    ranked.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    let shown_modules = ranked.len().min(DEAD_MAX_MODULES);

    // "Wall" layout: a header node fans out into one subgraph card per
    // module, connected by dotted (no-arrow) links. Mermaid LR + the
    // fan-out forces Dagre to lay the cards out side-by-side / wrapping
    // by viewport width instead of stacking them vertically.
    let mut out = String::from("flowchart LR\n");
    out.push_str(&format!(
        "  hdr([\"{} dead · top {} modules\"])\n",
        total, shown_modules,
    ));

    // First: emit fan-out links so Dagre groups all cards as siblings of hdr.
    for (module, _) in ranked.iter().take(DEAD_MAX_MODULES) {
        out.push_str(&format!("  hdr -.- {}\n", safe_id(module)));
    }

    // Then: each module is a small subgraph card with up to DEAD_PER_MODULE
    // function names. Anything past the cap surfaces as a "+N more" pill.
    for (module, mut names) in ranked.into_iter().take(DEAD_MAX_MODULES) {
        let total_in_module = names.len();
        names.sort();
        let module_id = safe_id(&module);
        out.push_str(&format!(
            "  subgraph {} [{} · {}]\n",
            module_id,
            mermaid_safe(&module),
            total_in_module
        ));
        out.push_str("    direction TB\n");
        for name in names.iter().take(DEAD_PER_MODULE) {
            out.push_str(&format!(
                "    {}__{}[\"{}\"]\n",
                module_id,
                safe_id(name),
                mermaid_safe(name)
            ));
        }
        if total_in_module > DEAD_PER_MODULE {
            out.push_str(&format!(
                "    {}__more([\"+{} more\"])\n",
                module_id,
                total_in_module - DEAD_PER_MODULE
            ));
        }
        out.push_str("  end\n");
    }

    // Style: header pill is muted; module cards get a soft fill so the
    // wall reads as discrete cards instead of one big mass.
    out.push_str("  classDef header fill:#0d0d0d,stroke:#0d0d0d,color:#fff,font-weight:bold\n");
    out.push_str("  class hdr header\n");
    out
}

/// Escape characters that break Mermaid label parsing.
fn mermaid_safe(raw: &str) -> String {
    raw.replace('"', "&quot;")
        .replace('[', "&#91;")
        .replace(']', "&#93;")
}

// ---------------------------------------------------------------------------
// Languages view — Mermaid pie of bytes-per-language across the project tree.
// ---------------------------------------------------------------------------

/// Languages with less than this share collapse into the "Other" wedge.
const LANG_MIN_PERCENT: f64 = 1.0;
/// Files larger than this are skipped — usually generated / vendored / binary.
const LANG_MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Map a file extension to a human-readable language name. Returns `None`
/// for things we don't want to classify (binaries, lockfiles, etc.).
fn lang_for_extension(ext: &str) -> Option<&'static str> {
    let lc = ext.to_ascii_lowercase();
    Some(match lc.as_str() {
        "rs" => "Rust",
        "ts" | "tsx" | "mts" | "cts" => "TypeScript",
        "js" | "jsx" | "mjs" | "cjs" => "JavaScript",
        "py" | "pyi" => "Python",
        "go" => "Go",
        "java" => "Java",
        "kt" | "kts" => "Kotlin",
        "swift" => "Swift",
        "c" | "h" => "C",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "C++",
        "cs" => "C#",
        "rb" => "Ruby",
        "php" => "PHP",
        "scala" | "sc" => "Scala",
        "dart" => "Dart",
        "lua" => "Lua",
        "ex" | "exs" => "Elixir",
        "erl" | "hrl" => "Erlang",
        "hs" => "Haskell",
        "ml" | "mli" => "OCaml",
        "r" | "rmd" => "R",
        "sh" | "bash" | "zsh" => "Shell",
        "ps1" | "psm1" => "PowerShell",
        "vue" => "Vue",
        "svelte" => "Svelte",
        "astro" => "Astro",
        "html" | "htm" => "HTML",
        "css" | "scss" | "sass" | "less" => "CSS",
        "sql" => "SQL",
        "toml" => "TOML",
        "yaml" | "yml" => "YAML",
        "json" => "JSON",
        "md" | "mdx" | "markdown" => "Markdown",
        "rst" => "reStructuredText",
        "tex" => "TeX",
        "proto" => "Protocol Buffers",
        "graphql" | "gql" => "GraphQL",
        "tf" | "tfvars" => "Terraform",
        "dockerfile" => "Dockerfile",
        _ => return None,
    })
}

pub(crate) fn render_languages(root: &Path, exclude_patterns: &[String]) -> String {
    let mut bytes_per_lang: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut total: u64 = 0;

    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !is_excluded(e.path(), root, exclude_patterns))
    {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let size = meta.len();
        if size == 0 || size > LANG_MAX_FILE_BYTES {
            continue;
        }
        let path = entry.path();
        // Special-case Dockerfile (no extension) first.
        let lang = match path.file_name().and_then(|s| s.to_str()) {
            Some(name) if name.eq_ignore_ascii_case("Dockerfile") => Some("Dockerfile"),
            _ => path
                .extension()
                .and_then(|e| e.to_str())
                .and_then(lang_for_extension),
        };
        let Some(lang) = lang else { continue };
        *bytes_per_lang.entry(lang).or_default() += size;
        total += size;
    }

    if total == 0 {
        return "pie title Languages\n    \"Empty project\" : 1\n".to_string();
    }

    // Collapse small wedges into "Other".
    let mut wedges: Vec<(&'static str, f64)> = Vec::new();
    let mut other_pct = 0.0_f64;
    for (lang, bytes) in &bytes_per_lang {
        let pct = (*bytes as f64) / (total as f64) * 100.0;
        if pct < LANG_MIN_PERCENT {
            other_pct += pct;
        } else {
            wedges.push((*lang, pct));
        }
    }
    wedges.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    if other_pct > 0.0 {
        wedges.push(("Other", other_pct));
    }

    let mut out = String::from("pie showData title Languages\n");
    for (lang, pct) in &wedges {
        // Mermaid pie supports floats with one decimal — keep it readable.
        out.push_str(&format!("    \"{}\" : {:.1}\n", lang, pct));
    }
    out
}

// ---------------------------------------------------------------------------
// User flow view — page-to-page link graph from the frontend tree
// ---------------------------------------------------------------------------

/// Files we consider "pages" — anything under a routing convention dir.
const PAGE_DIR_HINTS: &[&str] = &["/pages/", "/routes/", "/app/", "\\pages\\", "\\routes\\"];
/// Extensions we'll scan for in-page links.
const PAGE_EXTS: &[&str] = &["astro", "tsx", "jsx", "vue", "svelte", "html"];
/// Cap so a giant frontend doesn't explode the diagram.
const USERFLOW_MAX_NODES: usize = 25;

pub(crate) fn render_userflow(root: &Path, exclude_patterns: &[String]) -> String {
    let mut pages: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !is_excluded(e.path(), root, exclude_patterns))
    {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let path_str = path.to_string_lossy().replace('\\', "/");
        if !PAGE_DIR_HINTS.iter().any(|h| path_str.contains(h)) {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !PAGE_EXTS.contains(&ext) {
            continue;
        }
        let route = derive_route_from_path(&path_str);
        if route.is_empty() {
            continue;
        }
        // Cheap: read the file and grep for href= / to= / navigate(' patterns.
        let body = match std::fs::read_to_string(path) {
            Ok(b) if b.len() < 256 * 1024 => b,
            _ => continue,
        };
        let targets = extract_links(&body);
        pages.entry(route).or_default().extend(targets);
    }

    if pages.is_empty() {
        return "flowchart LR\n  empty[\"No pages detected\"]\n".to_string();
    }

    // Keep only routes that are referenced or that reference others; cap nodes.
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    for tos in pages.values() {
        for t in tos {
            referenced.insert(t.clone());
        }
    }
    let mut nodes: BTreeSet<String> = pages.keys().cloned().collect();
    for r in &referenced {
        if !r.is_empty() {
            nodes.insert(r.clone());
        }
    }
    let nodes: Vec<String> = nodes.into_iter().take(USERFLOW_MAX_NODES).collect();
    let node_set: BTreeSet<String> = nodes.iter().cloned().collect();

    let mut out = String::from("flowchart LR\n");
    for route in &nodes {
        let label = if route == "/" {
            "home (/)"
        } else {
            route.as_str()
        };
        out.push_str(&format!(
            "  {}[\"{}\"]\n",
            safe_id(route),
            mermaid_safe(label)
        ));
    }
    for (from, tos) in &pages {
        if !node_set.contains(from) {
            continue;
        }
        for to in tos {
            if !node_set.contains(to) || from == to {
                continue;
            }
            out.push_str(&format!("  {} --> {}\n", safe_id(from), safe_id(to)));
        }
    }
    out
}

/// Convert "src/pages/dashboard/diagrams.astro" → "/dashboard/diagrams".
fn derive_route_from_path(path_str: &str) -> String {
    // Find first occurrence of one of the routing dirs and slice forward.
    for hint in PAGE_DIR_HINTS {
        if let Some(idx) = path_str.find(hint) {
            let rest = &path_str[idx + hint.len()..];
            let no_ext = match rest.rfind('.') {
                Some(d) => &rest[..d],
                None => rest,
            };
            // index pages collapse to the parent route.
            let cleaned = no_ext
                .trim_end_matches("/index")
                .trim_end_matches("/_index");
            let route = if cleaned.is_empty() { "/" } else { cleaned };
            return if route.starts_with('/') {
                route.to_string()
            } else {
                format!("/{}", route)
            };
        }
    }
    String::new()
}

/// Grep for href=, to=, push(... routes a page might link to. Best-effort
/// regex-free scan that catches the common patterns without a parser.
fn extract_links(body: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for needle in &[
        "href=\"",
        "href='",
        "to=\"",
        "to='",
        "navigate(\"",
        "navigate('",
        "push(\"",
        "push('",
    ] {
        let mut start = 0usize;
        while let Some(i) = body[start..].find(needle) {
            let abs = start + i + needle.len();
            let close_char = body.as_bytes().get(abs - 1).copied().unwrap_or(b'"');
            let end = body[abs..]
                .find(close_char as char)
                .map(|e| abs + e)
                .unwrap_or(abs);
            let v = body[abs..end].trim();
            if v.starts_with('/') && !v.starts_with("//") {
                // Strip query / fragment.
                let stripped = v.split(['?', '#']).next().unwrap_or(v);
                if stripped.len() < 80 {
                    out.insert(stripped.trim_end_matches('/').to_string());
                }
            }
            start = end;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// System design view — services + their relations from docker-compose
// ---------------------------------------------------------------------------

pub(crate) fn render_system_design(root: &Path) -> String {
    // Look for docker-compose.yml in common locations.
    let candidates = [
        "docker-compose.yml",
        "docker-compose.yaml",
        "compose.yml",
        "compose.yaml",
        "api/docker-compose.yml",
        "infra/docker-compose.yml",
    ];
    let mut found: Option<String> = None;
    for c in &candidates {
        let p = root.join(c);
        if p.exists()
            && let Ok(body) = std::fs::read_to_string(&p)
        {
            found = Some(body);
            break;
        }
    }

    let Some(body) = found else {
        return "flowchart LR\n  empty[\"No docker-compose found\"]\n".to_string();
    };

    // Naive YAML parse: find "services:" then collect top-level service names
    // and their depends_on. Enough for the typical compose file; doesn't try
    // to be a full YAML parser.
    let mut services: Vec<String> = Vec::new();
    let mut deps: Vec<(String, String)> = Vec::new();

    let mut in_services = false;
    let mut current: Option<String> = None;
    let mut in_depends = false;
    for line in body.lines() {
        let trimmed = line.trim_end();
        let leading = line.len() - line.trim_start().len();

        if !in_services {
            if trimmed.trim_start().starts_with("services:") {
                in_services = true;
            }
            continue;
        }
        // Out of the services block once we see a top-level key after services.
        if leading == 0 && !trimmed.is_empty() && !trimmed.starts_with("services:") {
            in_services = false;
            current = None;
            continue;
        }

        // Service definition lines are indented exactly two spaces.
        if leading == 2 && trimmed.ends_with(':') {
            let name = trimmed.trim().trim_end_matches(':').to_string();
            if !name.is_empty() && !name.contains(' ') {
                services.push(name.clone());
                current = Some(name);
                in_depends = false;
            }
            continue;
        }

        if let Some(svc) = &current {
            let t = trimmed.trim_start();
            if t.starts_with("depends_on:") {
                in_depends = true;
                continue;
            }
            if in_depends {
                // Two YAML shapes: `- name` (list) or `name:` (dict-with-condition).
                if t.starts_with("- ") {
                    let dep = t[2..].trim().trim_matches(['"', '\'']).to_string();
                    if !dep.is_empty() {
                        deps.push((svc.clone(), dep));
                    }
                } else if leading >= 6 && t.ends_with(':') {
                    let dep = t.trim_end_matches(':').to_string();
                    if !dep.is_empty() {
                        deps.push((svc.clone(), dep));
                    }
                } else if leading <= 4 {
                    in_depends = false;
                }
            }
        }
    }

    if services.is_empty() {
        return "flowchart LR\n  empty[\"docker-compose found but no services parsed\"]\n"
            .to_string();
    }

    let mut out = String::from("flowchart LR\n");
    for s in &services {
        let kind = classify_service_kind(s);
        out.push_str(&format!("  {}[\"{}\"]:::{}\n", safe_id(s), s, kind));
    }
    for (from, to) in &deps {
        out.push_str(&format!("  {} --> {}\n", safe_id(from), safe_id(to)));
    }
    out.push_str("  classDef api fill:#9ECBFF,stroke:#000\n");
    out.push_str("  classDef db fill:#7ED957,stroke:#000\n");
    out.push_str("  classDef cache fill:#FFD43B,stroke:#000\n");
    out.push_str("  classDef other fill:#E5E7EB,stroke:#000\n");
    out
}

fn classify_service_kind(name: &str) -> &'static str {
    let n = name.to_ascii_lowercase();
    if n.contains("postgres") || n.contains("mysql") || n.contains("mongo") || n.contains("db") {
        "db"
    } else if n.contains("redis") || n.contains("memcache") || n.contains("cache") {
        "cache"
    } else if n.contains("api")
        || n.contains("server")
        || n.contains("backend")
        || n.contains("web")
    {
        "api"
    } else {
        "other"
    }
}

// ---------------------------------------------------------------------------
// AI flow view — MCP tool surface, grouped by domain
// ---------------------------------------------------------------------------

pub(crate) fn render_ai_flow(nodes: &[NodeRow]) -> String {
    // Find function-kind nodes whose name starts with "tool_" or whose file
    // path contains "mcp". Cluster by domain prefix of the function name.
    let mut by_domain: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    let mut total = 0usize;

    for (_id, name, kind, file, _s, _e) in nodes {
        let is_function = matches!(kind.as_str(), "FUNCTION" | "METHOD" | "function" | "method");
        if !is_function {
            continue;
        }
        let path = file.to_ascii_lowercase();
        let name_lc = name.to_ascii_lowercase();
        let is_tool = name_lc.starts_with("tool_")
            || name_lc.starts_with("handle_tool_")
            || path.contains("/mcp/")
                && (name_lc.starts_with("handle_") || name_lc.starts_with("run_"));
        if !is_tool {
            continue;
        }
        let domain = classify_tool_domain(&name_lc);
        by_domain.entry(domain).or_default().push(name.clone());
        total += 1;
    }

    if total == 0 {
        return "flowchart LR\n  empty[\"No AI tools detected in graph\"]\n".to_string();
    }

    let mut out = String::from("flowchart LR\n");
    out.push_str(&format!("  hub([\"{} tools\"])\n", total));
    out.push_str("  class hub header\n");

    for (domain, mut tools) in by_domain.into_iter() {
        let dom_id = safe_id(domain);
        out.push_str(&format!("  hub -.- {}\n", dom_id));
        out.push_str(&format!(
            "  subgraph {} [{} · {}]\n",
            dom_id,
            mermaid_safe(domain),
            tools.len()
        ));
        out.push_str("    direction TB\n");
        tools.sort();
        for t in tools.iter().take(6) {
            out.push_str(&format!(
                "    {}__{}[\"{}\"]\n",
                dom_id,
                safe_id(t),
                mermaid_safe(t)
            ));
        }
        if tools.len() > 6 {
            out.push_str(&format!(
                "    {}__more([\"+{} more\"])\n",
                dom_id,
                tools.len() - 6
            ));
        }
        out.push_str("  end\n");
    }
    out.push_str("  classDef header fill:#0d0d0d,stroke:#0d0d0d,color:#fff,font-weight:bold\n");
    out
}

fn classify_tool_domain(name_lc: &str) -> &'static str {
    if name_lc.contains("memory") || name_lc.contains("checkpoint") || name_lc.contains("knowledge")
    {
        "memory"
    } else if name_lc.contains("get")
        || name_lc.contains("grep")
        || name_lc.contains("files")
        || name_lc.contains("toc")
    {
        "navigation"
    } else if name_lc.contains("build")
        || name_lc.contains("test")
        || name_lc.contains("lint")
        || name_lc.contains("exec")
    {
        "feedback-loop"
    } else if name_lc.contains("caller")
        || name_lc.contains("callee")
        || name_lc.contains("trace")
        || name_lc.contains("impact")
        || name_lc.contains("related")
    {
        "call-graph"
    } else if name_lc.contains("route")
        || name_lc.contains("schema")
        || name_lc.contains("env")
        || name_lc.contains("type")
    {
        "schema-routing"
    } else if name_lc.contains("diff")
        || name_lc.contains("changelog")
        || name_lc.contains("history")
    {
        "git"
    } else if name_lc.contains("rename")
        || name_lc.contains("propagate")
        || name_lc.contains("safe_move")
        || name_lc.contains("verify_edit")
    {
        "refactor"
    } else if name_lc.contains("dead")
        || name_lc.contains("cycles")
        || name_lc.contains("duplicates")
        || name_lc.contains("breaking")
    {
        "audit"
    } else {
        "other"
    }
}

/// Check whether a path is under any of the configured exclude prefixes.
/// Mirrors the watcher's exclude semantics so the language scan sees the
/// same file set the indexer would.
fn is_excluded(path: &Path, root: &Path, patterns: &[String]) -> bool {
    let rel = match path.strip_prefix(root) {
        Ok(r) => r,
        Err(_) => return false,
    };
    let rel_str = rel.to_string_lossy();
    if rel_str.is_empty() {
        return false;
    }
    for pat in patterns {
        if pat.is_empty() {
            continue;
        }
        // Match against any path segment so "node_modules" excludes
        // both ./node_modules and ./packages/x/node_modules.
        let pat = pat.trim_matches('/');
        for seg in rel.components() {
            if let std::path::Component::Normal(s) = seg
                && s.to_string_lossy().as_ref() == pat
            {
                return true;
            }
        }
    }
    // Hidden directories starting with '.' (except '.gng' which we want
    // skipped anyway).
    if let Some(c) = rel.components().next()
        && let std::path::Component::Normal(s) = c
    {
        let s = s.to_string_lossy();
        if s.starts_with('.') {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Route map — HTTP routes → handler → 1-hop transitive callees
// ---------------------------------------------------------------------------

/// Max routes drawn before collapsing.
const ROUTEMAP_MAX_ROUTES: usize = 40;
/// Per-route depth of downstream CALLS to render.
const ROUTEMAP_DEPTH: usize = 2;
/// Max child callees pulled in at each depth step.
const ROUTEMAP_FANOUT: usize = 4;

pub(crate) fn render_route_map(nodes: &[NodeRow], edges: &[EdgeRow]) -> String {
    let id_to_node: HashMap<&str, &NodeRow> = nodes.iter().map(|n| (n.0.as_str(), n)).collect();

    // CALLS adjacency: from -> [to, …]
    let mut calls_out: HashMap<&str, Vec<&str>> = HashMap::new();
    for (from, to, kind, _w) in edges {
        if kind == "CALLS" {
            calls_out
                .entry(from.as_str())
                .or_default()
                .push(to.as_str());
        }
    }

    // Find ROUTE nodes and their handler via HANDLES_ROUTE.
    let mut route_to_handler: BTreeMap<&str, &str> = BTreeMap::new();
    for (from, to, kind, _w) in edges {
        if kind == "HANDLES_ROUTE" {
            // HANDLES_ROUTE goes route -> handler (or handler -> route,
            // depending on the schema). Resolve by node kind on either end.
            let (route_id, handler_id) =
                match (id_to_node.get(from.as_str()), id_to_node.get(to.as_str())) {
                    (Some(a), Some(b)) if a.2 == "ROUTE" || a.2 == "route" => {
                        (a.0.as_str(), b.0.as_str())
                    }
                    (Some(a), Some(b)) if b.2 == "ROUTE" || b.2 == "route" => {
                        (b.0.as_str(), a.0.as_str())
                    }
                    _ => continue,
                };
            route_to_handler.insert(route_id, handler_id);
        }
    }

    if route_to_handler.is_empty() {
        return "flowchart LR\n  empty[\"No HTTP routes detected in graph\"]\n".to_string();
    }

    let mut out = String::from("flowchart LR\n");
    let mut emitted_routes = 0usize;

    for (route_id, handler_id) in route_to_handler.iter() {
        if emitted_routes >= ROUTEMAP_MAX_ROUTES {
            out.push_str("  more[\"… more routes truncated …\"]\n");
            break;
        }
        let route_node = match id_to_node.get(route_id) {
            Some(n) => n,
            None => continue,
        };
        let handler_node = match id_to_node.get(handler_id) {
            Some(n) => n,
            None => continue,
        };

        let route_label = route_node.1.to_string();
        let handler_label = handler_node.1.to_string();
        let r_id = format!("r_{}", safe_id(&route_node.0));
        let h_id = format!("h_{}", safe_id(&handler_node.0));

        out.push_str(&format!("  {}[\"{}\"]:::route\n", r_id, route_label));
        out.push_str(&format!("  {}[\"{}\"]:::handler\n", h_id, handler_label));
        out.push_str(&format!("  {} --> {}\n", r_id, h_id));

        // BFS the handler's downstream calls up to ROUTEMAP_DEPTH.
        let mut frontier: Vec<(&str, String)> = vec![(handler_id, h_id.clone())];
        for _depth in 0..ROUTEMAP_DEPTH {
            let mut next: Vec<(&str, String)> = Vec::new();
            for (from_id, from_label_id) in &frontier {
                if let Some(callees) = calls_out.get(from_id) {
                    let mut callees: Vec<&&str> = callees.iter().collect();
                    callees.sort();
                    callees.dedup();
                    for c in callees.iter().take(ROUTEMAP_FANOUT) {
                        if let Some(node) = id_to_node.get(**c) {
                            let c_label_id = format!("n_{}", safe_id(&node.0));
                            out.push_str(&format!(
                                "  {}[\"{}\"]\n  {} --> {}\n",
                                c_label_id, node.1, from_label_id, c_label_id
                            ));
                            next.push((node.0.as_str(), c_label_id));
                        }
                    }
                }
            }
            frontier = next;
            if frontier.is_empty() {
                break;
            }
        }
        emitted_routes += 1;
    }

    out.push_str("  classDef route fill:#ffd700,stroke:#000,stroke-width:2px\n");
    out.push_str("  classDef handler fill:#9ECBFF,stroke:#000,stroke-width:1px\n");
    out
}

/// Mermaid-safe identifier from any string (alphanumeric + underscore only).
fn safe_id(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .trim_start_matches('_')
        .to_string()
}

// ---------------------------------------------------------------------------
// Manifest helpers
// ---------------------------------------------------------------------------

pub fn current_graph_version(project_root: &Path) -> String {
    graph_version(project_root)
}

fn graph_version(project_root: &Path) -> String {
    let git_head = Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["rev-parse", "--short", "HEAD"])
        .output();
    if let Ok(out) = git_head
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    // Fall back to unix timestamp.
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("ts-{}", secs)
}

fn now_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Minimal RFC3339-ish formatter; depends only on libc-free arithmetic.
    // For full correctness most callers can re-parse, but downstream just
    // stores the string verbatim.
    format_iso8601_from_unix(secs)
}

fn format_iso8601_from_unix(secs: i64) -> String {
    // Algorithm: civil_from_days, per Howard Hinnant.
    let days = secs.div_euclid(86_400);
    let time_of_day = secs.rem_euclid(86_400);
    let hour = time_of_day / 3600;
    let minute = (time_of_day % 3600) / 60;
    let second = time_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, m, d, hour, minute, second
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn n(id: &str, name: &str, kind: &str, file: &str) -> NodeRow {
        (id.into(), name.into(), kind.into(), file.into(), 1, 2)
    }
    fn e(from: &str, to: &str) -> EdgeRow {
        (from.into(), to.into(), "CALLS".into(), 1)
    }

    #[test]
    fn render_views_from_graph_emits_all_heuristic_views() {
        let nodes = vec![
            n("a1", "alpha_one", "FUNCTION", "src/alpha/a.rs"),
            n("b1", "beta_one", "FUNCTION", "src/beta/b.rs"),
        ];
        let edges = vec![e("a1", "b1")];
        // A path with no migrations dir → ER view is omitted, the other 9 stay.
        let views = render_views_from_graph(&nodes, &edges, &std::env::temp_dir(), &[]);
        let names: Vec<&str> = views.iter().map(|(v, _)| v.as_str()).collect();
        for expected in [
            "architecture",
            "hotspots",
            "dependency",
            "deadcode",
            "routemap",
            "languages",
            "userflow",
            "systemdesign",
            "aiflow",
        ] {
            assert!(names.contains(&expected), "missing view: {expected}");
        }
        // Architecture always carries a mermaid graph header.
        let (_, arch) = views.iter().find(|(v, _)| v == "architecture").unwrap();
        assert!(
            arch.contains("graph"),
            "architecture must be a mermaid graph"
        );
    }

    #[test]
    fn slug_is_mermaid_safe() {
        assert_eq!(slug("foo_bar"), "foo_bar");
        assert_eq!(slug("HotSpot::method"), "hotspot_method");
        assert_eq!(slug("  weird !! name  "), "weird_name");
        assert_eq!(slug(""), "n");
        assert_eq!(slug("123start"), "n123start");
        // Regression: kebab dashes collided with Mermaid keywords like `graph`.
        // Underscore separator dodges that entirely.
        assert_eq!(slug("graph store"), "graph_store");
        assert_eq!(slug("subgraph foo"), "subgraph_foo");
    }

    #[test]
    fn module_of_strips_src_prefix() {
        assert_eq!(module_of("src/mcp/mod.rs"), "mcp");
        assert_eq!(module_of("./src/main.rs"), "main");
        assert_eq!(module_of("crates/foo/src/lib.rs"), "foo");
        assert_eq!(module_of("README.md"), "README");
    }

    #[test]
    fn architecture_sorted_and_deduped() {
        let nodes = vec![
            n("a1", "alpha_one", "FUNCTION", "src/alpha/a.rs"),
            n("a2", "alpha_two", "FUNCTION", "src/alpha/a.rs"),
            n("a3", "alpha_three", "FUNCTION", "src/alpha/a.rs"),
            n("a4", "alpha_four", "FUNCTION", "src/alpha/a.rs"),
            n("a5", "alpha_five", "FUNCTION", "src/alpha/a.rs"),
            n("b1", "beta_one", "FUNCTION", "src/beta/b.rs"),
            n("b2", "beta_two", "FUNCTION", "src/beta/b.rs"),
            n("b3", "beta_three", "FUNCTION", "src/beta/b.rs"),
            n("b4", "beta_four", "FUNCTION", "src/beta/b.rs"),
            n("b5", "beta_five", "FUNCTION", "src/beta/b.rs"),
        ];
        let edges = vec![e("a1", "b1"), e("a2", "b2"), e("a3", "b3"), e("b1", "a1")];
        let out = render_architecture(&nodes, &edges);
        let alpha_pos = out.find("alpha[alpha]").expect("alpha node");
        let beta_pos = out.find("beta[beta]").expect("beta node");
        assert!(alpha_pos < beta_pos, "nodes must be alphabetically sorted");
        let a_to_b = "alpha --> beta";
        let b_to_a = "beta --> alpha";
        // Edges deduped — only one occurrence of each directed pair.
        assert_eq!(out.matches(a_to_b).count(), 1);
        assert_eq!(out.matches(b_to_a).count(), 1);
        assert!(out.starts_with("graph LR\n"));
    }

    #[test]
    fn architecture_collapses_small_modules() {
        let mut nodes = Vec::new();
        // big module with 10 functions
        for i in 0..10 {
            nodes.push(n(
                &format!("big{}", i),
                &format!("big_{}", i),
                "FUNCTION",
                "src/big/x.rs",
            ));
        }
        // small module with 2 functions
        for i in 0..2 {
            nodes.push(n(
                &format!("sm{}", i),
                &format!("sm_{}", i),
                "FUNCTION",
                "src/tiny/y.rs",
            ));
        }
        let edges = vec![e("big0", "sm0"), e("sm0", "big0")];
        let out = render_architecture(&nodes, &edges);
        assert!(out.contains("big[big]"));
        assert!(!out.contains("tiny[tiny]"), "tiny must collapse into other");
        assert!(out.contains("other[other]"));
    }

    #[test]
    fn hotspots_top_three_callers_only() {
        let mut nodes = vec![n("hot", "popular", "FUNCTION", "src/h.rs")];
        for i in 0..5 {
            nodes.push(n(
                &format!("c{}", i),
                &format!("caller_{}", i),
                "FUNCTION",
                "src/c.rs",
            ));
        }
        // c0 calls hot 3x, c1 calls hot 2x, c2 calls hot 1x — all 3 should
        // appear. c3 and c4 each call hot once but lose the name tiebreak.
        let mut edges = vec![
            e("c0", "hot"),
            e("c0", "hot"),
            e("c0", "hot"),
            e("c1", "hot"),
            e("c1", "hot"),
            e("c2", "hot"),
            e("c3", "hot"),
            e("c4", "hot"),
        ];
        edges.shuffle_in_place();
        let out = render_hotspots(&nodes, &edges);
        assert!(out.contains("popular"));
        assert!(out.contains("caller_0"));
        assert!(out.contains("caller_1"));
        assert!(out.contains("caller_2"));
        assert!(
            !out.contains("caller_3"),
            "low-rank caller should be excluded"
        );
        assert!(
            !out.contains("caller_4"),
            "low-rank caller should be excluded"
        );
        // Edges deduped.
        assert_eq!(out.matches("--> popular").count(), 3);
    }

    // tiny shuffle for determinism in the test (we want to assert sort
    // produces the same output regardless of input order).
    trait ShuffleInPlace {
        fn shuffle_in_place(&mut self);
    }
    impl<T> ShuffleInPlace for Vec<T> {
        fn shuffle_in_place(&mut self) {
            // pseudo-shuffle: reverse halves
            let mid = self.len() / 2;
            self[..mid].reverse();
            self[mid..].reverse();
        }
    }
}
