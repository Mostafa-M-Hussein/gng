use std::path::Path;

pub const DEFAULT_TRANSCRIPT_CAP: usize = 16 * 1024;

/// Extract user + assistant text from a Claude Code transcript JSONL, newest-last,
/// truncated to the last `max_bytes` on a char boundary.
pub fn parse_transcript(path: &Path, max_bytes: usize) -> String {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let role = v
            .get("message")
            .and_then(|m| m.get("role"))
            .and_then(|r| r.as_str());
        let Some(role) = role else {
            continue;
        };
        if role != "user" && role != "assistant" {
            continue;
        }
        let content = v.get("message").and_then(|m| m.get("content"));
        let text = match content {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Array(blocks)) => blocks
                .iter()
                .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        if !text.trim().is_empty() {
            parts.push(format!("{role}: {}", text.trim()));
        }
    }
    let joined = parts.join("\n\n");
    tail_on_char_boundary(&joined, max_bytes)
}

/// Return the last `max_bytes` of `s`, starting at the nearest char boundary >= the cut point.
fn tail_on_char_boundary(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

/// Distill the transcript into a why+decisions preface. Empty string on any provider error.
pub fn summarize_session(provider: &dyn crate::llm::TextProvider, transcript: &str) -> String {
    if transcript.trim().is_empty() {
        return String::new();
    }
    let system = "You distill an engineering session into WHY the change was made. \
Reply with 3-6 short bullet points covering: the decisions taken, their rationale, \
tradeoffs or alternatives rejected, and any gotchas. Do not recap the diff.";
    match provider.generate(system, transcript, 512) {
        Ok(s) => s.trim().to_string(),
        Err(_) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeProvider(Result<String, ()>);
    impl crate::llm::TextProvider for FakeProvider {
        fn generate(&self, _system: &str, _user: &str, _max: usize) -> anyhow::Result<String> {
            self.0
                .clone()
                .map_err(|_| anyhow::anyhow!("provider offline"))
        }
        fn model_id(&self) -> &str {
            "fake"
        }
    }

    fn write_transcript(dir: &Path, lines: &[&str]) -> std::path::PathBuf {
        let p = dir.join("transcript.jsonl");
        std::fs::write(&p, lines.join("\n")).unwrap();
        p
    }

    #[test]
    fn parse_keeps_user_and_assistant_text_only() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_transcript(
            dir.path(),
            &[
                r#"{"type":"user","message":{"role":"user","content":"add auth"}}"#,
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"chose JWT"}]}}"#,
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"Bash","input":{}}]}}"#,
                r#"{"type":"system","subtype":"x"}"#,
            ],
        );
        let text = parse_transcript(&p, DEFAULT_TRANSCRIPT_CAP);
        assert!(text.contains("add auth"));
        assert!(text.contains("chose JWT"));
        assert!(!text.contains("tool_use"));
        assert!(!text.contains("Bash"));
    }

    #[test]
    fn parse_caps_on_char_boundary() {
        let dir = tempfile::tempdir().unwrap();
        // multibyte content longer than the cap
        let big = "é".repeat(20_000);
        let line = format!(r#"{{"type":"user","message":{{"role":"user","content":"{big}"}}}}"#);
        let p = write_transcript(dir.path(), &[&line]);
        let text = parse_transcript(&p, 1024);
        assert!(text.len() <= 1024);
        // must be valid UTF-8 (no panic, no partial char) — reaching here is the assertion
        assert!(
            text.chars()
                .all(|c| c == 'é' || c.is_whitespace() || c.is_alphanumeric() || c == ':')
        );
    }

    #[test]
    fn tail_advances_past_mid_char_cut() {
        // "éé" = 4 bytes (2 per char). Cap 3 puts the raw cut at byte 1,
        // mid-way through the first 'é' — the loop must advance to byte 2.
        let s = "éé";
        assert_eq!(s.len(), 4);
        let out = tail_on_char_boundary(s, 3);
        assert_eq!(out, "é"); // advanced to the boundary at byte 2
        assert!(out.len() <= 3);
        // sanity: taking the whole string when cap >= len is unchanged
        assert_eq!(tail_on_char_boundary(s, 10), "éé");
    }

    #[test]
    fn parse_missing_file_is_empty() {
        assert_eq!(parse_transcript(Path::new("/no/such/file.jsonl"), 1024), "");
    }

    #[test]
    fn summarize_returns_empty_on_provider_error() {
        let out = summarize_session(&FakeProvider(Err(())), "some transcript");
        assert_eq!(out, "");
    }

    #[test]
    fn summarize_returns_provider_text_on_success() {
        let out = summarize_session(&FakeProvider(Ok("- decided X".into())), "t");
        assert_eq!(out, "- decided X");
    }
}
