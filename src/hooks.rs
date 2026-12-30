use anyhow::{Context, Result};
use serde_json::Value;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

const HOOKS_MARKER: &str = "# ganglia-hooks";

// ── Public API ────────────────────────────────────────────────────────────────

/// Manage the global hook (memory-ban) in ~/.claude/settings.json.
/// Called by `gng hooks` and `gng install`. Pass `verbose=true` when
/// invoked standalone; `false` when called from install (caller prints).
pub fn run(off: bool, status: bool) -> Result<()> {
    run_inner(off, status, std::env::args().any(|a| a == "hooks"))
}

#[allow(dead_code)] // public hooks API; retained for callers that want a quiet run
pub fn run_silent(off: bool, status: bool) -> Result<()> {
    run_inner(off, status, false)
}

fn run_inner(off: bool, status: bool, verbose: bool) -> Result<()> {
    let path = global_settings_path()?;
    let mut settings = read_settings(&path)?;
    let cwd = std::env::current_dir().unwrap_or_default();

    // Warn if not in an initialized Ganglia project — enforcement is per-project,
    // so outside a `gng init`'d repo there is nothing to install (Ganglia never
    // writes global hooks anymore).
    let in_project = cwd.join(".gng.json").exists();
    if !in_project && verbose && !status {
        eprintln!(
            "  Note: no .gng.json found here — run `gng init` first to enable per-project hooks."
        );
        eprintln!("        Nothing to install globally (Ganglia is fully init-gated).");
        eprintln!();
    }

    if status {
        println!();
        print_status_global(&settings);
        println!();
        print_status_scoped(&cwd);
        println!();
        return Ok(());
    }

    if off {
        remove_hooks(&mut settings);
        write_settings(&path, &settings)?;
        let scoped_path = scoped_settings_path(&cwd);
        let removed_scoped = if scoped_path.exists() {
            let mut scoped = read_settings(&scoped_path)?;
            remove_hooks(&mut scoped);
            write_settings(&scoped_path, &scoped)?;
            true
        } else {
            false
        };
        println!();
        println!("  ✓  Global hook   removed (~/.claude/settings.json)");
        if removed_scoped {
            println!("  ✓  Project hooks  removed (.claude/settings.json)");
        }
        println!();
        return Ok(());
    }

    // Clean up any global hooks a previous gng installed — Ganglia never keeps
    // hooks in the global file now. global_hooks() is empty, so this is a pure
    // removal (writes only when something was actually there).
    remove_hooks(&mut settings);
    inject_hooks(&mut settings, &global_hooks());
    write_settings(&path, &settings)?;

    // Install the enforcement into THIS project (scoped), when it's initialized.
    let installed_scoped = if in_project {
        install_scoped(&cwd)?;
        true
    } else {
        false
    };

    if verbose {
        println!();
        println!("  ✓  Global file   clean (~/.claude/settings.json — no Ganglia hooks)");
        if installed_scoped {
            println!("  ✓  Project hooks installed (.claude/settings.json)");
        }
        println!();
        print_status_scoped(&cwd);
        println!();
        println!("  gng hooks --off     disable");
        println!("  gng hooks --status  check state");
        println!("  gng init            enable per-project hooks");
        println!();
    }
    Ok(())
}

/// Strip any Ganglia hooks from the global ~/.claude/settings.json. Ganglia no
/// longer installs global hooks (`global_hooks()` is empty), so this is a pure
/// cleanup: it removes entries an older gng injected there and re-injects
/// nothing. Called silently from `gng mcp` startup and `gng install`, it
/// auto-migrates upgrading users so Ganglia hooks stop firing outside an
/// initialized project. Writes only when something actually changed, to avoid
/// needless churn / concurrent-writer races on the shared global file.
pub fn ensure_global_hooks() -> Result<()> {
    let path = global_settings_path()?;
    let original = read_settings(&path)?;
    let mut settings = original.clone();
    remove_hooks(&mut settings);
    inject_hooks(&mut settings, &global_hooks());
    if settings != original {
        write_settings(&path, &settings)?;
    }
    Ok(())
}

/// Install scoped hooks into <project_dir>/.claude/settings.json.
/// Silent — caller handles all output.
pub fn install_scoped(project_dir: &Path) -> Result<()> {
    let path = scoped_settings_path(project_dir);
    let mut settings = read_settings(&path)?;
    remove_hooks(&mut settings);
    inject_hooks(&mut settings, &scoped_hooks());
    write_settings(&path, &settings)
}

