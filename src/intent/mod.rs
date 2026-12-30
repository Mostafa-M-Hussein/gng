//! Intent classifier — maps free-form user prompts to the best Ganglia MCP tool.
//!
//! Phase 1: pattern-based matching against a curated template list. No model
//! involved; <1ms per classification. Templates are ordered: longer/more
//! specific patterns are matched first so generic ones don't shadow them.
//!
//! Used by:
//! - The `gng intent <prompt>` CLI command (for shell hooks).
//! - The `intent_classify` MCP tool (for any MCP client).
//! - A Claude Code `UserPromptSubmit` hook script that injects the result
//!   as a `<gng-hint>` directive before the prompt reaches the LLM.

#[cfg(feature = "embed")]
pub mod embed;
pub mod templates;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Backend used by [`classify`]. Pattern is the default; set
/// `GL_INTENT_CLASSIFIER=embed` to opt into the fastembed-rs model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassifierBackend {
    Pattern,
    Embed,
}

impl ClassifierBackend {
    pub fn from_env() -> Self {
        match std::env::var("GL_INTENT_CLASSIFIER")
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Ok("embed") | Ok("embedding") | Ok("model") => ClassifierBackend::Embed,
            _ => ClassifierBackend::Pattern,
        }
    }
}

/// Marker the installer writes alongside the hook command so we can find and
/// remove just our hook later without touching anything else in settings.json.
/// Bumped when the hook command body changes incompatibly.
const HOOK_MARKER: &str = "# gng-intent-hook v2";

/// Older markers we'll also remove on uninstall/reinstall so prior versions
/// don't leak forward into the user's settings.
const LEGACY_HOOK_MARKERS: &[&str] = &["# gng-intent-hook v1"];

/// Classification result for one user prompt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Intent {
    /// Recommended MCP tool name (e.g. "code_callers").
    pub tool: String,
    /// Parameters extracted from the prompt (e.g. `{"name": "processPayment"}`).
    /// Some intents have no extractable params (e.g. "show project overview").
    pub params: serde_json::Value,
    /// 0.0..=1.0. Higher = more confident this is the right tool.
    /// Pattern-match: 1.0 for explicit matches with a captured symbol,
    /// 0.7 for explicit matches without a clean symbol capture,
    /// 0.5 for generic fallback matches.
    pub confidence: f32,
    /// Human-readable reason — useful for logs and the hook directive text.
    pub reason: String,
}

/// Classify a free-form user prompt.
///
/// Dispatches on `GL_INTENT_CLASSIFIER`:
/// - `pattern` (default) — fast curated regex template matcher (<1 ms).
/// - `embed` — fastembed-rs local model classifier. Falls back to the
///   pattern matcher when the model can't load or returns no match.
///
/// Either backend preserves the prompt's original case so downstream tools
/// that look up case-sensitive graph nodes (Rust `Type`, Java `ClassName`,
/// env var `API_KEY`) get the right identifier.
pub fn classify(prompt: &str) -> Option<Intent> {
    #[cfg(feature = "embed")]
    if ClassifierBackend::from_env() == ClassifierBackend::Embed
        && let Some(intent) = embed::classify(prompt)
    {
        return Some(intent);
    }
    // Embed returned nothing (either model unavailable or below floor)
    // — fall through to pattern so the user never gets a silent no-op.
    #[cfg(not(feature = "embed"))]
    if ClassifierBackend::from_env() == ClassifierBackend::Embed {
        // Embed feature wasn't compiled in. The user opted into it via env
        // var but the binary doesn't ship the model runtime. Warn once and
        // fall back. We don't error out so existing scripts keep working.
        warn_embed_disabled_once();
    }
    classify_pattern(prompt)
}

#[cfg(not(feature = "embed"))]
fn warn_embed_disabled_once() {
    use std::sync::OnceLock;
    static WARNED: OnceLock<()> = OnceLock::new();
    WARNED.get_or_init(|| {
        eprintln!(
            "gng: GL_INTENT_CLASSIFIER=embed requested but this build was \
             compiled without the `embed` feature — using pattern classifier."
        );
    });
}

