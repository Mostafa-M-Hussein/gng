//! Upload an indexed document to the dashboard so teammates can browse it
//! without the owner's daemon being online.
//!
//! Mirrors `diagrams::upload_views`: best-effort, license-key authenticated,
//! POSTs to `/project/:project_key/docs`. Runs in-process in the daemon/MCP
//! server right after `doc_insert`, where the live store is available — so it
//! never hits the read-only-export staleness race that a separate `gng export`
//! process would.

use crate::diagrams::{current_graph_version, project_key_for};
use crate::doc_parser::{DocChunk, DocMeta};
use crate::license::{LicenseCache, machine_fingerprint};
use anyhow::{Context, Result};
use std::path::Path;

const DEFAULT_API_BASE: &str = "https://api.ganglia.dev";

/// POST a single document + its chunks to the dashboard. Returns `Ok(false)`
/// when there is no license to authenticate with (free / offline users still
/// get the local index); `Ok(true)` on a successful upload; `Err` on a real
/// network/server failure so the caller can log it without aborting the index.
pub async fn upload_doc(root: &Path, meta: &DocMeta, chunks: &[DocChunk]) -> Result<bool> {
    let license_key = std::env::var("GNG_LICENSE_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
        .unwrap_or_else(|| LicenseCache::load().key);
    if license_key.is_empty() {
        return Ok(false);
    }

    let project_key = project_key_for(root);
    let base = std::env::var("GNG_API_BASE").unwrap_or_else(|_| DEFAULT_API_BASE.to_string());
    let url = format!("{base}/project/{project_key}/docs");

    let device_fp = machine_fingerprint();
    let project_name = root
        .canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project")
        .to_string();

    let chunk_json: Vec<_> = chunks
        .iter()
        .map(|ch| {
            serde_json::json!({
                "chunk_index": ch.chunk_index,
                "heading": ch.heading,
                "text": ch.text,
                "token_count": ch.token_count,
                "chunk_type": ch.chunk_type,
            })
        })
        .collect();

    let body = serde_json::json!({
        "doc_id": meta.doc_id,
        "source_file": meta.source_file,
        "title": meta.title,
        "graph_version": current_graph_version(root),
        "chunks": chunk_json,
        "device_fp": device_fp,
        "name": project_name,
    });

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent(concat!("gng/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("failed to build http client")?;

    let resp = client
        .post(&url)
        .header("x-license-key", &license_key)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;

    if !resp.status().is_success() {
        anyhow::bail!(
            "server returned {} for doc {}: {}",
            resp.status(),
            meta.doc_id,
            resp.text().await.unwrap_or_default()
        );
    }
    Ok(true)
}