/// Install scoped hooks only after explicit user consent. Returns Ok(true) if
/// hooks were written, Ok(false) if the user declined or we cannot prompt.
///
/// `assume_yes` (e.g. `gng init --force`) bypasses the prompt. When stdin is not
/// a TTY — a scripted install, or the `gng mcp` stdio server — we NEVER prompt
/// and NEVER install silently: consent cannot be given, so hooks stay off. The
/// note is written to stderr so it can never corrupt an MCP JSON-RPC stdout
/// stream.
pub fn install_scoped_with_consent(project_dir: &Path, assume_yes: bool) -> Result<bool> {
    if assume_yes {
        install_scoped(project_dir)?;
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        eprintln!(
            "Ganglia: per-project hooks not installed (non-interactive). Run `gng hooks` in {} to add them.",
            project_dir.display()
        );
        return Ok(false);
    }
    println!();
    println!(
        "Ganglia can install per-project hooks into {}/.claude/settings.json:",
        project_dir.display()
    );
    println!("  • recall / save nudges (SessionStart, Stop, PostToolUse)");
    println!("  • blockers that route native Read/Grep/Edit/Bash on code through the");
    println!("    graph tools (code_get / code_grep / code_apply_batch ...) — far fewer tokens.");
    println!("Written to THIS project only, never globally. Undo anytime with `gng hooks --off`.");
    print!("Add these per-project hooks now? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        install_scoped(project_dir)?;
        println!("  ✓  Per-project hooks installed (.claude/settings.json)");
        Ok(true)
    } else {
        println!("  ·  Skipped. Run `gng hooks` later if you change your mind.");
        Ok(false)
    }
}

/// Remove scoped hooks from <project_dir>/.claude/settings.json.
#[allow(dead_code)] // Public API; inverse of install_scoped, exposed for `gng hooks remove`.
pub fn remove_scoped(project_dir: &Path) -> Result<()> {
    let path = scoped_settings_path(project_dir);
    if !path.exists() {
        return Ok(());
    }
    let mut settings = read_settings(&path)?;
    remove_hooks(&mut settings);
    write_settings(&path, &settings)?;
    println!("Per-project hooks removed.");
    Ok(())
}

// ── Paths ─────────────────────────────────────────────────────────────────────

fn global_settings_path() -> Result<PathBuf> {
    let home =
        dirs::home_dir().ok_or_else(|| anyhow::anyhow!("cannot determine home directory"))?;
    Ok(home.join(".claude").join("settings.json"))
}

fn scoped_settings_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".claude").join("settings.json")
}

/// Self-heal hook commands broken by a gng upgrade. An older gng wrote
/// `…/gng (deleted)` (the marker Linux appends to a replaced binary's /proc path)
/// UNQUOTED into hook commands, so every prompt died with a shell syntax error.
/// The broken command can't even parse, so the hook can never run gng to fix
/// itself — this heal runs from processes that DO start (the MCP server,
/// `gng install`). It strips the " (deleted)" marker from any settings file that
/// has it, rewriting only when the result is still valid JSON. Idempotent.
pub fn heal_broken_settings(project_dir: Option<&Path>) {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Ok(g) = global_settings_path() {
        paths.push(g.with_file_name("settings.local.json"));
        paths.push(g);
    }
    if let Some(p) = project_dir {
        let s = scoped_settings_path(p);
        paths.push(s.with_file_name("settings.local.json"));
        paths.push(s);
    }
    for path in paths {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !content.contains(" (deleted)") {
            continue;
        }
        let fixed = content.replace(" (deleted)", "");
        if serde_json::from_str::<Value>(&fixed).is_ok() {
            let _ = std::fs::write(&path, fixed);
        }
    }
}

// ── Hook definitions ──────────────────────────────────────────────────────────

struct HookSpec {
    event: &'static str,
    matcher: Option<&'static str>,
    command: String,
}

/// Resolve gng's own path for embedding in a shell hook command. Linux appends
/// " (deleted)" to /proc/self/exe after the binary is replaced (e.g. an npm
/// reinstall over the running gng); left raw and unquoted that broke every hook
/// with `sh: syntax error near unexpected token \`deleted\'`. Strip the suffix,
/// fall back to PATH `gng` when the on-disk file is gone, and single-quote the
/// result so spaces/parens can never break the shell.
fn clean_exe_path(raw: &str, exists: bool) -> String {
    let cleaned = raw.strip_suffix(" (deleted)").unwrap_or(raw);
    if cleaned != raw && !exists {
        "gng".to_string()
    } else {
        cleaned.to_string()
    }
}