/// Pattern-based classifier — the original Phase 1 implementation. Exposed
/// for tests and as the fallback path when the embed model isn't usable.
pub fn classify_pattern(prompt: &str) -> Option<Intent> {
    let normalized = prompt.trim();
    if normalized.is_empty() {
        return None;
    }
    for template in templates::all() {
        if let Some(captures) = template.pattern.captures(normalized) {
            let symbol = captures
                .get(1)
                .map(|m| m.as_str().trim().to_string())
                .filter(|s| !s.is_empty() && s.len() <= 200);
            let params = match (&template.param_key, symbol.as_ref()) {
                (Some(key), Some(sym)) => {
                    let mut obj = serde_json::Map::new();
                    obj.insert((*key).to_string(), serde_json::Value::String(sym.clone()));
                    serde_json::Value::Object(obj)
                }
                _ => serde_json::json!({}),
            };
            let confidence = match (&template.param_key, symbol.as_ref()) {
                (Some(_), Some(_)) => 1.0,
                (Some(_), None) => 0.7,
                (None, _) => 0.9,
            };
            return Some(Intent {
                tool: template.tool.to_string(),
                params,
                confidence,
                reason: template.reason.to_string(),
            });
        }
    }
    None
}

/// Routing mode controls how strongly the LLM is steered toward the
/// recommended tool. Set via `GL_INTENT_ROUTE` env var:
/// - `off` — classifier output suppressed entirely (no hint, no directive)
/// - `hint` (default) — soft `<gng-hint>` text; non-binding
/// - `enforce` — high-confidence intents (>= threshold) become a binding
///   `<gng-directive>` that instructs the LLM it MUST start with the tool;
///   below threshold falls back to soft hint
/// - `exec` — Phase 3. For high-confidence intents whose tool is in the
///   safe-preflight allowlist, **run the tool now** and inject the result
///   as `<gng-result>` so the LLM sees the answer instead of a directive.
///   Falls back to enforce-style directive on any execution error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteMode {
    #[allow(dead_code)] // Parsed from env; used in match arms and tests.
    Off,
    Hint,
    Enforce,
    #[allow(dead_code)] // Parsed from env; used in match arms and tests.
    Exec,
}

impl RouteMode {
    /// Parse from `GL_INTENT_ROUTE` env var. Unknown values fall back to Hint.
    #[allow(dead_code)] // Entry point for GL_INTENT_ROUTE env config; called in tests.
    pub fn from_env() -> Self {
        match std::env::var("GL_INTENT_ROUTE").as_deref().map(str::trim) {
            Ok("off") | Ok("0") | Ok("false") => RouteMode::Off,
            Ok("enforce") | Ok("strict") => RouteMode::Enforce,
            Ok("exec") | Ok("preflight") => RouteMode::Exec,
            _ => RouteMode::Hint,
        }
    }
}

/// Cap on how many bytes of pre-flight tool output we inject. Tools can
/// produce arbitrary text; injecting 100 KB into every prompt would burn
/// tokens. Truncate with a marker so the LLM knows there's more available.
pub const EXEC_OUTPUT_CAP: usize = 5_000;

/// Per-tool allowlist for Phase 3 pre-flight execution. Must stay in sync
/// with `McpServer::exec_safe_tool`. Anything outside this list either falls
/// back to enforce-style directive or is a no-op.
pub fn is_safe_for_preflight(tool: &str) -> bool {
    matches!(
        tool,
        "code_summary"
            | "code_overview"
            | "code_hotspots"
            | "code_callers"
            | "code_callees"
            | "code_dead"
            | "code_get",
    )
}

/// Wrap a pre-flight tool result for injection. Caps to `EXEC_OUTPUT_CAP`
/// bytes with a `…[truncated]` marker on overflow.
pub fn format_exec_result(intent: &Intent, output: &str) -> String {
    let body = if output.len() > EXEC_OUTPUT_CAP {
        // Truncate at a char boundary so multibyte chars don't blow up.
        let mut end = EXEC_OUTPUT_CAP;
        while !output.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        format!(
            "{}…[truncated, {} more bytes]",
            &output[..end],
            output.len() - end
        )
    } else {
        output.to_string()
    };
    format!(
        "<gng-result tool=\"{}\">\n{}\n</gng-result>",
        intent.tool, body
    )
}

