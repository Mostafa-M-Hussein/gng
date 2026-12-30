//! Group chat bus — the conversation layer over a squad.
//!
//! One append-only `.conductor/chat.jsonl` is the single record of the group's
//! conversation (the group IS the squad). Delivery of a message to an agent
//! happens elsewhere (the master's send-keys path) — this module is the record,
//! never a second delivery channel.
//!
//! Hardened per the design deliberation: schema-versioned so the extension
//! reader isn't coupled to an unversioned format; `route` enforces reply-to-one
//! (an @mention resolves to a single recipient, not a fan-out); `from` is
//! stamped by the caller (the CLI stamps `human`, the MCP tool stamps the
//! agent's window) so identity can't be forged from inside a message.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Bump when the on-disk `ChatMessage` shape changes; the extension checks it.
pub const CHAT_SCHEMA_VERSION: u32 = 1;

fn default_schema() -> u32 {
    CHAT_SCHEMA_VERSION
}

/// One line in `.conductor/chat.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    #[serde(default = "default_schema")]
    pub schema_version: u32,
    pub id: String,
    /// Unix seconds.
    pub ts: i64,
    /// `"human" | "master" | "<agent-window>" | "system"`. Stamped by the caller.
    pub from: String,
    /// `"all" | "human" | "master" | "<agent-window>"`.
    pub to: String,
    /// `message | mention | broadcast | escalation | conflict | skill | system`.
    pub kind: String,
    pub text: String,
    #[serde(default)]
    pub mentions: Vec<String>,
    /// Parent message id → threads ("chats inside chats").
    #[serde(default)]
    pub thread: Option<String>,
}

