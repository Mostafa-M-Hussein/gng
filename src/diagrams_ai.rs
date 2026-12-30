//! AI-driven diagram generation for the three "knowledge" views (aiflow,
//! userflow, systemdesign) that heuristic rendering can't satisfy.
//!
//! The pipeline is intentionally light for v1:
//! 1. Skim the code graph for the top-degree entities (most-connected nodes).
//! 2. Hand the entity list + a small ontology + a view brief to an Ollama
//!    chat endpoint via reqwest.
//! 3. Sanitize the response, strip code fences, accept only Mermaid that
//!    starts with `flowchart` or `graph`.
//! 4. On ANY failure (network, model returns garbage, timeout) return None
//!    so the caller falls back to the existing heuristic render path.
//!
//! Opt-in:
//!   GL_AI_DIAGRAMS=1            enable
//!   GL_AI_DIAGRAMS_URL=...      override the Ollama base URL (default 127.0.0.1:11435)
//!   GL_AI_DIAGRAMS_MODEL=...    override the model (default qwen2.5-72b-instruct)
//!
//! Phase B per the 2dae5b99 deliberation — covers the three empty views
//! without touching the api, schema, or the deterministic views.

use serde::{Deserialize, Serialize};
use std::time::Duration;

type NodeRow = (String, String, String, String, i64, i64);
type EdgeRow = (String, String, String, i64);

/// Minimal ontology — five categories that cover the three target views.
/// Embedded as a const string so the prompt stays self-contained and the
/// model doesn't have to look it up.
const ONTOLOGY: &str = "\
- Agent       :: an LLM-driven actor or autonomous loop (prompt + model + tools).
- Tool        :: a callable surface an Agent or service invokes (MCP tool, function, RPC).
- Page        :: a user-facing route / view / screen that a human navigates to.
- Route       :: an HTTP / RPC endpoint that handles requests.
- Service     :: a background worker, daemon, queue consumer, or domain module.
- Datastore   :: any persistent storage (database, cache, file, search index).";

const MODEL_DEFAULT: &str = "qwen2.5-72b-instruct";
const BASE_URL_DEFAULT: &str = "http://127.0.0.1:11435";
const TIMEOUT_SECS: u64 = 90;
const MAX_ENTITIES_IN_PROMPT: usize = 60;
const MAX_EDGES_IN_PROMPT: usize = 60;

/// Try to generate a Mermaid diagram via the configured Ollama endpoint.
/// Returns None if AI generation is disabled, the endpoint is unreachable,
/// the response is malformed, or the resulting Mermaid is suspiciously
/// short. Caller falls back to the deterministic heuristic on None.
pub async fn try_ai_generate(view: &str, nodes: &[NodeRow], edges: &[EdgeRow]) -> Option<String> {
    if !enabled() {
        return None;
    }
    if nodes.is_empty() {
        return None;
    }
    let base = std::env::var("GL_AI_DIAGRAMS_URL").unwrap_or_else(|_| BASE_URL_DEFAULT.to_string());
    let model = std::env::var("GL_AI_DIAGRAMS_MODEL").unwrap_or_else(|_| MODEL_DEFAULT.to_string());

    let prompt = build_prompt(view, nodes, edges)?;
    tracing::debug!(
        target = "diagrams_ai",
        "generating {view}: prompt={} chars, model={}",
        prompt.len(),
        model
    );

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(TIMEOUT_SECS))
        .build()
        .ok()?;

    let req = GenerateRequest {
        model: &model,
        prompt: &prompt,
        stream: false,
        options: GenerateOptions {
            temperature: 0.2,
            num_predict: 2048,
        },
    };

    let url = format!("{}/api/generate", base.trim_end_matches('/'));

    // Retry once on 429 — the bridge can hit short-window rate limits when
    // several views fire back-to-back.
    let resp = match client.post(&url).json(&req).send().await {
        Ok(r) if r.status().as_u16() == 429 => {
            tracing::debug!(
                target = "diagrams_ai",
                "{view}: 429, backing off 15s then retrying"
            );
            tokio::time::sleep(Duration::from_secs(15)).await;
            client.post(&url).json(&req).send().await.ok()?
        }
        Ok(r) => r,
        Err(_) => return None,
    };
    if !resp.status().is_success() {
        tracing::debug!(
            target = "diagrams_ai",
            "non-2xx from {url}: {}",
            resp.status()
        );
        return None;
    }
    let body: GenerateResponse = resp.json().await.ok()?;
    let mermaid = extract_mermaid(&body.response)?;
    let cleaned = sanitize(&mermaid);
    if cleaned.lines().filter(|l| !l.trim().is_empty()).count() < 2 {
        return None;
    }
    Some(cleaned)
}

