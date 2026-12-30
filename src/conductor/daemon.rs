//! Conductor coordinator daemon — a unix-socket JSON-RPC server exposing the
//! conflict engine to long-lived clients (editors, the future VS Code extension,
//! or scripts) without re-spawning `gng` per query. The in-process overlay cache
//! (see `open_overlay`) makes repeated queries cheap across a daemon's lifetime.
//!
//! Methods (JSON-RPC 2.0, one request per line):
//!   - `conductor/ping`                         → {"ok": true}
//!   - `conductor/conflicts` {base, head}       → CiReport
//!   - `conductor/worktree_conflicts` {against?} → [PairConflicts]
use anyhow::Result;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

/// Default socket path for a repo: `<repo>/.gng/conductor.sock`.
pub fn default_socket(repo: &Path) -> PathBuf {
    repo.join(".gng").join("conductor.sock")
}

/// Bind `socket` and serve conflict queries for `repo` until the task is dropped.
pub async fn serve(repo: PathBuf, socket: PathBuf) -> Result<()> {
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let _ = std::fs::remove_file(&socket); // clear a stale socket from a prior run
    let listener = UnixListener::bind(&socket)?;
    eprintln!("conductor daemon listening on {}", socket.display());

    loop {
        let (stream, _addr) = listener.accept().await?;
        let repo = repo.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_conn(stream, &repo).await {
                eprintln!("conductor: connection error: {e}");
            }
        });
    }
}

async fn handle_conn(stream: UnixStream, repo: &Path) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let resp = dispatch(repo, &line).await;
        let mut s = serde_json::to_string(&resp)?;
        s.push('\n');
        write.write_all(s.as_bytes()).await?;
        write.flush().await?;
    }
    Ok(())
}

async fn dispatch(repo: &Path, line: &str) -> Value {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return json!({
                "jsonrpc": "2.0", "id": Value::Null,
                "error": {"code": -32700, "message": format!("parse error: {e}")}
            });
        }
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    match run_method(repo, method, &params).await {
        Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
        Err(e) => json!({
            "jsonrpc": "2.0", "id": id,
            "error": {"code": -32000, "message": e.to_string()}
        }),
    }
}

async fn run_method(repo: &Path, method: &str, params: &Value) -> Result<Value> {
    match method {
        "conductor/ping" => Ok(json!({"ok": true})),
        "conductor/conflicts" => {
            let base = params
                .get("base")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing 'base'"))?;
            let head = params
                .get("head")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing 'head'"))?;
            let report = super::run_ci(repo, base, head).await?;
            Ok(serde_json::to_value(report)?)
        }
        "conductor/worktree_conflicts" => {
            let against: Vec<String> = match params.get("against") {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                _ => Vec::new(),
            };
            let pairs = super::worktree_conflicts(repo, &against).await?;
            Ok(serde_json::to_value(pairs)?)
        }
        other => anyhow::bail!("unknown method: {other}"),
    }
}