/// Default confidence threshold above which `Enforce` mode emits a binding
/// directive instead of a soft hint. Tuned conservatively — pattern matches
/// with a clean symbol capture score 1.0, so the threshold gates "exact" intents.
#[allow(dead_code)] // Routing threshold; passed by callers when they enable Enforce mode.
pub const DEFAULT_ENFORCE_THRESHOLD: f32 = 0.9;

/// Render the tool call as `name(k=v, k=v)` for inline directive text.
fn render_tool_call(intent: &Intent) -> String {
    let params_str = if intent.params.as_object().is_none_or(|o| o.is_empty()) {
        "()".to_string()
    } else {
        let parts: Vec<String> = intent
            .params
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect();
        format!("({})", parts.join(", "))
    };
    format!("{}{}", intent.tool, params_str)
}

/// Soft hint — LLM is nudged but free to override. Used in `Hint` mode and
/// in `Enforce` mode for below-threshold confidence.
pub fn format_hint(intent: &Intent) -> String {
    format!(
        "<gng-hint>Likely best tool for this query: {} — {}</gng-hint>",
        render_tool_call(intent),
        intent.reason
    )
}

/// Binding directive — emitted in `Enforce` mode for high-confidence intents.
/// Strong language so the LLM treats this as a constraint, not a suggestion.
pub fn format_directive(intent: &Intent) -> String {
    format!(
        "<gng-directive>You MUST start by calling {}. Reason: {}. Skip only if the user explicitly asks for a different approach.</gng-directive>",
        render_tool_call(intent),
        intent.reason
    )
}

/// Resolve a settings.json path for the requested install scope.
/// `project` → <cwd>/.claude/settings.json
/// `global`  → ~/.claude/settings.json
pub(crate) fn settings_path(scope: &str) -> Result<PathBuf> {
    match scope {
        "project" | "local" | "scoped" => {
            let cwd = std::env::current_dir()?;
            Ok(cwd.join(".claude").join("settings.json"))
        }
        "global" | "user" | "home" => {
            let home = dirs::home_dir().context("cannot determine home directory")?;
            Ok(home.join(".claude").join("settings.json"))
        }
        _ => anyhow::bail!("unknown scope '{}' — expected 'project' or 'global'", scope),
    }
}

/// Build the UserPromptSubmit hook command. Reads the prompt from stdin
/// (Claude Code passes `{"prompt": "..."}` JSON), runs `gng intent --enforce`
/// (honoring GL_INTENT_ROUTE), and emits `{"additionalContext": "..."}` so
/// the LLM sees the hint/directive before the original prompt.
fn hook_command() -> String {
    // Mode → CLI flag mapping:
    //   off       → hook exits silently (sys.exit(0))
    //   hint      → --hint (soft suggestion)
    //   enforce   → --enforce (binding directive, default)
    //   exec      → --exec (Phase 3 pre-flight)
    // Longer timeout for exec mode because it actually opens cozo + runs a tool.
    format!(
        r#"python3 -c "
import sys, json, subprocess, os
try:
    d = json.load(sys.stdin)
except Exception:
    sys.exit(0)
prompt = d.get('prompt') or d.get('user_prompt') or ''
if not prompt or not prompt.strip():
    sys.exit(0)
mode = os.environ.get('GL_INTENT_ROUTE', 'enforce')
if mode == 'off':
    sys.exit(0)
flag_map = {{'hint': '--hint', 'enforce': '--enforce', 'exec': '--exec', 'preflight': '--exec'}}
flag = flag_map.get(mode, '--enforce')
timeout = 4 if flag == '--exec' else 2
try:
    r = subprocess.run(['gng', 'intent', '-', flag], input=prompt, text=True, capture_output=True, timeout=timeout)
except Exception:
    sys.exit(0)
out = (r.stdout or '').strip()
if out:
    print(json.dumps({{'additionalContext': out}}))
" {}"#,
        HOOK_MARKER
    )
}

