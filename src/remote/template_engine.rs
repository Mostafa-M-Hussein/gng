//! Deterministic interpreter for project-viewport Phase 2 template specs.
//!
//! A "template" is a pure-data architecture pattern (Microservices, Hexagonal,
//! MVC, …) expressed as JSON. The dashboard ships the spec down the WSS as a
//! `template_analyze` frame; this module evaluates it against the live graph
//! and returns `{roles, violations, plans}` — the on-wire shape of the
//! `template_analysis` response frame.
//!
//! ## Why a separate module?
//!
//! Phase 2 makes the agent an "agent control surface". The single most
//! important property of templates is that **they never run code**. Specs are
//! data; the interpreter is the only thing that gets to read them, and the
//! interpreter lives here, in checked-in Rust. Adding a new clause type
//! requires changing this file — templates cannot smuggle new behaviour past
//! the existing evaluator.
//!
//! ## What it does
//!
//! 1. Loads nodes + edges via [`McpServer::store_arc`] (read-only).
//! 2. Evaluates each role's `match` clauses against every node in priority
//!    order (first role with a matching clause wins).
//! 3. Counts expected `edges` between roles → flags `missing_edge` violations
//!    when the `min` floor is not met.
//! 4. Walks `rules.violation` clauses against the live edge list → flags
//!    per-edge violations.
//! 5. Evaluates each `plan.when` predicate → emits the plan as a card with
//!    `steps` passed through unchanged so the executor can run them later.
//!
//! Pure function: same `(spec, live graph)` always returns the same analysis.
//! No template-supplied code paths. See `PROJECT_VIEWPORT_PHASE2_DESIGN.md`
//! § "Template spec — JSON shape" for the contract this implements.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::mcp::McpServer;

/// Soft cap on how many violations we attach to one analysis. Templates with
/// noisy rules on monorepos can otherwise blow past the 1 MB single-frame
/// budget the WSS shares with `graph_response`. Mirrors that ceiling — chop
/// at this many per kind so the dashboard always renders something useful.
const MAX_VIOLATIONS_PER_KIND: usize = 250;

// ── On-wire spec shape ───────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct TemplateSpec {
    /// Echoed back by the dashboard for diagnostics; the engine doesn't act
    /// on it, but it stays in the parsed struct so callers (test fixtures,
    /// debug logs) can read it.
    #[serde(default)]
    #[allow(dead_code)]
    pub slug: String,
    /// Same rationale as `slug`.
    #[serde(default)]
    #[allow(dead_code)]
    pub version: String,
    #[serde(default)]
    pub roles: Vec<RoleDef>,
    #[serde(default)]
    pub edges: Vec<EdgeExpectation>,
    #[serde(default)]
    pub rules: Vec<RuleDef>,
    #[serde(default)]
    pub plans: Vec<PlanDef>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RoleDef {
    pub id: String,
    /// Display label — kept around so future log lines / error messages can
    /// surface the human-readable name; not currently consulted by the
    /// engine.
    #[serde(default)]
    #[allow(dead_code)]
    pub label: String,
    #[serde(default)]
    pub r#match: MatchClause,
}

/// All match predicates are AND-ed together. An empty clause matches nothing —
/// it must specify at least `kind` or one of the path / role predicates to be
/// useful, otherwise it would absorb the whole graph and break role priority.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MatchClause {
    #[serde(default)]
    pub kind: Option<String>,
    /// Match if the node's `file` field starts with any of these prefixes.
    /// Slashes are normalised so the same spec works on Windows + POSIX.
    #[serde(default)]
    pub path_starts_with: Vec<String>,
    /// Regex (RE2-flavour via the `regex` crate) tested against the node's
    /// `file` field. Invalid regexes are reported as evaluator errors so a
    /// malformed spec fails fast instead of silently matching everything.
    #[serde(default)]
    pub path_matches: Option<String>,
    /// The node must be IMPORTED-BY at least one node already assigned to
    /// the named role. Evaluated *after* the first role-assignment pass so
    /// the role being referenced must come earlier in the `roles` list.
    #[serde(default)]
    pub imported_by_role: Option<String>,
    /// The node must NOT be IMPORTED-BY any node assigned to the named role.
    /// Useful for "data store" patterns that should be hidden behind a layer.
    #[serde(default)]
    pub not_imported_by_role: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EdgeExpectation {
    pub from: String,
    pub to: String,
    #[serde(default = "default_edge_kind")]
    pub kind: String,
    #[serde(default = "default_min")]
    pub min: u32,
}

