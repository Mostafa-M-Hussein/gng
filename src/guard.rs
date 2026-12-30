use anyhow::{Context, Result};
use serde_json::Value;
use std::path::Path;

const GANGLIA_MARKER: &str = "# ganglia-guard";

pub fn run(off: bool, status: bool, project_root: &Path) -> Result<()> {
    let settings_path = project_root.join(".claude").join("settings.json");

    if status {
        let settings = read_settings(&settings_path)?;
        print_status(&settings);
        return Ok(());
    }

    let mut settings = read_settings(&settings_path)?;

    if off {
        remove_hooks(&mut settings);
        write_settings(&settings_path, &settings)?;
        println!("Guardian disabled. Built-in tools restored.");
        return Ok(());
    }

    // Enable: strip any prior version first (idempotent), then inject fresh.
    remove_hooks(&mut settings);
    let hooks = ganglia_hooks();
    inject_hooks(&mut settings, hooks);
    write_settings(&settings_path, &settings)?;

    println!("Guardian enabled.");
    println!("  Grep        → blocked → use code_grep");
    println!("  Glob        → blocked → use code_files");
    println!("  Read        → blocked (code files) → use code_get");
    println!("  Edit        → blocked (code files) → use code_apply_batch");
    println!("  Write       → blocked (code files) → use code_apply_batch");
    println!("  Bash        → guarded:");
    println!("    grep/rg/ag     → code_grep");
    println!("    find/ls        → code_files");
    println!("    cat <codefile> → code_get");
    println!("    git diff       → code_diff_context");
    println!("    git log        → code_changelog");
    println!("    cargo build    → code_build");
    println!("    cargo test     → code_test");
    println!("    cargo clippy   → code_lint");
    println!("Run `gng guard --off` to disable.");
    Ok(())
}