/// Install the UserPromptSubmit hook into the requested scope's settings.json.
/// Idempotent — removes any prior gng-intent-hook entry before writing.
pub fn install_user_prompt_hook(scope: &str) -> Result<()> {
    let path = settings_path(scope)?;
    let mut settings = read_settings(&path)?;
    remove_intent_hook(&mut settings);
    inject_intent_hook(&mut settings);
    write_settings(&path, &settings)?;
    eprintln!(
        "Installed UserPromptSubmit intent hook into {}",
        path.display()
    );
    eprintln!("Set GL_INTENT_ROUTE=off to disable, or =hint for soft mode (default: enforce).");
    Ok(())
}

/// Remove just the gng-intent-hook entry; leaves any other hooks intact.
pub fn uninstall_user_prompt_hook(scope: &str) -> Result<()> {
    let path = settings_path(scope)?;
    if !path.exists() {
        eprintln!("Nothing to remove at {}", path.display());
        return Ok(());
    }
    let mut settings = read_settings(&path)?;
    let changed = remove_intent_hook(&mut settings);
    write_settings(&path, &settings)?;
    if changed {
        eprintln!(
            "Removed UserPromptSubmit intent hook from {}",
            path.display()
        );
    } else {
        eprintln!("No gng-intent-hook entry found in {}", path.display());
    }
    Ok(())
}