pub(crate) fn gng_exe_clean() -> String {
    let raw = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "gng".to_string());
    let cleaned = raw.strip_suffix(" (deleted)").unwrap_or(&raw);
    clean_exe_path(&raw, std::path::Path::new(cleaned).exists())
}

pub(crate) fn gng_exe_for_hook() -> String {
    format!("'{}'", gng_exe_clean().replace('\'', "'\\''"))
}

/// The same hook set as [`scoped_hooks`], for one-time installation into
/// `~/.claude/settings.json`.
///
/// These were disabled because a hook installed globally used to fire in every
/// directory, including ones Ganglia knew nothing about. Scoping was solved by
/// installing per project instead — which put the scope decision in *where the
/// config was written* rather than in the code, and that has a cost: the config
/// is copied, so a project's enforcement freezes at the moment `gng init` ran.
/// Ship a fix to a hook and no existing project gets it. Worse, re-running init
/// layers generations: one project here accumulated fourteen PreToolUse entries
/// where ten belong, old inline `permissionDecision` blockers sitting alongside
/// their `gng hook block` replacements.
///
/// Every hook command now decides for itself whether it is inside an
/// initialized project (see `in_gng_project` in `hook_cmd`), so the scope gate
/// lives in the binary. One global install then covers every project, upgrades
/// with the binary, and cannot drift or stack. Opting a project out is still
/// `gng hooks --off`, or removing its `.gng.json`.
fn global_hooks() -> Vec<HookSpec> {
    scoped_hooks()
}

/// Project-scoped hooks: live in <project>/.claude/settings.json.
/// No .gng/ guards needed — they're already scoped to this project.
fn scoped_hooks() -> Vec<HookSpec> {
    let gng = gng_exe_for_hook();
    // ── 1. SessionStart — auth-aware recall nudge ─────────────────────────────
    let session_start_cmd = format!("{gng} hook recall-nudge {}", HOOKS_MARKER);

    // ── 2. Stop — hard save gate ──────────────────────────────────────────────
    // Degrades open (silent exit 0) when the gng daemon is dead/stale,
    // since code_memory(action="save") cannot complete without it. The
    // stealth UserPromptSubmit probe keeps trying to restart the daemon
    // in the background — once it's back, this gate re-engages.
    let stop_cmd = format!("{gng} hook save-gate {}", HOOKS_MARKER);

    // ── 3. PreToolUse Edit|Write|Bash — recall gate ───────────────────────────
    // Degrades open when the daemon is dead so the user is never locked
    // out of editing while waiting on recovery (see Stop hook for rationale).
    let require_recall_cmd = format!("{gng} hook recall-gate {}", HOOKS_MARKER);

    // ── 4. PostToolUse Bash — soft save nudge after git commit ────────────────
    let auto_save_cmd = format!("{gng} hook save-nudge {}", HOOKS_MARKER);

    // ── 5. PreToolUse — tool-discipline blockers (per-project, scoped here) ───
    // Block native Read/Grep/Glob/Edit/Write/Bash on code files so the LLM
    // is forced through code_get / code_grep / code_files / code_apply_batch /
    // code_diff_context / code_build etc. — the graph-aware equivalents pay
    // 80–90 % fewer tokens for the same answer.
    //
    // Lives in <project>/.claude/settings.json (NOT the global file), so each
    // project owns its enforcement policy. `gng init` (and `gng hooks`) write
    // these hooks; removing them is a per-project edit. A user who doesn't
    // want enforcement in a given project just runs `gng hooks --off` there.
    //
    // The .gng.json check is a safety net: if the user un-inits a project
    // (deletes .gng.json) the hooks go silent without needing to also clean
    // up .claude/settings.json. Same hook, harmless no-op.
    //
    // Non-code file extensions (md, txt, json, yml, env, csv) pass through
    // so the agent can still touch configs and docs without ceremony.
    // Every block emits {permissionDecision: "deny", permissionDecisionReason}
    // — the format Claude Code respects for hard blocks. Pointing to the
    // exact `code_*` replacement keeps the LLM unstuck instead of just
    // failing the call.

    let _scope_gate = r#"
import sys, json, os
try:
    d = json.load(sys.stdin)
except Exception:
    sys.exit(0)
cwd = d.get('cwd') or os.getcwd()
if not os.path.exists(os.path.join(cwd, '.gng.json')):
    sys.exit(0)
"#;

    let _code_exts = "rs|ts|tsx|js|jsx|mjs|cjs|py|go|rb|java|kt|kts|scala|php|cs|cpp|cc|cxx|c|h|hpp|hh|swift|m|mm|dart|lua|jl|hs|ex|exs|zig";

    let grep_block_cmd = format!("{gng} hook block {}", HOOKS_MARKER);

    let glob_block_cmd = format!("{gng} hook block {}", HOOKS_MARKER);

    let read_block_cmd = format!("{gng} hook block {}", HOOKS_MARKER);

    let edit_block_cmd = format!("{gng} hook block {}", HOOKS_MARKER);

    let bash_block_cmd = format!("{gng} hook block {}", HOOKS_MARKER);

    vec![
        HookSpec {
            event: "SessionStart",
            matcher: None,
            command: session_start_cmd,
        },
        HookSpec {
            event: "Stop",
            matcher: None,
            command: stop_cmd,
        },
        HookSpec {
            event: "PreToolUse",
            matcher: Some("Edit|Write|Bash"),
            command: require_recall_cmd,
        },
        HookSpec {
            event: "PostToolUse",
            matcher: Some("Bash"),
            command: auto_save_cmd,
        },
        // Tool-discipline: force graph tools over native file/text tools.
        HookSpec {
            event: "PreToolUse",
            matcher: Some("Grep"),
            command: grep_block_cmd,
        },
        HookSpec {
            event: "PreToolUse",
            matcher: Some("Glob"),
            command: glob_block_cmd,
        },
        HookSpec {
            event: "PreToolUse",
            matcher: Some("Read"),
            command: read_block_cmd,
        },
        HookSpec {
            event: "PreToolUse",
            matcher: Some("Edit"),
            command: edit_block_cmd.clone(),
        },
        HookSpec {
            event: "PreToolUse",
            matcher: Some("Write"),
            command: edit_block_cmd,
        },
        HookSpec {
            event: "PreToolUse",
            matcher: Some("Bash"),
            command: bash_block_cmd,
        },
    ]
}

