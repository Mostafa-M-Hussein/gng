//! Curated mapping of prompt patterns → Ganglia MCP tools.
//!
//! Order matters: longer/more specific patterns must come before generic ones
//! so a query like "what does X call" doesn't match the broader "what calls X"
//! template first.
//!
//! Each pattern is matched against the ORIGINAL prompt (no lowercase
//! normalization upstream) so case-sensitive captures like `UserDto` or
//! `API_KEY` survive into the params. Trigger words use `(?i)` for
//! case-insensitive matching; the capture-group character classes are
//! tightened per template where case actually carries information.

use regex::Regex;
use std::sync::OnceLock;

pub struct Template {
    pub pattern: &'static Regex,
    pub tool: &'static str,
    /// If `Some(k)`, capture group 1 is wired into params as `{k: <captured>}`.
    pub param_key: Option<&'static str>,
    pub reason: &'static str,
}

macro_rules! template {
    ($static_re:ident, $pat:expr, $tool:expr, $key:expr, $reason:expr) => {{
        static $static_re: OnceLock<Regex> = OnceLock::new();
        let re = $static_re.get_or_init(|| Regex::new($pat).expect("template regex"));
        Template {
            pattern: re,
            tool: $tool,
            param_key: $key,
            reason: $reason,
        }
    }};
}