/// Extract `@window` mentions from message text. PURE. A bare `@` or trailing
/// punctuation is ignored; windows are `[A-Za-z0-9_-]`.
pub fn parse_mentions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in text.split_whitespace() {
        if let Some(rest) = tok.strip_prefix('@') {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if !name.is_empty() && !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// Resolve the single recipient of a message. PURE — enforces reply-to-one:
/// an explicit `to` wins; otherwise the first @mention is the recipient;
/// otherwise it goes to `all`. A mention never fans out to multiple agents.
pub fn route(text: &str, explicit_to: Option<&str>) -> String {
    if let Some(t) = explicit_to {
        let t = t.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    parse_mentions(text)
        .into_iter()
        .next()
        .unwrap_or_else(|| "all".to_string())
}

/// Build a chat message. `from` MUST be stamped by the trusted caller. `id` and
/// `ts` are generated; `mentions` are parsed from the text.
pub fn new_message(
    from: &str,
    to: &str,
    kind: &str,
    text: &str,
    thread: Option<String>,
) -> ChatMessage {
    ChatMessage {
        schema_version: CHAT_SCHEMA_VERSION,
        id: uuid::Uuid::new_v4().to_string(),
        ts: chrono::Utc::now().timestamp(),
        from: from.to_string(),
        to: to.to_string(),
        kind: kind.to_string(),
        text: text.to_string(),
        mentions: parse_mentions(text),
        thread,
    }
}

fn chat_path(repo: &Path) -> PathBuf {
    repo.join(".conductor").join("chat.jsonl")
}

/// Append one message to the bus. O_APPEND so concurrent agents are
/// line-atomic on a local filesystem.
pub fn append_message(repo: &Path, msg: &ChatMessage) -> Result<()> {
    use std::io::Write;
    let p = chat_path(repo);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let line = serde_json::to_string(msg)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
        .map_err(|e| anyhow!("cannot open {}: {e}", p.display()))?;
    writeln!(f, "{line}").map_err(|e| anyhow!("cannot append chat: {e}"))?;
    Ok(())
}

/// Load all messages (skips malformed lines rather than failing the whole read).
pub fn load_messages(repo: &Path) -> Vec<ChatMessage> {
    let raw = match std::fs::read_to_string(chat_path(repo)) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<ChatMessage>(l).ok())
        .collect()
}

/// Messages strictly newer than `since` (Unix seconds). The extension polls
/// with the last ts it has seen to avoid re-reading the whole log.
pub fn tail_since(repo: &Path, since: i64) -> Vec<ChatMessage> {
    load_messages(repo)
        .into_iter()
        .filter(|m| m.ts > since)
        .collect()
}

/// Resolve `(main_repo_root, agent_window)` from an agent's worktree. An agent's
/// MCP server is scoped to its worktree, but the squad chat lives in the MAIN
/// repo — this maps one to the other and finds which agent the worktree is, so
/// `from` is stamped from identity (an agent can't forge it).
pub fn squad_identity(worktree: &Path) -> Option<(PathBuf, String)> {
    let out = Command::new("git")
        .args([
            "-C",
            &worktree.display().to_string(),
            "rev-parse",
            "--git-common-dir",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let common = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let common_path = {
        let p = Path::new(&common);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            worktree.join(p)
        }
    };
    let main_repo = common_path.parent()?.to_path_buf();
    let raw = std::fs::read_to_string(main_repo.join(".conductor").join("swarm.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let wt_canon = worktree.canonicalize().ok()?;
    for a in v.get("agents")?.as_array()? {
        let awt = a.get("worktree").and_then(|w| w.as_str())?;
        if Path::new(awt).canonicalize().ok().as_deref() == Some(wt_canon.as_path()) {
            let window = a.get("window").and_then(|w| w.as_str())?.to_string();
            return Some((main_repo, window));
        }
    }
    None
}

/// Agent-facing: post to the group chat AS this agent. `from` is stamped from the
/// worktree identity (no spoofing); reply-to-one routing applies. Returns status.
pub fn agent_say(
    worktree: &Path,
    to: Option<&str>,
    text: &str,
    thread: Option<String>,
) -> Result<String> {
    let (main_repo, window) =
        squad_identity(worktree).ok_or_else(|| anyhow!("not an agent worktree in a squad"))?;
    let recipient = route(text, to);
    let kind = if recipient == "all" {
        "message"
    } else {
        "mention"
    };
    let msg = new_message(&window, &recipient, kind, text, thread);
    append_message(&main_repo, &msg)?;
    Ok(format!("posted to the group as {window} → {recipient}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("chattest-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".conductor")).unwrap();
        d
    }

    #[test]
    fn parse_mentions_extracts_windows() {
        assert_eq!(
            parse_mentions("hey @fix-auth and @add_cache go"),
            vec!["fix-auth", "add_cache"]
        );
        assert_eq!(parse_mentions("@one, @one again"), vec!["one"]); // dedup, strips comma
        assert!(parse_mentions("no mentions here").is_empty());
        assert!(parse_mentions("bare @ ignored").is_empty());
    }

    #[test]
    fn route_enforces_reply_to_one() {
        // explicit recipient wins
        assert_eq!(route("@a hello", Some("b")), "b");
        // first mention is the single recipient (never a fan-out)
        assert_eq!(route("@a and @b", None), "a");
        // no mention → all
        assert_eq!(route("status update", None), "all");
        // blank explicit falls through to mention
        assert_eq!(route("@c hi", Some("  ")), "c");
    }

    #[test]
    fn append_load_tail_roundtrip() {
        let d = tmp("rt");
        assert!(load_messages(&d).is_empty());
        let m1 = ChatMessage {
            ts: 100,
            ..new_message("human", "fix-auth", "mention", "@fix-auth do X", None)
        };
        let m2 = ChatMessage {
            ts: 200,
            ..new_message("fix-auth", "human", "message", "done", None)
        };
        append_message(&d, &m1).unwrap();
        append_message(&d, &m2).unwrap();
        let all = load_messages(&d);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].mentions, vec!["fix-auth"]);
        assert_eq!(all[0].schema_version, CHAT_SCHEMA_VERSION);
        // tail_since is exclusive
        let recent = tail_since(&d, 100);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].from, "fix-auth");
        // a malformed line is skipped, not fatal
        std::fs::OpenOptions::new()
            .append(true)
            .open(d.join(".conductor/chat.jsonl"))
            .map(|mut f| {
                use std::io::Write;
                let _ = writeln!(f, "{{ not json");
            })
            .unwrap();
        assert_eq!(load_messages(&d).len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }
}