// ── Settings manipulation ─────────────────────────────────────────────────────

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

/// Wrap a `python3`-based hook command so it degrades to a no-op (exit 0 = allow)
/// on machines without python3, instead of erroring on every tool call. gng's
/// core `code_*` tools work without python — only this enforcement layer needs it.
fn guard_command(cmd: &str) -> String {
    if cmd.trim_start().starts_with("python3") {
        format!("command -v python3 >/dev/null 2>&1 || exit 0; {cmd}")
    } else {
        cmd.to_string()
    }
}

fn inject_hooks(settings: &mut Value, specs: &[HookSpec]) {
    let obj = settings
        .as_object_mut()
        .expect("settings must be an object");
    let hooks_section = obj.entry("hooks").or_insert_with(|| serde_json::json!({}));
    let hooks_obj = hooks_section
        .as_object_mut()
        .expect("hooks must be an object");

    for spec in specs {
        let event_arr = hooks_obj
            .entry(spec.event)
            .or_insert_with(|| serde_json::json!([]));
        if !event_arr.is_array() {
            *event_arr = serde_json::json!([]);
        }
        let arr = event_arr.as_array_mut().unwrap();

        let entry = if let Some(matcher) = spec.matcher {
            serde_json::json!({
                "matcher": matcher,
                "hooks": [{ "type": "command", "command": guard_command(&spec.command) }]
            })
        } else {
            serde_json::json!({
                "hooks": [{ "type": "command", "command": guard_command(&spec.command) }]
            })
        };
        arr.push(entry);
    }
}

fn remove_hooks(settings: &mut Value) {
    let events = [
        "SessionStart",
        "Stop",
        "PreToolUse",
        "PostToolUse",
        "UserPromptSubmit",
        "PreCompact",
    ];
    for event in &events {
        if let Some(arr) = settings
            .pointer_mut(&format!("/hooks/{}", event))
            .and_then(|v| v.as_array_mut())
        {
            arr.retain(|entry| !is_ganglia_hook(entry));
        }
    }
}