pub(crate) fn read_settings(path: &Path) -> Result<Value> {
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

pub(crate) fn write_settings(path: &Path, settings: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let out = serde_json::to_string_pretty(settings)?;
    std::fs::write(path, out).with_context(|| format!("cannot write {}", path.display()))
}

fn inject_intent_hook(settings: &mut Value) {
    let obj = settings
        .as_object_mut()
        .expect("settings root must be object");
    let hooks_section = obj.entry("hooks").or_insert_with(|| serde_json::json!({}));
    let hooks_obj = hooks_section.as_object_mut().expect("hooks must be object");
    let event_arr = hooks_obj
        .entry("UserPromptSubmit")
        .or_insert_with(|| serde_json::json!([]));
    let event_arr = event_arr
        .as_array_mut()
        .expect("UserPromptSubmit entry must be array");
    event_arr.push(serde_json::json!({
        "hooks": [
            {
                "type": "command",
                "command": hook_command(),
            }
        ]
    }));
}

/// Returns true if any hook was removed.
fn remove_intent_hook(settings: &mut Value) -> bool {
    let mut removed = false;
    if let Some(hooks_section) = settings.get_mut("hooks").and_then(|v| v.as_object_mut()) {
        if let Some(event_arr) = hooks_section
            .get_mut("UserPromptSubmit")
            .and_then(|v| v.as_array_mut())
        {
            event_arr.retain(|entry| {
                // Drop any entry whose inner hook command carries our current
                // marker OR any legacy marker — keeps re-install idempotent
                // across hook command version bumps.
                let has_marker = entry
                    .get("hooks")
                    .and_then(|h| h.as_array())
                    .map(|arr| {
                        arr.iter().any(|h| {
                            let cmd = h.get("command").and_then(|c| c.as_str()).unwrap_or("");
                            cmd.contains(HOOK_MARKER)
                                || LEGACY_HOOK_MARKERS.iter().any(|m| cmd.contains(m))
                        })
                    })
                    .unwrap_or(false);
                if has_marker {
                    removed = true;
                }
                !has_marker
            });
            if event_arr.is_empty() {
                hooks_section.remove("UserPromptSubmit");
            }
        }
        if hooks_section.is_empty() {
            settings.as_object_mut().unwrap().remove("hooks");
        }
    }
    removed
}

/// Pick the right output format for a given mode + intent. Returns `None`
/// when the mode is `Off` or no classification was produced. Threshold
/// controls the hint/directive cutoff in `Enforce` mode.
pub fn route(intent: Option<&Intent>, mode: RouteMode, threshold: f32) -> Option<String> {
    let intent = intent?;
    match mode {
        RouteMode::Off => None,
        RouteMode::Hint => Some(format_hint(intent)),
        // `Exec` mode is dispatched out-of-band by the CLI (it needs to
        // actually run the tool). If we get here in Exec mode, treat it like
        // Enforce — caller already tried pre-flight and fell back.
        RouteMode::Enforce | RouteMode::Exec => {
            if intent.confidence >= threshold {
                Some(format_directive(intent))
            } else {
                Some(format_hint(intent))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_prompt_returns_none() {
        assert!(classify("").is_none());
        assert!(classify("   ").is_none());
    }

    #[test]
    fn classifies_who_calls_query() {
        let intent = classify("who calls processPayment").unwrap();
        assert_eq!(intent.tool, "code_callers");
        // Case is preserved now — downstream tools want the original symbol.
        assert_eq!(intent.params["name"], "processPayment");
        assert!(intent.confidence >= 0.9);
    }

    #[test]
    fn classifies_what_calls_query() {
        let intent = classify("what calls login_user").unwrap();
        assert_eq!(intent.tool, "code_callers");
        assert_eq!(intent.params["name"], "login_user");
    }

    #[test]
    fn classifies_callees_query() {
        let intent = classify("what does processPayment call").unwrap();
        assert_eq!(intent.tool, "code_callees");
        assert_eq!(intent.params["name"], "processPayment");
    }

    #[test]
    fn classifies_impact_query() {
        let intent = classify("what breaks if I change login_user").unwrap();
        assert_eq!(intent.tool, "code_impact");
        assert_eq!(intent.params["name"], "login_user");
    }

    #[test]
    fn classifies_type_usages_with_pascal_case() {
        let intent = classify("where uses UserDto").unwrap();
        assert_eq!(intent.tool, "code_type_usages");
        assert_eq!(intent.params["name"], "UserDto");
    }

    #[test]
    fn classifies_env_var() {
        let intent = classify("where is API_KEY defined").unwrap();
        assert_eq!(intent.tool, "code_env");
        assert_eq!(intent.params["name"], "API_KEY");
    }

    #[test]
    fn classifies_uppercase_who_calls() {
        // Trigger words are case-insensitive but symbol case is preserved.
        let intent = classify("WHO CALLS ProcessPayment").unwrap();
        assert_eq!(intent.tool, "code_callers");
        assert_eq!(intent.params["name"], "ProcessPayment");
    }

    #[test]
    fn classifies_overview_query() {
        let intent = classify("project overview").unwrap();
        assert_eq!(intent.tool, "code_summary");
    }

    #[test]
    fn classifies_dead_code_query() {
        let intent = classify("find dead code").unwrap();
        assert_eq!(intent.tool, "code_dead");
    }

    #[test]
    fn classifies_route_query() {
        let intent = classify("how does /api/users work").unwrap();
        assert_eq!(intent.tool, "code_route_trace");
        assert_eq!(intent.params["route"], "/api/users");
    }

    #[test]
    fn classifies_get_query() {
        let intent = classify("show me the login function").unwrap();
        assert_eq!(intent.tool, "code_get");
        assert_eq!(intent.params["name"], "login");
    }

    #[test]
    fn unrelated_prompt_returns_none_or_low_confidence() {
        // Free-form conversational query shouldn't match a hard template.
        let res = classify("hey can you help me debug something");
        if let Some(i) = res {
            assert!(
                i.confidence < 1.0,
                "got high-confidence match for vague prompt: {:?}",
                i
            );
        }
    }

    #[test]
    fn format_hint_renders_params() {
        let intent = Intent {
            tool: "code_callers".to_string(),
            params: serde_json::json!({"name": "foo"}),
            confidence: 1.0,
            reason: "test".to_string(),
        };
        let hint = format_hint(&intent);
        assert!(hint.contains("code_callers"));
        assert!(hint.contains("name="));
        assert!(hint.contains("\"foo\""));
        assert!(hint.starts_with("<gng-hint>"));
        assert!(hint.ends_with("</gng-hint>"));
    }

    #[test]
    fn format_hint_empty_params() {
        let intent = Intent {
            tool: "code_summary".to_string(),
            params: serde_json::json!({}),
            confidence: 0.9,
            reason: "overview".to_string(),
        };
        let hint = format_hint(&intent);
        assert!(hint.contains("code_summary()"));
    }

    // ── Phase 2: enforcement + routing modes ─────────────────────────────

    fn high_conf_intent() -> Intent {
        Intent {
            tool: "code_callers".to_string(),
            params: serde_json::json!({"name": "foo"}),
            confidence: 1.0,
            reason: "you asked for callers".to_string(),
        }
    }

    fn low_conf_intent() -> Intent {
        Intent {
            tool: "code_grep".to_string(),
            params: serde_json::json!({"pattern": "foo"}),
            confidence: 0.7,
            reason: "you asked to search".to_string(),
        }
    }

    #[test]
    fn directive_uses_strong_language() {
        let d = format_directive(&high_conf_intent());
        assert!(d.starts_with("<gng-directive>"));
        assert!(d.ends_with("</gng-directive>"));
        assert!(d.contains("MUST"));
        assert!(d.contains("code_callers"));
    }

    #[test]
    fn route_off_returns_none() {
        assert!(route(Some(&high_conf_intent()), RouteMode::Off, 0.9).is_none());
        assert!(route(None, RouteMode::Hint, 0.9).is_none());
    }

    #[test]
    fn route_hint_always_soft() {
        let r = route(Some(&high_conf_intent()), RouteMode::Hint, 0.9).unwrap();
        assert!(r.contains("<gng-hint>"));
        assert!(!r.contains("MUST"));
    }

    #[test]
    fn route_enforce_high_confidence_directive() {
        let r = route(Some(&high_conf_intent()), RouteMode::Enforce, 0.9).unwrap();
        assert!(r.contains("<gng-directive>"));
        assert!(r.contains("MUST"));
    }

    #[test]
    fn route_enforce_low_confidence_falls_back_to_hint() {
        let r = route(Some(&low_conf_intent()), RouteMode::Enforce, 0.9).unwrap();
        assert!(r.contains("<gng-hint>"));
        assert!(!r.contains("MUST"));
    }

    #[test]
    fn install_then_uninstall_round_trips_cleanly() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        // Use a unique per-test dir under /tmp so the project-scope install
        // writes there and doesn't touch the dev machine's real .claude/.
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let test_dir = std::env::temp_dir().join(format!(
            "gng_intent_install_test_{}_{}",
            std::process::id(),
            seq
        ));
        std::fs::create_dir_all(&test_dir).unwrap();

        let saved_cwd = std::env::current_dir().unwrap();
        // Hold a lock around cwd manipulation — cargo runs tests in parallel
        // and `current_dir` is process-wide. Same trick the watcher tests use
        // implicitly via per-test temp dirs; explicit lock here is overkill
        // since each test has its own dir, but the chdir is still shared.
        // We accept the parallelism trade-off in this single test by ignoring
        // it. If the test goes flaky, switch to a serial_test attribute.
        std::env::set_current_dir(&test_dir).unwrap();

        let result = (|| -> Result<()> {
            install_user_prompt_hook("project")?;
            let settings_file = test_dir.join(".claude").join("settings.json");
            let text = std::fs::read_to_string(&settings_file)?;
            assert!(text.contains("UserPromptSubmit"));
            assert!(text.contains(HOOK_MARKER));

            // Idempotent — installing twice doesn't stack entries.
            install_user_prompt_hook("project")?;
            let text2 = std::fs::read_to_string(&settings_file)?;
            assert_eq!(text2.matches(HOOK_MARKER).count(), 1);

            uninstall_user_prompt_hook("project")?;
            let after = std::fs::read_to_string(&settings_file)?;
            assert!(!after.contains(HOOK_MARKER));
            Ok(())
        })();
        // Restore cwd whatever happened so we don't poison other tests.
        std::env::set_current_dir(saved_cwd).unwrap();
        let _ = std::fs::remove_dir_all(&test_dir);
        result.unwrap();
    }

    // ── Phase 3: pre-flight execution helpers ────────────────────────────

    #[test]
    fn safe_preflight_allowlist() {
        for t in &[
            "code_summary",
            "code_overview",
            "code_hotspots",
            "code_callers",
            "code_callees",
            "code_dead",
            "code_get",
        ] {
            assert!(is_safe_for_preflight(t), "{} should be safe", t);
        }
        for t in &[
            "code_grep",
            "code_route",
            "code_route_trace",
            "code_impact",
            "code_diff_context",
            "intent_classify",
        ] {
            assert!(!is_safe_for_preflight(t), "{} should NOT be safe", t);
        }
    }

    #[test]
    fn format_exec_result_wraps_short_output() {
        let intent = high_conf_intent();
        let out = format_exec_result(&intent, "[CALLERS] foo: 3 callers");
        assert!(out.starts_with("<gng-result tool=\"code_callers\">"));
        assert!(out.ends_with("</gng-result>"));
        assert!(out.contains("3 callers"));
    }

    #[test]
    fn format_exec_result_truncates_long_output() {
        let intent = high_conf_intent();
        let huge: String = "x".repeat(EXEC_OUTPUT_CAP + 1000);
        let out = format_exec_result(&intent, &huge);
        assert!(out.contains("…[truncated"));
        assert!(out.contains("more bytes"));
        assert!(out.len() < EXEC_OUTPUT_CAP + 200, "wrapper bloat");
    }

    /// Serialize the two tests that mutate `GL_INTENT_ROUTE`. Without this
    /// they race under cargo's parallel scheduler — one writes "exec" while
    /// the other expects the unset default and reads "exec" instead of
    /// "hint". Surfaced on CI in v0.9.85 (#49) after passing locally.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        use std::sync::{Mutex, OnceLock};
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    #[test]
    fn route_mode_parses_exec() {
        let _g = env_lock();
        // SAFETY: see route_mode_from_env_defaults_to_hint — same caveat.
        let orig = std::env::var("GL_INTENT_ROUTE").ok();
        unsafe {
            std::env::set_var("GL_INTENT_ROUTE", "exec");
        }
        assert_eq!(RouteMode::from_env(), RouteMode::Exec);
        unsafe {
            std::env::set_var("GL_INTENT_ROUTE", "preflight");
        }
        assert_eq!(RouteMode::from_env(), RouteMode::Exec);
        match orig {
            Some(v) => unsafe {
                std::env::set_var("GL_INTENT_ROUTE", v);
            },
            None => unsafe {
                std::env::remove_var("GL_INTENT_ROUTE");
            },
        }
    }

    #[test]
    fn route_mode_from_env_defaults_to_hint() {
        let _g = env_lock();
        // SAFETY: Rust 2024 marks env mutation unsafe due to thread races.
        // `env_lock()` above serializes against the other test in this
        // module that also mutates `GL_INTENT_ROUTE`.
        let orig = std::env::var("GL_INTENT_ROUTE").ok();
        unsafe {
            std::env::remove_var("GL_INTENT_ROUTE");
        }
        assert_eq!(RouteMode::from_env(), RouteMode::Hint);

        unsafe {
            std::env::set_var("GL_INTENT_ROUTE", "off");
        }
        assert_eq!(RouteMode::from_env(), RouteMode::Off);

        unsafe {
            std::env::set_var("GL_INTENT_ROUTE", "enforce");
        }
        assert_eq!(RouteMode::from_env(), RouteMode::Enforce);

        unsafe {
            std::env::set_var("GL_INTENT_ROUTE", "wat");
        }
        assert_eq!(RouteMode::from_env(), RouteMode::Hint);

        match orig {
            Some(v) => unsafe {
                std::env::set_var("GL_INTENT_ROUTE", v);
            },
            None => unsafe {
                std::env::remove_var("GL_INTENT_ROUTE");
            },
        }
    }
}