fn default_edge_kind() -> String {
    "CALLS".to_string()
}
fn default_min() -> u32 {
    1
}

#[derive(Debug, Clone, Deserialize)]
pub struct RuleDef {
    pub id: String,
    #[serde(default = "default_severity")]
    pub severity: String,
    pub violation: ViolationClause,
    #[serde(default)]
    pub message: String,
}

fn default_severity() -> String {
    "medium".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct ViolationClause {
    /// Currently the only violation shape — an edge that should NOT exist
    /// between two roles. New shapes require a code change here.
    pub edge: EdgeFilter,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EdgeFilter {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlanDef {
    pub id: String,
    #[serde(default)]
    pub title: String,
    /// Tiny predicate language — see [`evaluate_when`]. Empty string ⇒ always
    /// emit the plan card so users can run it ad-hoc.
    #[serde(default)]
    pub when: String,
    /// Passed straight through to the dashboard so the user can read the steps
    /// before running them. Execution lives in a separate module
    /// (`plan_runner` / `task_runner`) and is gated by the action allowlist.
    #[serde(default)]
    pub steps: Vec<Value>,
}

// ── Analysis output shape ────────────────────────────────────────────────

/// JSON-serialised straight into the `template_analysis` frame. Field names
/// here are the on-wire contract the dashboard reads — do not rename.
#[derive(Debug, Clone, Serialize)]
pub struct Analysis {
    /// `node_id → role_id`. The dashboard renders this as a CSS `data-role`
    /// attribute on Cytoscape nodes for the overlay paint.
    pub roles: HashMap<String, String>,
    pub violations: Vec<Violation>,
    pub plans: Vec<PlanCard>,
    /// Sticky errors from match-clause evaluation (e.g. bad regex). Surfaced
    /// in the side panel so users can debug their specs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    /// Total node count we evaluated against — lets the dashboard show
    /// "12 of 480 nodes labelled" without recomputing.
    pub node_count: usize,
    pub edge_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Violation {
    /// Stable identifier so the dashboard can de-dupe between re-runs.
    pub rule_id: String,
    pub severity: String,
    /// `"missing_edge"` (a required edge with too few instances) or
    /// `"forbidden_edge"` (an edge that should not exist).
    pub kind: String,
    pub from_role: String,
    pub to_role: String,
    pub edge_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_node: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanCard {
    pub id: String,
    pub title: String,
    /// The original `when` clause, echoed back so the UI can show why this
    /// plan card showed up. Empty when the plan is always-on.
    pub when: String,
    pub steps: Vec<Value>,
}

// ── Public entrypoint ────────────────────────────────────────────────────

/// Read the live graph from `mcp` and evaluate `spec` against it.
///
/// Pure with respect to its inputs — given identical (spec, snapshot) pairs
/// it returns identical [`Analysis`] output. Never executes anything from the
/// spec; the only effect is reading the read-half of the store's lock.
pub async fn analyze(mcp: &Arc<McpServer>, spec: &TemplateSpec) -> Analysis {
    let store = mcp.store_arc();
    let store = store.read().await;
    let raw_nodes = store.query_all_nodes().await.unwrap_or_default();
    let raw_edges = store.query_all_edges().await.unwrap_or_default();
    drop(store);

    analyze_with_graph(spec, &raw_nodes, &raw_edges)
}

/// Variant that takes the graph snapshot directly — used by the unit tests so
/// they don't need a live `McpServer`. Identical contract.
pub fn analyze_with_graph(
    spec: &TemplateSpec,
    nodes: &[(String, String, String, String, i64, i64)],
    edges: &[(String, String, String, i64)],
) -> Analysis {
    let mut errors: Vec<String> = Vec::new();

    // Precompile `path_matches` regexes once per role. A bad regex turns into
    // a sticky error and the rule is treated as "matches nothing" — better
    // than aborting the whole analysis.
    let mut role_regexes: HashMap<String, regex::Regex> = HashMap::new();
    for role in &spec.roles {
        if let Some(pat) = role.r#match.path_matches.as_deref() {
            match regex::Regex::new(pat) {
                Ok(re) => {
                    role_regexes.insert(role.id.clone(), re);
                }
                Err(e) => errors.push(format!(
                    "role '{}': invalid path_matches regex: {}",
                    role.id, e
                )),
            }
        }
    }

    // Build a quick "node → IMPORTED-BY ids" reverse index so role
    // predicates that depend on imports are cheap. Edge kind names follow
    // the rest of the codebase — IMPORTS / CALLS / etc.
    let mut imported_by: HashMap<&str, Vec<&str>> = HashMap::new();
    for (from, to, kind, _line) in edges {
        if kind.eq_ignore_ascii_case("IMPORTS") {
            imported_by
                .entry(to.as_str())
                .or_default()
                .push(from.as_str());
        }
    }

    // First pass: assign roles using only the non-role predicates. This lets
    // the second pass evaluate `imported_by_role` against a stable label map.
    // First-wins iteration so the priority order in the spec is honoured.
    let mut roles_assigned: HashMap<String, String> = HashMap::new(); // node_id → role_id
    let mut role_members: HashMap<String, HashSet<String>> = HashMap::new(); // role_id → node_ids

    for (node_id, _name, kind, file, _start, _end) in nodes {
        if roles_assigned.contains_key(node_id) {
            continue;
        }
        for role in &spec.roles {
            // Skip role rules that depend on imported_by_role on the first
            // pass — they need other roles to be settled first.
            if role.r#match.imported_by_role.is_some()
                || role.r#match.not_imported_by_role.is_some()
            {
                continue;
            }
            if match_node_static(&role.r#match, kind, file, role_regexes.get(&role.id)) {
                roles_assigned.insert(node_id.clone(), role.id.clone());
                role_members
                    .entry(role.id.clone())
                    .or_default()
                    .insert(node_id.clone());
                break;
            }
        }
    }

    // Second pass: role rules that reference other roles via imports. Forward
    // references (rule A depends on rule B but B comes later) are intentionally
    // unsupported — the design says role order is the priority order.
    for (node_id, _name, kind, file, _start, _end) in nodes {
        if roles_assigned.contains_key(node_id) {
            continue;
        }
        for role in &spec.roles {
            if role.r#match.imported_by_role.is_none()
                && role.r#match.not_imported_by_role.is_none()
            {
                continue;
            }
            if !match_node_static(&role.r#match, kind, file, role_regexes.get(&role.id)) {
                continue;
            }
            let importers = imported_by
                .get(node_id.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let any_in_role = |role_id: &str| -> bool {
                let Some(members) = role_members.get(role_id) else {
                    return false;
                };
                importers.iter().any(|imp| members.contains(*imp))
            };
            if let Some(needed) = role.r#match.imported_by_role.as_deref()
                && !any_in_role(needed)
            {
                continue;
            }
            if let Some(forbidden) = role.r#match.not_imported_by_role.as_deref()
                && any_in_role(forbidden)
            {
                continue;
            }
            roles_assigned.insert(node_id.clone(), role.id.clone());
            role_members
                .entry(role.id.clone())
                .or_default()
                .insert(node_id.clone());
            break;
        }
    }

    // ── Violation pass ──────────────────────────────────────────────────
    let mut violations: Vec<Violation> = Vec::new();

    // Index edges by (from_role, to_role, kind) for both required-count
    // checks and forbidden-edge checks.
    let mut edge_role_counts: HashMap<(String, String, String), u32> = HashMap::new();
    let mut edges_by_roles: HashMap<(String, String, String), Vec<(&String, &String)>> =
        HashMap::new();
    for (from, to, kind, _line) in edges {
        let Some(fr) = roles_assigned.get(from) else {
            continue;
        };
        let Some(tr) = roles_assigned.get(to) else {
            continue;
        };
        let key = (fr.clone(), tr.clone(), kind.clone());
        *edge_role_counts.entry(key.clone()).or_default() += 1;
        edges_by_roles.entry(key).or_default().push((from, to));
    }

    // Required edges — missing if count < min.
    let mut missing_count = 0usize;
    for expectation in &spec.edges {
        if expectation.min == 0 {
            continue;
        }
        let observed = edge_role_counts
            .get(&(
                expectation.from.clone(),
                expectation.to.clone(),
                expectation.kind.clone(),
            ))
            .copied()
            .unwrap_or(0);
        if observed < expectation.min {
            if missing_count >= MAX_VIOLATIONS_PER_KIND {
                continue;
            }
            missing_count += 1;
            violations.push(Violation {
                rule_id: format!(
                    "missing-edge:{}->{}:{}",
                    expectation.from, expectation.to, expectation.kind
                ),
                severity: "medium".to_string(),
                kind: "missing_edge".to_string(),
                from_role: expectation.from.clone(),
                to_role: expectation.to.clone(),
                edge_kind: expectation.kind.clone(),
                from_node: None,
                to_node: None,
                message: format!(
                    "Expected at least {} {} edge(s) from '{}' to '{}'; found {}.",
                    expectation.min, expectation.kind, expectation.from, expectation.to, observed
                ),
            });
        }
    }

    // Forbidden edges — one violation per offending edge instance, capped.
    let mut forbidden_count = 0usize;
    for rule in &spec.rules {
        let filter = &rule.violation.edge;
        // Iterate edges_by_roles. Without an explicit `kind`, any edge from
        // → to is forbidden. With one, only that specific kind.
        for ((fr, tr, kind), pairs) in &edges_by_roles {
            if fr != &filter.from || tr != &filter.to {
                continue;
            }
            if let Some(want) = filter.kind.as_deref()
                && !kind.eq_ignore_ascii_case(want)
            {
                continue;
            }
            for (from_node, to_node) in pairs {
                if forbidden_count >= MAX_VIOLATIONS_PER_KIND {
                    break;
                }
                forbidden_count += 1;
                violations.push(Violation {
                    rule_id: rule.id.clone(),
                    severity: rule.severity.clone(),
                    kind: "forbidden_edge".to_string(),
                    from_role: filter.from.clone(),
                    to_role: filter.to.clone(),
                    edge_kind: kind.clone(),
                    from_node: Some((*from_node).clone()),
                    to_node: Some((*to_node).clone()),
                    message: if rule.message.is_empty() {
                        format!(
                            "Forbidden {} edge from '{}' to '{}'.",
                            kind, filter.from, filter.to
                        )
                    } else {
                        rule.message.clone()
                    },
                });
            }
        }
    }

    // ── Plan pass ───────────────────────────────────────────────────────
    let plans: Vec<PlanCard> = spec
        .plans
        .iter()
        .filter(|p| evaluate_when(&p.when, &role_members, &violations))
        .map(|p| PlanCard {
            id: p.id.clone(),
            title: p.title.clone(),
            when: p.when.clone(),
            steps: p.steps.clone(),
        })
        .collect();

    Analysis {
        roles: roles_assigned,
        violations,
        plans,
        errors,
        node_count: nodes.len(),
        edge_count: edges.len(),
    }
}

/// Predicate language for `plan.when`. Intentionally tiny — adding new forms
/// requires a code change. Supported clauses (case-insensitive, whitespace
/// tolerant):
///
/// - `""` (empty) — always emit.
/// - `"no node has role <id>"` — true when zero nodes are assigned to `<id>`.
/// - `"any node has role <id>"` — true when at least one node is assigned.
/// - `"any violation"` — true when the violation list is non-empty.
/// - `"violation <rule_id>"` — true when a violation with `rule_id` exists.
///
/// Anything else is treated as `false`. The dashboard renders such plans as
/// hidden so users can spot mis-spelled clauses by their absence.
fn evaluate_when(
    when: &str,
    role_members: &HashMap<String, HashSet<String>>,
    violations: &[Violation],
) -> bool {
    let w = when.trim().to_lowercase();
    if w.is_empty() {
        return true;
    }
    if w == "any violation" {
        return !violations.is_empty();
    }
    if let Some(rest) = w.strip_prefix("no node has role ") {
        let role_id = rest.trim();
        return role_members
            .get(role_id)
            .map(|m| m.is_empty())
            .unwrap_or(true);
    }
    if let Some(rest) = w.strip_prefix("any node has role ") {
        let role_id = rest.trim();
        return role_members
            .get(role_id)
            .map(|m| !m.is_empty())
            .unwrap_or(false);
    }
    if let Some(rest) = w.strip_prefix("violation ") {
        let rule_id = rest.trim();
        return violations
            .iter()
            .any(|v| v.rule_id.eq_ignore_ascii_case(rule_id));
    }
    false
}

/// Evaluate the AND of every non-role-dependent predicate on the clause.
/// Returns true only if every present predicate matches. A clause with no
/// predicates at all (default-constructed) matches nothing — see [`MatchClause`].
fn match_node_static(
    clause: &MatchClause,
    kind: &str,
    file: &str,
    regex: Option<&regex::Regex>,
) -> bool {
    // Empty clause guard — otherwise a role like `{id: "x", match: {}}` would
    // absorb the entire graph and shadow every subsequent role.
    let has_static_predicate = clause.kind.is_some()
        || !clause.path_starts_with.is_empty()
        || clause.path_matches.is_some();
    let has_dynamic_predicate =
        clause.imported_by_role.is_some() || clause.not_imported_by_role.is_some();
    if !has_static_predicate && !has_dynamic_predicate {
        return false;
    }

    if let Some(want_kind) = clause.kind.as_deref()
        && !kind.eq_ignore_ascii_case(want_kind)
    {
        return false;
    }

    if !clause.path_starts_with.is_empty() {
        let norm = normalise_path(file);
        let any = clause
            .path_starts_with
            .iter()
            .any(|p| norm.starts_with(&normalise_path(p)));
        if !any {
            return false;
        }
    }

    if clause.path_matches.is_some() {
        // If the regex failed to compile we treat the clause as never-match;
        // the spec error is surfaced separately via `errors`.
        let Some(re) = regex else {
            return false;
        };
        if !re.is_match(file) {
            return false;
        }
    }

    true
}

fn normalise_path(p: &str) -> String {
    p.replace('\\', "/")
}

/// Convert an [`Analysis`] into the JSON value the agent wires onto the
/// WSS as the `template_analysis` frame's body. Field names mirror the
/// design contract — `roles` is a mapping, `violations` + `plans` are
/// arrays.
pub fn analysis_to_frame(id: &str, analysis: &Analysis) -> Value {
    json!({
        "type": "template_analysis",
        "id": id,
        "roles": analysis.roles,
        "violations": analysis.violations,
        "plans": analysis.plans,
        "errors": analysis.errors,
        "node_count": analysis.node_count,
        "edge_count": analysis.edge_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a tiny graph: one ROUTE node in `src/api/`, one FILE node under
    /// `src/services/orders/`, one FILE node under `src/db/`. Confirm the
    /// three example roles from the design's microservices template are
    /// applied in priority order.
    fn sample_graph() -> (
        Vec<(String, String, String, String, i64, i64)>,
        Vec<(String, String, String, i64)>,
    ) {
        let nodes = vec![
            (
                "n1".to_string(),
                "GET /".to_string(),
                "ROUTE".to_string(),
                "src/api/index.ts".to_string(),
                1,
                10,
            ),
            (
                "n2".to_string(),
                "OrderService".to_string(),
                "FILE".to_string(),
                "src/services/orders/index.ts".to_string(),
                1,
                100,
            ),
            (
                "n3".to_string(),
                "db".to_string(),
                "FILE".to_string(),
                "src/db/client.ts".to_string(),
                1,
                40,
            ),
        ];
        let edges = vec![
            (
                "n2".to_string(),
                "n3".to_string(),
                "IMPORTS".to_string(),
                0_i64,
            ),
            (
                "n1".to_string(),
                "n2".to_string(),
                "CALLS".to_string(),
                12_i64,
            ),
        ];
        (nodes, edges)
    }

    fn microservices_spec() -> TemplateSpec {
        serde_json::from_value(json!({
            "slug": "microservices",
            "version": "1.0",
            "roles": [
                { "id": "api_gateway", "label": "API Gateway",
                  "match": { "kind": "ROUTE", "path_starts_with": ["src/api"] } },
                { "id": "service", "label": "Service",
                  "match": { "kind": "FILE", "path_matches": "(^|/)services/[^/]+/" } },
                { "id": "data_store", "label": "Data store",
                  "match": { "imported_by_role": "service", "not_imported_by_role": "api_gateway" } }
            ],
            "edges": [
                { "from": "api_gateway", "to": "service", "kind": "CALLS",   "min": 1 },
                { "from": "service",     "to": "data_store", "kind": "IMPORTS", "min": 0 }
            ],
            "rules": [
                {
                    "id": "no-direct-store-from-gateway",
                    "severity": "high",
                    "violation": { "edge": { "from": "api_gateway", "to": "data_store" } },
                    "message": "API gateway must not access data stores directly."
                }
            ],
            "plans": [
                {
                    "id": "add-api-gateway",
                    "when": "no node has role api_gateway",
                    "title": "Add an API gateway",
                    "steps": [
                        { "tool": "code_route", "args": { "route": "/" } }
                    ]
                }
            ]
        }))
        .unwrap()
    }

    #[test]
    fn assigns_roles_in_priority_order() {
        let (nodes, edges) = sample_graph();
        let spec = microservices_spec();
        let a = analyze_with_graph(&spec, &nodes, &edges);

        assert_eq!(a.roles.get("n1").map(String::as_str), Some("api_gateway"));
        assert_eq!(a.roles.get("n2").map(String::as_str), Some("service"));
        // n3 is imported by a `service` and NOT imported by `api_gateway` →
        // qualifies for `data_store`.
        assert_eq!(a.roles.get("n3").map(String::as_str), Some("data_store"));
        assert_eq!(a.node_count, 3);
        assert_eq!(a.edge_count, 2);
        assert!(a.errors.is_empty(), "errors: {:?}", a.errors);
    }

    #[test]
    fn missing_required_edge_emits_violation() {
        // Same nodes, but drop the CALLS edge → "api_gateway → service" is
        // missing.
        let (nodes, mut edges) = sample_graph();
        edges.retain(|(_, _, k, _)| k != "CALLS");
        let spec = microservices_spec();
        let a = analyze_with_graph(&spec, &nodes, &edges);
        assert!(
            a.violations.iter().any(|v| v.kind == "missing_edge"
                && v.from_role == "api_gateway"
                && v.to_role == "service"),
            "expected missing_edge violation, got {:?}",
            a.violations
        );
    }

    #[test]
    fn forbidden_edge_emits_violation() {
        // Add a direct CALLS edge from the api_gateway node to the data_store
        // node — that's exactly what the rule forbids. We deliberately use
        // CALLS (not IMPORTS) so the role resolver still treats n3 as a
        // data_store; an IMPORTS edge from the gateway would disqualify n3
        // via `not_imported_by_role`, which is correct role semantics but
        // would mean no `data_store` exists to be the "to" of the rule.
        let (nodes, mut edges) = sample_graph();
        edges.push((
            "n1".to_string(),
            "n3".to_string(),
            "CALLS".to_string(),
            42_i64,
        ));
        let spec = microservices_spec();
        let a = analyze_with_graph(&spec, &nodes, &edges);
        let bad = a
            .violations
            .iter()
            .find(|v| v.rule_id == "no-direct-store-from-gateway")
            .expect("forbidden_edge violation missing");
        assert_eq!(bad.kind, "forbidden_edge");
        assert_eq!(bad.from_node.as_deref(), Some("n1"));
        assert_eq!(bad.to_node.as_deref(), Some("n3"));
        assert_eq!(bad.severity, "high");
    }

    #[test]
    fn plan_when_clause_filters() {
        // Drop the ROUTE node so no api_gateway exists → the plan should fire.
        let (mut nodes, edges) = sample_graph();
        nodes.retain(|n| n.2 != "ROUTE");
        let spec = microservices_spec();
        let a = analyze_with_graph(&spec, &nodes, &edges);
        assert_eq!(a.plans.len(), 1, "plans: {:?}", a.plans);
        assert_eq!(a.plans[0].id, "add-api-gateway");

        // …and when the ROUTE node IS present, the plan disappears.
        let (nodes, edges) = sample_graph();
        let a = analyze_with_graph(&spec, &nodes, &edges);
        assert!(a.plans.iter().all(|p| p.id != "add-api-gateway"));
    }

    #[test]
    fn empty_match_clause_absorbs_nothing() {
        let spec: TemplateSpec = serde_json::from_value(json!({
            "slug": "vacuum",
            "version": "1.0",
            "roles": [
                { "id": "everything", "label": "All",
                  "match": {} },
                { "id": "service", "label": "Service",
                  "match": { "kind": "FILE", "path_matches": "(^|/)services/[^/]+/" } }
            ]
        }))
        .unwrap();
        let (nodes, edges) = sample_graph();
        let a = analyze_with_graph(&spec, &nodes, &edges);
        // No node should land in `everything` — the empty clause matches
        // nothing on purpose, so later roles can still claim their nodes.
        assert!(
            a.roles.values().all(|r| r != "everything"),
            "empty clause should not absorb nodes: {:?}",
            a.roles
        );
        assert_eq!(a.roles.get("n2").map(String::as_str), Some("service"));
    }

    #[test]
    fn invalid_regex_surfaces_as_error_and_role_matches_nothing() {
        let spec: TemplateSpec = serde_json::from_value(json!({
            "slug": "broken",
            "version": "1.0",
            "roles": [
                { "id": "bad", "label": "Bad",
                  "match": { "kind": "FILE", "path_matches": "(unclosed" } },
                { "id": "service", "label": "Service",
                  "match": { "kind": "FILE", "path_matches": "(^|/)services/[^/]+/" } }
            ]
        }))
        .unwrap();
        let (nodes, edges) = sample_graph();
        let a = analyze_with_graph(&spec, &nodes, &edges);
        assert!(
            a.errors
                .iter()
                .any(|e| e.contains("invalid path_matches regex")),
            "expected regex error in {:?}",
            a.errors
        );
        // `bad` matched nothing → `service` still claims n2.
        assert_eq!(a.roles.get("n2").map(String::as_str), Some("service"));
    }

    #[test]
    fn analysis_to_frame_contains_required_fields() {
        let (nodes, edges) = sample_graph();
        let spec = microservices_spec();
        let a = analyze_with_graph(&spec, &nodes, &edges);
        let frame = analysis_to_frame("req-1", &a);
        assert_eq!(frame["type"], "template_analysis");
        assert_eq!(frame["id"], "req-1");
        assert!(frame["roles"].is_object());
        assert!(frame["violations"].is_array());
        assert!(frame["plans"].is_array());
        assert_eq!(frame["node_count"], 3);
        assert_eq!(frame["edge_count"], 2);
    }

    #[test]
    fn missing_required_edge_respects_zero_min() {
        // The second expectation in the microservices spec has `min: 0` →
        // even if the graph has zero `service → data_store IMPORTS` edges
        // we must NOT emit a missing_edge violation for it.
        let (nodes, mut edges) = sample_graph();
        edges.retain(|(_, _, k, _)| k != "IMPORTS");
        let spec = microservices_spec();
        let a = analyze_with_graph(&spec, &nodes, &edges);
        assert!(
            !a.violations.iter().any(|v| v.kind == "missing_edge"
                && v.from_role == "service"
                && v.to_role == "data_store"),
            "min:0 expectation should not produce a missing_edge violation: {:?}",
            a.violations
        );
    }
}