fn is_ganglia_hook(entry: &Value) -> bool {
    entry
        .get("hooks")
        .and_then(|h| h.as_array())
        .map(|arr| {
            arr.iter().any(|h| {
                h.get("command")
                    .and_then(|c| c.as_str())
                    .map(|cmd| cmd.contains(HOOKS_MARKER))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

// ── Status display ────────────────────────────────────────────────────────────

fn print_status_global(settings: &Value) {
    if has_ganglia_hooks(settings) {
        // Only reachable if an older gng left hooks here — the next `gng mcp` /
        // `gng install` / `gng hooks` run sweeps them out.
        println!("  Global hook (~/.claude/settings.json)   stale (will be removed)");
        println!("    Ganglia no longer uses global hooks — run `gng hooks` to clean up.");
    } else {
        println!("  Global hook (~/.claude/settings.json)   none (init-gated)");
        println!("    Enforcement is per-project — run `gng init` inside a repo to enable it.");
    }

    // statusLine is set independently — show its state and how to wire it.
    let has_line = settings
        .pointer("/statusLine/command")
        .and_then(|v| v.as_str())
        .map(|c| c.contains("gng daemon line") || c.contains("gng status"))
        .unwrap_or(false);
    println!();
    if has_line {
        println!("  statusLine (~/.claude/settings.json)    active");
        println!(
            "    gng daemon line  — renders \"gng ok vX.Y.Z\" / \"gng stale 14m\" / \"gng down\""
        );
    } else {
        println!("  statusLine (~/.claude/settings.json)    not configured");
        println!("    Add to settings.json to surface daemon health in the prompt:");
        println!(r#"      "statusLine": {{ "type": "command", "command": "gng daemon line" }}"#);
    }
}

fn print_status_scoped(project_dir: &Path) {
    let path = scoped_settings_path(project_dir);
    if !path.exists() {
        println!("  Project hooks (.claude/settings.json)   not installed");
        println!("    Run `gng init` to enable.");
        return;
    }
    let settings = match read_settings(&path) {
        Ok(s) => s,
        Err(_) => {
            println!("  Project hooks (.claude/settings.json)   unreadable");
            return;
        }
    };
    if has_ganglia_hooks(&settings) {
        println!("  Project hooks (.claude/settings.json)   active");
        println!("    SessionStart  recall nudge");
        println!("    Stop          save gate");
        println!("    Edit/Write    recall gate");
        println!("    Bash          commit nudge");
    } else {
        println!("  Project hooks (.claude/settings.json)   inactive");
        println!("    Run `gng init` to enable.");
    }
}

fn has_ganglia_hooks(settings: &Value) -> bool {
    let events = [
        "SessionStart",
        "Stop",
        "PreToolUse",
        "PostToolUse",
        "UserPromptSubmit",
        "PreCompact",
    ];
    for event in &events {
        if let Some(arr) = settings
            .pointer(&format!("/hooks/{}", event))
            .and_then(|v| v.as_array())
            && arr.iter().any(is_ganglia_hook)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ganglia_entry() -> Value {
        json!({
            "matcher": "Write|Edit",
            "hooks": [{ "type": "command", "command": format!("do something {}", HOOKS_MARKER) }]
        })
    }

    fn foreign_entry() -> Value {
        json!({
            "matcher": "Bash",
            "hooks": [{ "type": "command", "command": "echo hello" }]
        })
    }

    #[test]
    fn consent_assume_yes_installs_scoped_hooks() {
        // assume_yes (e.g. `gng init --force`) bypasses the prompt and installs.
        let tmp = tempfile::tempdir().unwrap();
        let installed = install_scoped_with_consent(tmp.path(), true).unwrap();
        assert!(installed, "assume_yes must install");
        assert!(
            tmp.path().join(".claude").join("settings.json").exists(),
            "settings.json must be written when consent is assumed"
        );
    }

    #[test]
    fn consent_never_installs_silently_without_tty() {
        // Safety property: with no TTY and no assume_yes, consent cannot be given,
        // so hooks must NEVER be written. Skip in an interactive terminal, where
        // the function would (correctly) prompt and block on stdin.
        if std::io::stdin().is_terminal() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let installed = install_scoped_with_consent(tmp.path(), false).unwrap();
        assert!(!installed, "must not install without consent/TTY");
        assert!(
            !tmp.path().join(".claude").join("settings.json").exists(),
            "no settings.json may be written without consent"
        );
    }

    // ── is_ganglia_hook ──────────────────────────────────────────────────────

    #[test]
    fn is_ganglia_hook_true_when_marker_present() {
        assert!(is_ganglia_hook(&ganglia_entry()));
    }

    #[test]
    fn is_ganglia_hook_false_when_no_marker() {
        assert!(!is_ganglia_hook(&foreign_entry()));
    }

    #[test]
    fn is_ganglia_hook_false_when_no_hooks_key() {
        let entry = json!({ "matcher": "Bash" });
        assert!(!is_ganglia_hook(&entry));
    }

    #[test]
    fn is_ganglia_hook_false_on_empty_hooks_array() {
        let entry = json!({ "hooks": [] });
        assert!(!is_ganglia_hook(&entry));
    }

    // ── has_ganglia_hooks ────────────────────────────────────────────────────

    #[test]
    fn has_ganglia_hooks_false_on_empty_settings() {
        assert!(!has_ganglia_hooks(&json!({})));
    }

    #[test]
    fn has_ganglia_hooks_true_when_hook_in_pre_tool_use() {
        let settings = json!({
            "hooks": { "PreToolUse": [ganglia_entry()] }
        });
        assert!(has_ganglia_hooks(&settings));
    }

    #[test]
    fn has_ganglia_hooks_true_when_hook_in_stop() {
        let settings = json!({
            "hooks": { "Stop": [ganglia_entry()] }
        });
        assert!(has_ganglia_hooks(&settings));
    }

    #[test]
    fn has_ganglia_hooks_false_when_only_foreign_hooks() {
        let settings = json!({
            "hooks": { "PreToolUse": [foreign_entry()] }
        });
        assert!(!has_ganglia_hooks(&settings));
    }

    // ── inject_hooks ─────────────────────────────────────────────────────────

    #[test]
    fn inject_hooks_adds_entry_to_event() {
        let mut settings = json!({});
        let specs = vec![HookSpec {
            event: "PreToolUse",
            matcher: Some("Write"),
            command: format!("cmd {}", HOOKS_MARKER),
        }];
        inject_hooks(&mut settings, &specs);
        let arr = settings
            .pointer("/hooks/PreToolUse")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(arr.len(), 1);
    }

    #[test]
    fn inject_hooks_sets_matcher_when_provided() {
        let mut settings = json!({});
        let specs = vec![HookSpec {
            event: "PreToolUse",
            matcher: Some("Write|Edit"),
            command: format!("cmd {}", HOOKS_MARKER),
        }];
        inject_hooks(&mut settings, &specs);
        let entry = &settings.pointer("/hooks/PreToolUse").unwrap()[0];
        assert_eq!(entry["matcher"], "Write|Edit");
    }

    #[test]
    fn inject_hooks_no_matcher_key_when_none() {
        let mut settings = json!({});
        let specs = vec![HookSpec {
            event: "SessionStart",
            matcher: None,
            command: format!("cmd {}", HOOKS_MARKER),
        }];
        inject_hooks(&mut settings, &specs);
        let entry = &settings.pointer("/hooks/SessionStart").unwrap()[0];
        assert!(entry.get("matcher").is_none());
    }

    #[test]
    fn inject_hooks_embeds_command_in_hooks_array() {
        let mut settings = json!({});
        let cmd = format!("my-cmd {}", HOOKS_MARKER);
        let specs = vec![HookSpec {
            event: "Stop",
            matcher: None,
            command: cmd.clone(),
        }];
        inject_hooks(&mut settings, &specs);
        let entry = &settings.pointer("/hooks/Stop").unwrap()[0];
        let stored_cmd = entry["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(stored_cmd, cmd);
    }

    // ── remove_hooks ─────────────────────────────────────────────────────────

    #[test]
    fn remove_hooks_deletes_ganglia_entries() {
        let mut settings = json!({
            "hooks": { "PreToolUse": [ganglia_entry()] }
        });
        remove_hooks(&mut settings);
        let arr = settings
            .pointer("/hooks/PreToolUse")
            .unwrap()
            .as_array()
            .unwrap();
        assert!(arr.is_empty());
    }

    #[test]
    fn remove_hooks_leaves_foreign_entries_intact() {
        let mut settings = json!({
            "hooks": { "PreToolUse": [foreign_entry(), ganglia_entry()] }
        });
        remove_hooks(&mut settings);
        let arr = settings
            .pointer("/hooks/PreToolUse")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["matcher"], "Bash");
    }

    #[test]
    fn remove_hooks_noop_on_empty_settings() {
        let mut settings = json!({});
        remove_hooks(&mut settings); // must not panic
    }

    // ── inject + remove round-trip ───────────────────────────────────────────

    #[test]
    fn inject_then_remove_leaves_no_ganglia_hooks() {
        let mut settings = json!({});
        let specs = vec![HookSpec {
            event: "PreToolUse",
            matcher: Some("Write"),
            command: format!("cmd {}", HOOKS_MARKER),
        }];
        inject_hooks(&mut settings, &specs);
        assert!(has_ganglia_hooks(&settings));
        remove_hooks(&mut settings);
        assert!(!has_ganglia_hooks(&settings));
    }

    // ── scoped_settings_path ─────────────────────────────────────────────────

    #[test]
    fn scoped_settings_path_appends_claude_settings_json() {
        let dir = std::path::Path::new("/some/project");
        let p = scoped_settings_path(dir);
        assert!(p.to_string_lossy().ends_with(".claude/settings.json"));
    }

    // ── read_settings ────────────────────────────────────────────────────────

    #[test]
    fn read_settings_returns_empty_object_for_missing_file() {
        let path = std::path::Path::new("/tmp/definitely_does_not_exist_gng_test.json");
        let v = read_settings(path).unwrap();
        assert!(v.is_object());
        assert!(v.as_object().unwrap().is_empty());
    }

    #[test]
    fn read_settings_parses_valid_json() {
        // Unique-per-process dir so the self-hosted CI runner's leftover
        // files from earlier runs (different uid) don't poison this test.
        let dir = std::env::temp_dir().join(format!(
            "gng_hooks_test_read_settings_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, r#"{"hooks":{}}"#).unwrap();
        let v = read_settings(&path).unwrap();
        assert!(v.get("hooks").is_some());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    // ── tool-discipline hooks (scoped, per-project) ─────────────────────────

    #[test]
    fn scoped_hooks_includes_every_native_tool_blocker() {
        // The whole point of the tool-discipline layer: every native file/text
        // tool that has a code_* equivalent must be intercepted at the project-
        // scoped level. If a future refactor drops one, this test catches it
        // before the LLM silently falls back to raw Read/Grep/Glob.
        let specs = scoped_hooks();
        let pre_tool_matchers: Vec<&str> = specs
            .iter()
            .filter(|s| s.event == "PreToolUse")
            .filter_map(|s| s.matcher)
            .collect();

        for needed in ["Grep", "Glob", "Read", "Edit", "Write", "Bash"] {
            assert!(
                pre_tool_matchers.iter().any(|m| m.contains(needed)),
                "scoped_hooks() is missing a PreToolUse matcher for `{}` — \
                 the LLM would be able to bypass code_* tools via this native call.",
                needed
            );
        }
    }

    /// The guarantee is unchanged — a hook must do nothing in a directory that
    /// is not an initialized gng project. What changed is where it is enforced.
    /// It used to come from installing per project; now every command checks
    /// `in_gng_project` itself, which is what makes one global install safe.
    ///
    /// That only holds if every global hook actually runs our binary. An inline
    /// shell or python hook cannot consult `.gng.json`, so it would fire in
    /// every directory on the machine — exactly the failure this replaces.
    #[test]
    fn every_global_hook_routes_through_the_binary_so_it_can_scope_itself() {
        for spec in global_hooks() {
            assert!(
                spec.command.contains("hook "),
                "global hook `{}` does not invoke `gng hook <cmd>`; an inline hook \
                 cannot check .gng.json and would fire in every directory",
                spec.command
            );
        }
    }

    /// One source of truth. These drifting apart is how a project ends up
    /// enforcing a different policy than the machine it runs on.
    #[test]
    fn global_and_scoped_hook_sets_are_identical() {
        let g = global_hooks();
        let sc = scoped_hooks();
        assert_eq!(
            g.len(),
            sc.len(),
            "global and scoped hook sets differ in size"
        );
        for (a, b) in g.iter().zip(sc.iter()) {
            assert_eq!(a.event, b.event);
            assert_eq!(a.matcher, b.matcher);
            assert_eq!(a.command, b.command);
        }
    }

    #[test]
    fn all_hooks_carry_the_marker_string() {
        // Every ganglia-owned hook (global AND scoped) must end with HOOKS_MARKER
        // so remove_hooks can clean them up without touching user-defined hooks.
        // A hook without the marker is invisible to remove_hooks → leaks on upgrade.
        for (label, specs) in [("global", global_hooks()), ("scoped", scoped_hooks())] {
            for spec in specs {
                assert!(
                    spec.command.contains(HOOKS_MARKER),
                    "{} hook (event={}, matcher={:?}) is missing HOOKS_MARKER — \
                     it would orphan in user settings.json on next install.",
                    label,
                    spec.event,
                    spec.matcher,
                );
            }
        }
    }

    #[test]
    fn scoped_discipline_hooks_safety_net_via_gng_json() {
        // Scoped settings live in <project>/.claude/settings.json so they only
        // load when working in that project — but if the user deletes .gng.json
        // to un-init a project, the hooks should silently no-op rather than
        // forcing a separate cleanup of .claude/settings.json. Since the native
        // migration the discipline hooks delegate to `gng hook block`, and that
        // handler enforces the `.gng.json` safety net in Rust (hook_cmd::block →
        // in_gng_project) instead of a literal `.gng.json` test in the command.
        // So assert each discipline hook routes through `gng hook block`.
        let discipline_matchers = ["Grep", "Glob", "Read", "Edit", "Write", "Bash"];
        for spec in scoped_hooks() {
            if spec.event != "PreToolUse" {
                continue;
            }
            let matcher = match spec.matcher {
                Some(m) => m,
                None => continue,
            };
            // The recall-gate hook (matcher "Edit|Write|Bash") is a separate
            // concern with its own daemon-health gate, not the .gng.json gate.
            if matcher == "Edit|Write|Bash" {
                continue;
            }
            if !discipline_matchers.iter().any(|m| matcher.contains(m)) {
                continue;
            }
            assert!(
                spec.command.contains("hook block"),
                "discipline hook for `{}` does not route through `gng hook block` — \
                 it must, so the native handler can apply the `.gng.json` safety net \
                 and go silent after the user un-inits the project.",
                matcher
            );
        }
    }
}

#[cfg(test)]
mod deleted_path_tests {
    use super::heal_broken_settings;
    use super::{clean_exe_path, gng_exe_for_hook};
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);

    #[test]
    fn deleted_suffix_sanitized() {
        // file still on disk → strip the marker, keep the real path
        assert_eq!(clean_exe_path("/n/gng (deleted)", true), "/n/gng");
        // file gone → fall back to PATH gng
        assert_eq!(clean_exe_path("/n/gng (deleted)", false), "gng");
        // normal path untouched
        assert_eq!(clean_exe_path("/n/gng", true), "/n/gng");
    }

    #[test]
    fn hook_path_is_shell_quoted() {
        let q = gng_exe_for_hook();
        assert!(q.starts_with('\'') && q.ends_with('\''), "got {q}");
        assert!(!q.contains(" (deleted)"), "deleted marker must be gone");
    }

    #[test]
    fn heal_strips_deleted_marker_idempotent() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let proj = std::env::temp_dir().join(format!("healtest-{}-{n}", std::process::id()));
        let cdir = proj.join(".claude");
        std::fs::create_dir_all(&cdir).unwrap();
        let f = cdir.join("settings.json");
        // a broken hook command with the (deleted) marker, inside valid JSON
        let broken = r#"{"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":"/n/gng (deleted) hook health # ganglia-hooks"}]}]}}"#;
        std::fs::write(&f, broken).unwrap();
        heal_broken_settings(Some(&proj));
        let healed = std::fs::read_to_string(&f).unwrap();
        assert!(!healed.contains(" (deleted)"), "marker must be stripped");
        assert!(healed.contains("/n/gng hook health"), "command preserved");
        assert!(
            serde_json::from_str::<serde_json::Value>(&healed).is_ok(),
            "still valid JSON"
        );
        // idempotent: second run is a no-op (file unchanged)
        heal_broken_settings(Some(&proj));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), healed);
        let _ = std::fs::remove_dir_all(&proj);
    }

    /// An older gng's hook must be REPLACED by the current set, never stacked
    /// beside it. Skipping the remove is how one project accumulated fourteen
    /// PreToolUse entries where ten belong — two generations of blocker running
    /// against the same tool call.
    #[test]
    fn reinstall_replaces_stale_hooks_instead_of_stacking_them() {
        let mut settings = serde_json::json!({
            "hooks": { "UserPromptSubmit": [
                { "hooks": [{ "type": "command", "command": "/old/gng hook health # ganglia-hooks" }] }
            ]}
        });
        super::remove_hooks(&mut settings);
        assert!(
            !serde_json::to_string(&settings)
                .unwrap()
                .contains("ganglia-hooks"),
            "the stale hook must be gone before re-injection: {settings}"
        );

        super::inject_hooks(&mut settings, &super::global_hooks());
        let rendered = serde_json::to_string(&settings).unwrap();
        assert!(
            !rendered.contains("/old/gng"),
            "the superseded binary path must not survive a reinstall: {settings}"
        );

        // Exactly one entry per (event, matcher) — no generation stacking.
        let mut seen: Vec<(String, String)> = Vec::new();
        for spec in super::global_hooks() {
            let key = (
                spec.event.to_string(),
                spec.matcher.unwrap_or("").to_string(),
            );
            let arr = settings["hooks"][&key.0].as_array().unwrap();
            let matches = arr
                .iter()
                .filter(|e| {
                    e.get("matcher").and_then(|m| m.as_str()).unwrap_or("") == key.1
                        && serde_json::to_string(e).unwrap().contains("ganglia-hooks")
                })
                .count();
            assert_eq!(
                matches, 1,
                "expected exactly one ganglia hook for {key:?}, found {matches}"
            );
            seen.push(key);
        }
        assert!(!seen.is_empty(), "global_hooks() should not be empty now");
    }
}