fn enabled() -> bool {
    matches!(
        std::env::var("GL_AI_DIAGRAMS").ok().as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

#[derive(Serialize)]
struct GenerateRequest<'a> {
    model: &'a str,
    prompt: &'a str,
    stream: bool,
    options: GenerateOptions,
}

#[derive(Serialize)]
struct GenerateOptions {
    temperature: f32,
    num_predict: i32,
}

#[derive(Deserialize)]
struct GenerateResponse {
    response: String,
}

fn build_prompt(view: &str, nodes: &[NodeRow], edges: &[EdgeRow]) -> Option<String> {
    let view_brief = match view {
        "aiflow" => {
            "AI / LLM tools, agents, prompts, and the data flow between them. \
             Show how a user request enters, which agent picks it up, what tools \
             or models the agent calls, and where the response lands. If the codebase has no \
             LLM / Agent / Tool entities, return the empty-template at the bottom."
        }
        "userflow" => {
            "User-facing pages and the navigation between them. Each page is a node \
             (use its route or path as the label), each arrow is a navigation transition \
             (link click, form submit, redirect, route guard). Group related pages with \
             subgraph blocks when they share a parent route."
        }
        "systemdesign" => {
            "Services, datastores, message queues, external APIs, and the runtime data flow \
             between them. Group related services in subgraphs (e.g. \"API layer\", \"Workers\", \
             \"Datastores\"). Show direction of data flow with arrows."
        }
        _ => return None,
    };

    let entities = sample_entities(nodes, edges, MAX_ENTITIES_IN_PROMPT);
    let edge_sample = sample_edges(edges, MAX_EDGES_IN_PROMPT);

    Some(format!(
        "You are a software architect. You will produce a Mermaid diagram for the \"{view}\" view \
         of a real codebase.\n\
         \n\
         WHAT THIS VIEW SHOWS:\n\
         {view_brief}\n\
         \n\
         ONTOLOGY (use these categories to decide which entities belong in this view):\n\
         {ONTOLOGY}\n\
         \n\
         TOP CODE ENTITIES (id | name | kind | file):\n\
         {entities}\n\
         \n\
         SAMPLE EDGES (from_id | to_id | relation):\n\
         {edge_sample}\n\
         \n\
         REQUIREMENTS:\n\
         - Output ONLY raw Mermaid syntax. NO markdown fences (no ```mermaid). NO commentary.\n\
         - Start with `flowchart LR` or `flowchart TB` on the first line.\n\
         - Use HUMAN labels inside [brackets] — not the raw entity id. Quote labels containing spaces or punctuation.\n\
         - Cap at 40 nodes. Pick only nodes that actually fit this view per the ontology.\n\
         - Group with `subgraph` blocks when natural.\n\
         - If no entities match this view, emit exactly:\n\
         flowchart LR\n\
           empty[\"No {view} entities detected\"]\n\
         \n\
         MERMAID:\n",
    ))
}

fn sample_entities(nodes: &[NodeRow], edges: &[EdgeRow], max: usize) -> String {
    // Skip test / spec / benchmark / vendor nodes — they pollute the signal
    // for the three knowledge views and explode the prompt.
    fn is_noise(name: &str, file: &str) -> bool {
        let f = file.to_ascii_lowercase();
        let n = name.to_ascii_lowercase();
        f.contains("/test/")
            || f.contains("/tests/")
            || f.contains(".test.")
            || f.contains(".spec.")
            || f.contains("/benchmarks/")
            || f.contains("/bench/")
            || f.contains("/vendor/")
            || f.contains("/node_modules/")
            || n.starts_with("test_")
            || n.ends_with("_test")
    }
    let mut degree: std::collections::HashMap<&str, i64> = std::collections::HashMap::new();
    for (from, to, _, _) in edges {
        *degree.entry(from.as_str()).or_insert(0) += 1;
        *degree.entry(to.as_str()).or_insert(0) += 1;
    }
    let mut ranked: Vec<&NodeRow> = nodes
        .iter()
        .filter(|(_, name, _, file, _, _)| !is_noise(name, file))
        .collect();
    ranked.sort_by_key(|n| std::cmp::Reverse(degree.get(n.0.as_str()).copied().unwrap_or(0)));
    ranked.truncate(max);
    let mut out = String::new();
    // Trim file path to basename + parent for prompt economy.
    fn trim_path(p: &str) -> &str {
        let trimmed = p.rsplitn(3, '/').collect::<Vec<&str>>();
        match trimmed.len() {
            3 => &p[p.len() - trimmed[0].len() - trimmed[1].len() - 1..],
            _ => p,
        }
    }
    for (_id, name, kind, file, _, _) in ranked {
        out.push_str("- ");
        out.push_str(name);
        out.push_str(" | ");
        out.push_str(kind);
        out.push_str(" | ");
        out.push_str(trim_path(file));
        out.push('\n');
    }
    out
}

fn sample_edges(edges: &[EdgeRow], max: usize) -> String {
    let mut out = String::new();
    for (from, to, rel, _) in edges.iter().take(max) {
        out.push_str("- ");
        out.push_str(from);
        out.push_str(" | ");
        out.push_str(to);
        out.push_str(" | ");
        out.push_str(rel);
        out.push('\n');
    }
    out
}

/// Pull Mermaid out of the model response. Strips ```mermaid / ``` fences,
/// trims leading commentary up to the first `flowchart` or `graph` token,
/// and rejects anything that doesn't begin with a Mermaid header.
fn extract_mermaid(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_string();
    // Strip an opening fence.
    if let Some(rest) = s.strip_prefix("```mermaid") {
        s = rest.trim_start().to_string();
    } else if let Some(rest) = s.strip_prefix("```") {
        s = rest.trim_start().to_string();
    }
    // Strip a closing fence.
    if let Some(end) = s.find("```") {
        s = s[..end].to_string();
    }
    let s = s.trim();
    // Trim any leading prose before the actual diagram header.
    let start = s
        .find("flowchart ")
        .or_else(|| s.find("flowchart\n"))
        .or_else(|| s.find("graph "))
        .or_else(|| s.find("graph\n"))?;
    Some(s[start..].trim().to_string())
}

/// Strip lines that contain HTML/JS injection attempts. Mermaid `securityLevel: strict`
/// on the client already protects rendering, but we belt-and-brace at the source.
fn sanitize(mermaid: &str) -> String {
    let mut out = String::with_capacity(mermaid.len());
    for line in mermaid.lines() {
        let lc = line.to_ascii_lowercase();
        if lc.contains("<script")
            || lc.contains("</script")
            || lc.contains("javascript:")
            || lc.contains("data:text/html")
            || lc.contains("onerror=")
            || lc.contains("onclick=")
        {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_handles_bare_mermaid() {
        let m = "flowchart LR\n  a[A] --> b[B]\n";
        let out = extract_mermaid(m).unwrap();
        assert!(out.starts_with("flowchart LR"));
    }

    #[test]
    fn extract_strips_fences() {
        let m = "```mermaid\nflowchart LR\n  a[A] --> b[B]\n```";
        let out = extract_mermaid(m).unwrap();
        assert!(out.starts_with("flowchart LR"));
        assert!(!out.contains("```"));
    }

    #[test]
    fn extract_skips_preamble() {
        let m = "Sure, here you go:\n\nflowchart TB\n  x[X]\n";
        let out = extract_mermaid(m).unwrap();
        assert!(out.starts_with("flowchart TB"));
    }

    #[test]
    fn extract_rejects_garbage() {
        assert!(extract_mermaid("I cannot do that.").is_none());
        assert!(extract_mermaid("").is_none());
    }

    #[test]
    fn sanitize_strips_script() {
        let bad = "flowchart LR\n  a[<script>alert(1)</script>] --> b\n";
        let clean = sanitize(bad);
        assert!(!clean.contains("script"));
        assert!(clean.contains("flowchart LR"));
    }

    #[test]
    fn enabled_only_for_truthy() {
        // not set
        unsafe {
            std::env::remove_var("GL_AI_DIAGRAMS");
        }
        assert!(!enabled());
        unsafe {
            std::env::set_var("GL_AI_DIAGRAMS", "1");
        }
        assert!(enabled());
        unsafe {
            std::env::set_var("GL_AI_DIAGRAMS", "true");
        }
        assert!(enabled());
        unsafe {
            std::env::set_var("GL_AI_DIAGRAMS", "no");
        }
        assert!(!enabled());
        unsafe {
            std::env::remove_var("GL_AI_DIAGRAMS");
        }
    }
}