fn read_settings(path: &Path) -> Result<Value> {
    if !path.exists() {
        return Ok(serde_json::json!({}));
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(&text).with_context(|| format!("invalid JSON in {}", path.display()))
}

fn write_settings(path: &Path, settings: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let out = serde_json::to_string_pretty(settings)?;
    std::fs::write(path, out).with_context(|| format!("cannot write {}", path.display()))
}

fn ganglia_hooks() -> Vec<Value> {
    let grep_cmd = format!(
        "echo '{{\"decision\":\"block\",\"reason\":\"Ganglia is active — use code_grep(pattern=\\\"...\\\") instead of Grep. Structured graph lookup, no token waste.\"}}' {}",
        GANGLIA_MARKER
    );

    let glob_cmd = format!(
        "echo '{{\"decision\":\"block\",\"reason\":\"Ganglia is active — use code_files(pattern=\\\"...\\\") instead of Glob. Ganglia has the full file index in-graph.\"}}' {}",
        GANGLIA_MARKER
    );

    // Reads stdin, extracts file_path, blocks only code file extensions.
    let read_cmd = format!(
        r##"f=$(python3 -c "import sys,json; print(json.load(sys.stdin).get('file_path',''))" 2>/dev/null || echo ''); ext="${{f##*.}}"; case "$ext" in rs|ts|js|tsx|jsx|py|go|php|rb|java|kt|cs|cpp|c|h|swift) echo '{{"decision":"block","reason":"Ganglia is active — use code_get(name=...) instead of Read for code files. code_get fetches by symbol name, far fewer tokens."}}';; *) echo '{{"decision":"allow"}}';; esac {}"##,
        GANGLIA_MARKER
    );

    // Bash hook: intercepts shell commands that bypass the tool-level hooks above.
    // Blocks grep/rg/find/ls/cat-on-code-files and redirects cargo/git commands to Ganglia tools.
    let bash_cmd = format!(
        r#"python3 -c "
import sys, json, re

try:
    cmd = json.load(sys.stdin).get('command', '').strip()
except Exception:
    cmd = ''

# Normalise: strip leading cd <dir> && / cd <dir> ; so compound commands are caught.
cmd = re.sub(r'^cd\s+\S+\s*(?:&&|;)\s*', '', cmd).strip()

checks = [
    (r'^(?:grep|rg|ag|ack)\b',                              'code_grep(pattern=\"...\")'),
    (r'^find\b.*(?:-name|-path|-iname)',                    'code_files(pattern=\"...\")'),
    (r'^ls\b.*\.(rs|ts|tsx|js|jsx|py|go|rb|java|kt|php|cs|cpp|c|h|swift)\b', 'code_files(pattern=\"...\")'),
    (r'^cat\s+\S+\.(rs|ts|tsx|js|jsx|py|go|rb|java|kt|php|cs|cpp|c|h|swift)\b', 'code_get(name=\"...\")'),
    (r'^git\s+diff\b',                                      'code_diff_context()'),
    (r'^git\s+log\b',                                       'code_changelog(\"...\")'),
    (r'^cargo\s+(?:build|check)\b',                         'code_build()'),
    (r'^cargo\s+test\b',                                    'code_test()'),
    (r'^cargo\s+clippy\b',                                  'code_lint()'),
]
for pattern, suggestion in checks:
    if re.search(pattern, cmd):
        print(json.dumps({{'decision': 'block', 'reason': f'Ganglia is active — use {{suggestion}} instead. Stays in graph context, no subprocess overhead.'}}))
        sys.exit(0)
print(json.dumps({{'decision': 'allow'}}))
" {}"#,
        GANGLIA_MARKER
    );

    // Edit/Write hook: redirect code file edits to code_apply_batch for atomicity.
    let edit_cmd = format!(
        r##"f=$(python3 -c "import sys,json; print(json.load(sys.stdin).get('file_path',''))" 2>/dev/null || echo ''); ext="${{f##*.}}"; case "$ext" in rs|ts|js|tsx|jsx|py|go|php|rb|java|kt|cs|cpp|c|h|swift) echo '{{"decision":"block","reason":"Ganglia is active — use code_apply_batch instead of Edit for code files. Pass all edits as an array with file+old+new per edit. Validates before writing, atomic across all files."}}';; *) echo '{{"decision":"allow"}}';; esac {}"##,
        GANGLIA_MARKER
    );

    vec![
        serde_json::json!({
            "matcher": "Grep",
            "hooks": [{ "type": "command", "command": grep_cmd }]
        }),
        serde_json::json!({
            "matcher": "Glob",
            "hooks": [{ "type": "command", "command": glob_cmd }]
        }),
        serde_json::json!({
            "matcher": "Read",
            "hooks": [{ "type": "command", "command": read_cmd }]
        }),
        serde_json::json!({
            "matcher": "Edit",
            "hooks": [{ "type": "command", "command": edit_cmd.clone() }]
        }),
        serde_json::json!({
            "matcher": "Write",
            "hooks": [{ "type": "command", "command": edit_cmd }]
        }),
        serde_json::json!({
            "matcher": "Bash",
            "hooks": [{ "type": "command", "command": bash_cmd }]
        }),
    ]
}

fn inject_hooks(settings: &mut Value, hooks: Vec<Value>) {
    let obj = settings
        .as_object_mut()
        .expect("settings must be an object");
    let hooks_section = obj.entry("hooks").or_insert_with(|| serde_json::json!({}));
    let pre = hooks_section
        .as_object_mut()
        .expect("hooks must be an object")
        .entry("PreToolUse")
        .or_insert_with(|| serde_json::json!([]));

    if !pre.is_array() {
        *pre = serde_json::json!([]);
    }
    let arr = pre.as_array_mut().unwrap();
    for hook in hooks {
        arr.push(hook);
    }
}

fn remove_hooks(settings: &mut Value) {
    let Some(pre) = settings
        .pointer_mut("/hooks/PreToolUse")
        .and_then(|v| v.as_array_mut())
    else {
        return;
    };
    pre.retain(|hook| !is_ganglia_hook(hook));
}

fn is_ganglia_hook(hook: &Value) -> bool {
    hook.get("hooks")
        .and_then(|h| h.as_array())
        .map(|arr| {
            arr.iter().any(|h| {
                h.get("command")
                    .and_then(|c| c.as_str())
                    .map(|cmd| cmd.contains(GANGLIA_MARKER))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

fn print_status(settings: &Value) {
    let ganglia: Vec<&Value> = settings
        .pointer("/hooks/PreToolUse")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter(|h| is_ganglia_hook(h)).collect())
        .unwrap_or_default();

    if ganglia.is_empty() {
        println!("Guardian: inactive");
        println!("  Run `gng guard` to enable.");
        return;
    }

    println!("Guardian: active");
    for hook in &ganglia {
        let matcher = hook.get("matcher").and_then(|m| m.as_str()).unwrap_or("?");
        match matcher {
            "Grep" => println!("  Grep        → blocked → use code_grep"),
            "Glob" => println!("  Glob        → blocked → use code_files"),
            "Read" => println!("  Read        → blocked (code files only) → use code_get"),
            "Edit" => println!("  Edit        → blocked (code files only) → use code_apply_batch"),
            "Write" => println!("  Write       → blocked (code files only) → use code_apply_batch"),
            "Bash" => println!(
                "  Bash        → guarded (grep/rg/find/ls/cat/git diff/git log/cargo build/test/clippy)"
            ),
            other => println!("  {}  → blocked (ganglia-managed)", other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_guard_hook(cmd: &str) -> serde_json::Value {
        serde_json::json!({
            "matcher": "Grep",
            "hooks": [{ "type": "command", "command": cmd }]
        })
    }

    // ── is_ganglia_hook ───────────────────────────────────────────────────────

    #[test]
    fn is_ganglia_hook_true_when_marker_present() {
        let hook = make_guard_hook(&format!("echo blocked {}", GANGLIA_MARKER));
        assert!(is_ganglia_hook(&hook));
    }

    #[test]
    fn is_ganglia_hook_false_when_no_marker() {
        let hook = make_guard_hook("echo hello");
        assert!(!is_ganglia_hook(&hook));
    }

    #[test]
    fn is_ganglia_hook_false_for_empty_hooks_array() {
        let hook = serde_json::json!({"matcher": "Grep", "hooks": []});
        assert!(!is_ganglia_hook(&hook));
    }

    #[test]
    fn is_ganglia_hook_false_for_missing_hooks_key() {
        let hook = serde_json::json!({"matcher": "Grep"});
        assert!(!is_ganglia_hook(&hook));
    }

    // ── ganglia_hooks ─────────────────────────────────────────────────────────

    #[test]
    fn ganglia_hooks_returns_six_hooks() {
        let hooks = ganglia_hooks();
        assert_eq!(hooks.len(), 6);
    }

    #[test]
    fn ganglia_hooks_all_contain_marker() {
        for hook in ganglia_hooks() {
            assert!(is_ganglia_hook(&hook), "hook missing marker: {:?}", hook);
        }
    }

    #[test]
    fn ganglia_hooks_covers_expected_matchers() {
        let hooks = ganglia_hooks();
        let matchers: Vec<&str> = hooks
            .iter()
            .filter_map(|h| h.get("matcher").and_then(|m| m.as_str()))
            .collect();
        for expected in ["Grep", "Glob", "Read", "Edit", "Write", "Bash"] {
            assert!(
                matchers.contains(&expected),
                "missing matcher: {}",
                expected
            );
        }
    }

    // ── inject_hooks + remove_hooks ───────────────────────────────────────────

    #[test]
    fn inject_hooks_adds_to_pre_tool_use() {
        let mut settings = serde_json::json!({});
        inject_hooks(&mut settings, ganglia_hooks());
        let arr = settings
            .pointer("/hooks/PreToolUse")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(arr.len(), 6);
    }

    #[test]
    fn inject_hooks_is_additive() {
        let mut settings = serde_json::json!({});
        inject_hooks(&mut settings, ganglia_hooks());
        inject_hooks(&mut settings, ganglia_hooks());
        let arr = settings
            .pointer("/hooks/PreToolUse")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(arr.len(), 12);
    }

    #[test]
    fn remove_hooks_clears_ganglia_hooks() {
        let mut settings = serde_json::json!({});
        inject_hooks(&mut settings, ganglia_hooks());
        remove_hooks(&mut settings);
        let arr = settings
            .pointer("/hooks/PreToolUse")
            .unwrap()
            .as_array()
            .unwrap();
        assert!(arr.is_empty());
    }

    #[test]
    fn remove_hooks_preserves_non_ganglia_hooks() {
        let mut settings = serde_json::json!({});
        inject_hooks(&mut settings, ganglia_hooks());
        // Add an unrelated hook directly.
        settings.pointer_mut("/hooks/PreToolUse").unwrap()
            .as_array_mut().unwrap()
            .push(serde_json::json!({"matcher": "Other", "hooks": [{"type": "command", "command": "echo hi"}]}));
        remove_hooks(&mut settings);
        let arr = settings
            .pointer("/hooks/PreToolUse")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["matcher"], "Other");
    }

    #[test]
    fn remove_hooks_noop_when_no_hooks_section() {
        let mut settings = serde_json::json!({});
        remove_hooks(&mut settings); // must not panic
    }
}