/// All templates, ordered most-specific → most-generic.
pub fn all() -> Vec<Template> {
    vec![
        // ─── Callers / callees (binding direction matters) ───────────────────
        // "what does X call" / "what does X invoke" — callees first so it doesn't
        // get shadowed by the broader "what calls X" template below.
        template!(
            R_CALLEES_DOES,
            r#"(?i)\bwhat does\s+([A-Za-z_][\w:.]*)\s+(?:call|invoke|use)\b"#,
            "code_callees",
            Some("name"),
            "you asked what a function calls"
        ),
        template!(
            R_CALLEES_X_CALLS,
            r#"(?i)\bwhat (?:do|does)\s+([A-Za-z_][\w:.]*)\s+call\b"#,
            "code_callees",
            Some("name"),
            "you asked what a function calls"
        ),
        // "who/what calls X", "callers of X", "find callers of X"
        template!(
            R_CALLERS_WHO,
            r#"(?i)\b(?:who|what)\s+calls?\s+([A-Za-z_][\w:.]*)"#,
            "code_callers",
            Some("name"),
            "you asked for callers"
        ),
        template!(
            R_CALLERS_FIND,
            r#"(?i)\b(?:find|show|list)\s+(?:the\s+)?callers?\s+(?:of\s+)?([A-Za-z_][\w:.]*)"#,
            "code_callers",
            Some("name"),
            "you asked for callers"
        ),
        template!(
            R_CALLERS_OF,
            r#"(?i)\bcallers?\s+of\s+([A-Za-z_][\w:.]*)"#,
            "code_callers",
            Some("name"),
            "you asked for callers"
        ),
        // ─── Impact analysis ─────────────────────────────────────────────────
        template!(
            R_IMPACT_BREAKS,
            r#"(?i)\bwhat (?:will\s+)?breaks?\s+(?:if\s+i\s+)?(?:change|edit|modify|touch|rename)\s+([A-Za-z_][\w:.]*)"#,
            "code_impact",
            Some("name"),
            "you asked for blast radius"
        ),
        template!(
            R_IMPACT_SAFE,
            r#"(?i)\bis it safe to\s+(?:change|edit|modify|delete|remove)\s+([A-Za-z_][\w:.]*)"#,
            "code_impact",
            Some("name"),
            "you asked if a change is safe"
        ),
        template!(
            R_IMPACT_BLAST,
            r#"(?i)\bblast radius\s+(?:of\s+)?([A-Za-z_][\w:.]*)"#,
            "code_impact",
            Some("name"),
            "you asked for blast radius"
        ),
        // ─── Route handlers (HTTP path detection) ────────────────────────────
        template!(
            R_ROUTE_TRACE,
            r#"(?i)\bhow does\s+(/[\w/:.-]+)\s+work\b"#,
            "code_route_trace",
            Some("route"),
            "you asked how a route works end-to-end"
        ),
        template!(
            R_ROUTE_HANDLES,
            r#"(?i)\b(?:who|what)\s+(?:handles?|serves?)\s+(/[\w/:.-]+)"#,
            "code_route",
            Some("route"),
            "you asked which handler serves a route"
        ),
        template!(
            R_ROUTE_FIND,
            r#"(?i)\b(?:find|show)\s+(?:the\s+)?handler\s+(?:for\s+)?(/[\w/:.-]+)"#,
            "code_route",
            Some("route"),
            "you asked which handler serves a route"
        ),
        // ─── Tests for a function ────────────────────────────────────────────
        template!(
            R_TESTS_FOR,
            r#"(?i)\b(?:find|show|list)\s+(?:the\s+)?tests?\s+for\s+([A-Za-z_][\w:.]*)"#,
            "code_test_for",
            Some("name"),
            "you asked for tests of a function"
        ),
        template!(
            R_TESTS_COVER,
            r#"(?i)\bwhat tests?\s+(?:cover|exercise|hit)\s+([A-Za-z_][\w:.]*)"#,
            "code_test_for",
            Some("name"),
            "you asked for tests of a function"
        ),
        // ─── Get / show a specific symbol ────────────────────────────────────
        template!(
            R_GET_SHOW,
            r#"(?i)\bshow (?:me )?(?:the )?([A-Za-z_][\w:.]*)\s+(?:function|class|method|struct|type)\b"#,
            "code_get",
            Some("name"),
            "you asked to see a specific symbol"
        ),
        template!(
            R_GET_GET,
            r#"(?i)\bget\s+(?:the\s+)?([A-Za-z_][\w:.]*)\s+(?:function|class|method|implementation)\b"#,
            "code_get",
            Some("name"),
            "you asked to see a specific symbol"
        ),
        // ─── Type usages — capture must start with uppercase, no (?i) on cap ─
        // The capture group has its own anchored character class so PascalCase
        // names like UserDto survive. Trigger words are still case-insensitive.
        template!(
            R_TYPE_USAGES,
            r#"(?i:\b(?:where|who)\s+uses\s+)([A-Z][a-zA-Z0-9_]+)\b"#,
            "code_type_usages",
            Some("name"),
            "you asked where a type is used"
        ),
        // ─── Schema / env / imports ──────────────────────────────────────────
        template!(
            R_SCHEMA,
            r#"(?i)\b(?:schema|columns?|fields?)\s+(?:of\s+|for\s+)?(?:the\s+)?([A-Za-z_][\w]*)\s+table\b"#,
            "code_schema",
            Some("table"),
            "you asked about a DB table schema"
        ),
        // Env var — capture must be SCREAMING_SNAKE. Trigger words case-insens.
        template!(
            R_ENV_VAR,
            r#"(?i:\b(?:where|how) is\s+)([A-Z][A-Z0-9_]+)(?i:\s+(?:defined|set|used|read))\b"#,
            "code_env",
            Some("name"),
            "you asked about an env var"
        ),
        // ─── Whole-project queries (no symbol) ───────────────────────────────
        template!(
            R_OVERVIEW,
            r#"(?i)\b(?:project|repo|codebase)\s+(?:overview|summary|structure)\b"#,
            "code_summary",
            None,
            "you asked for a project overview"
        ),
        template!(
            R_OVERVIEW_2,
            r#"(?i)\bwhat (?:is|does)\s+this\s+(?:project|repo|codebase)\b"#,
            "code_summary",
            None,
            "you asked for a project overview"
        ),
        template!(
            R_HOTSPOTS,
            r#"(?i)\b(?:hotspots?|most (?:called|used|important)\s+functions?)\b"#,
            "code_hotspots",
            None,
            "you asked for hotspots"
        ),
        template!(
            R_DEAD_CODE,
            r#"(?i)\b(?:find\s+|show\s+)?dead\s+code\b"#,
            "code_dead",
            None,
            "you asked for dead code"
        ),
        template!(
            R_CYCLES,
            r#"(?i)\b(?:circular|cycle|cyclic)\s+(?:dependencies|imports?|calls?)\b"#,
            "code_cycles",
            None,
            "you asked for call-graph cycles"
        ),
        template!(
            R_DUPLICATES,
            r#"(?i)\b(?:find\s+)?duplicate\s+(?:functions?|code|methods?)\b"#,
            "code_duplicates",
            None,
            "you asked for duplicate functions"
        ),
        template!(
            R_DIFF_CONTEXT,
            r#"(?i)\b(?:review|explain|what changed in)\s+(?:this\s+)?(?:diff|pr|change)\b"#,
            "code_diff_context",
            None,
            "you asked to review a diff"
        ),
        // ─── Last-resort generic search/grep ─────────────────────────────────
        template!(
            R_GREP_FIND,
            r#"(?i)\bfind\s+(?:all\s+)?(?:occurrences? of\s+|references? to\s+)?(['"][^'"]+['"]|[A-Za-z_][\w]*)\s+in\s+(?:the\s+)?(?:code|codebase|project)\b"#,
            "code_grep",
            Some("pattern"),
            "you asked to search for a pattern"
        ),
    ]
}
