//! Progress reporting for long-running MCP tool calls.
//!
//! A tool that works for minutes without emitting anything is indistinguishable
//! from a hung one. The client's idle watchdog eventually aborts it — and that
//! abort tears down the whole stdio server, so every other tool in the session
//! dies with it. `code_embed_index` did exactly this: ~30 minutes of real work,
//! no output, aborted at 1800s, and all 129 tools vanished mid-session.
//!
//! `notifications/progress` is the protocol's answer. stderr is not: it never
//! reaches the client's timer, which is why the CLI-side progress lines added
//! for the same problem do not help when the work runs inside `gng mcp`.
//!
//! Why the sender travels with the token, rather than a global channel like
//! [`crate::alerts`]: tools do not run in the `gng mcp` process. That is a thin
//! bridge which byte-pumps a unix socket to the daemon, and the daemon serves
//! every client on its OWN per-connection channel. A process-global sink would
//! push into the wrong process, or into a channel belonging to somebody else's
//! connection. So the writer for *this* request rides in the task-local next to
//! its token, and the frame goes straight back the way the request came.
//!
//! Both live in a task-local rather than in parameters so deep worker code can
//! report without every signature in between growing a channel argument. No
//! sink (the client did not ask for progress, or this is a CLI run with no MCP
//! peer at all) makes [`report`] a cheap no-op.

use serde_json::{Value, json};

/// Where progress for the in-flight request should be written.
#[derive(Clone)]
pub struct Sink {
    /// The `progressToken` the client sent in `params._meta`.
    pub token: Value,
    /// The writer for the connection this request arrived on.
    pub tx: tokio::sync::mpsc::UnboundedSender<String>,
}

tokio::task_local! {
    pub static SINK: Option<Sink>;
}

/// Build a sink from a request's params, if the client asked for progress.
/// Returns None when `_meta.progressToken` is absent — most calls.
pub fn sink_for(
    params: Option<&Value>,
    tx: &tokio::sync::mpsc::UnboundedSender<String>,
) -> Option<Sink> {
    params
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get("progressToken"))
        .cloned()
        .map(|token| Sink {
            token,
            tx: tx.clone(),
        })
}

/// Serialize one `notifications/progress` frame.
pub fn frame(token: &Value, progress: u64, total: Option<u64>, message: &str) -> Value {
    let mut params = json!({ "progressToken": token, "progress": progress });
    if let Some(t) = total {
        params["total"] = json!(t);
    }
    params["message"] = json!(message);
    json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": params })
}

/// Report progress for the current request. No-op without a sink.
pub fn report(progress: u64, total: Option<u64>, message: impl Into<String>) {
    let sink = match SINK.try_with(|s| s.clone()) {
        Ok(Some(s)) => s,
        _ => return,
    };
    let f = frame(&sink.token, progress, total, &message.into());
    if let Ok(s) = serde_json::to_string(&f) {
        let _ = sink.tx.send(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sink_is_none_without_a_progress_token() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let params = json!({ "name": "code_get", "arguments": {} });
        assert!(sink_for(Some(&params), &tx).is_none());
    }

    #[test]
    fn sink_is_built_from_meta_progress_token() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let params = json!({ "name": "x", "_meta": { "progressToken": 7 } });
        assert_eq!(sink_for(Some(&params), &tx).unwrap().token, json!(7));
    }

    /// The frame must match the MCP shape the client watches for; a wrong
    /// method name reads as "no progress" and the watchdog still fires.
    #[test]
    fn frame_has_the_protocol_shape() {
        let f = frame(&json!("tok"), 3, Some(7), "working");
        assert_eq!(f["jsonrpc"], "2.0");
        assert_eq!(f["method"], "notifications/progress");
        assert_eq!(f["params"]["progressToken"], json!("tok"));
        assert_eq!(f["params"]["progress"], json!(3));
        assert_eq!(f["params"]["total"], json!(7));
        assert_eq!(f["params"]["message"], json!("working"));
    }

    /// Worker code calls report() unconditionally, including from the CLI where
    /// there is no MCP peer. That must never panic.
    #[tokio::test]
    async fn report_without_a_sink_is_a_noop() {
        SINK.scope(None, async { report(1, None, "dropped") }).await;
    }

    #[tokio::test]
    async fn report_writes_a_frame_to_this_connection() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = Sink {
            token: json!("tok-1"),
            tx,
        };
        SINK.scope(Some(sink), async { report(3, Some(7), "working") })
            .await;
        let got: Value = serde_json::from_str(&rx.try_recv().expect("a frame")).unwrap();
        assert_eq!(got["method"], "notifications/progress");
        assert_eq!(got["params"]["progressToken"], json!("tok-1"));
        assert_eq!(got["params"]["progress"], json!(3));
    }
}
