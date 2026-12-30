//! Layer 4 — Suggestions (advisory only).
//!
//! Maps `cg_pattern_instance` rows onto the project's `custom_rules` severity
//! model so detected patterns surface as evidence-backed, tunable suggestions.
//!
//! **Advisory only** — nothing here mutates code. Acting on a suggestion goes
//! through `code_apply_batch` (symbol-span surgical, validated, atomic) with the
//! user in the loop. Framing is deliberately non-dogmatic (guardrail #6): a
//! Singleton is flagged as a tradeoff to weigh, not a defect to fix.

use crate::cozo_store::CozoStore;
use crate::custom_rules::{RuleLevel, RuleViolation};

/// God-Object confidence at/above which the suggestion is raised to Warning.
/// Tunable: below this it stays Info (a hint, not a finding).
const GOD_OBJECT_WARN_CONFIDENCE: f64 = 0.8;

/// Advisory severity + message for a detected pattern. Never imperative.
pub fn advice_for(pattern: &str, confidence: f64) -> (RuleLevel, String) {
    match pattern {
        "GodObject" => {
            let level = if confidence >= GOD_OBJECT_WARN_CONFIDENCE {
                RuleLevel::Warning
            } else {
                RuleLevel::Info
            };
            (
                level,
                "God-Object anti-pattern: this type concentrates many responsibilities \
                 (see evidence). Consider splitting it into focused types. Advisory only \
                 — if you act on it, apply changes via code_apply_batch with review."
                    .to_string(),
            )
        }
        "Singleton" => (
            RuleLevel::Info,
            "Singleton detected. Global single-instance state is convenient but can add \
             hidden coupling and make testing harder; weigh whether injecting it as a \
             dependency fits better (tradeoffs apply). Advisory only."
                .to_string(),
        ),
        "Builder" => (
            RuleLevel::Info,
            "Builder pattern detected — a fluent step-by-step constructor. Informational; \
             no action needed unless the builder has grown unwieldy."
                .to_string(),
        ),
        "Factory" => (
            RuleLevel::Info,
            "Factory pattern detected — construction behind an abstraction. Informational."
                .to_string(),
        ),
        "Strategy" => (
            RuleLevel::Info,
            "Strategy pattern detected — swappable behavior behind an interface. Informational."
                .to_string(),
        ),
        "Observer" => (
            RuleLevel::Info,
            "Observer pattern detected — a subject notifying registered listeners. Informational."
                .to_string(),
        ),
        "ConsolidateSharedState" => (
            RuleLevel::Info,
            "Consolidate-shared-state opportunity: this type is constructed at several \
             sites and holds state. If those instances represent the same logical resource \
             (config, client, cache, …), consider consolidating into a single shared owner \
             rather than many independent instances. Advisory only — a 'consolidate shared \
             state' suggestion, not a directive to introduce a Singleton."
                .to_string(),
        ),
        other => (
            RuleLevel::Info,
            format!("{} pattern detected (advisory).", other),
        ),
    }
}

/// Map detected instances to advisory `RuleViolation`s (reusing the project's
/// severity model). Read-only — suggestions are never auto-applied.
#[allow(dead_code)] // programmatic surface for future apply_batch / analyze integration
pub fn map_suggestions(cozo: &CozoStore) -> anyhow::Result<Vec<RuleViolation>> {
    let query = r#"?[pattern, conf, name, file_path, sl] :=
        *cg_pattern_instance{anchor_node: a, pattern, confidence: conf},
        *code_node{id: a, name, file_path, start_line: sl}"#;
    let rows = cozo
        .run_query(query)
        .map_err(|e| anyhow::anyhow!("suggestions query failed: {}", e))?;
    let mut out = Vec::new();
    for row in rows.rows {
        if row.len() < 5 {
            continue;
        }
        let pattern = CozoStore::as_str(row[0].clone()).unwrap_or_default();
        let conf = CozoStore::as_float(row[1].clone()).unwrap_or(0.0);
        let name = CozoStore::as_str(row[2].clone()).unwrap_or_default();
        let file = CozoStore::as_str(row[3].clone()).unwrap_or_default();
        // start_line is the parser's 0-based row; +1 for human display.
        let line = CozoStore::as_int(row[4].clone()).unwrap_or(0).max(0) as u32 + 1;
        let (level, message) = advice_for(&pattern, conf);
        out.push(RuleViolation {
            rule_id: format!("pattern/{}", pattern.to_lowercase()),
            level,
            message,
            symbol: name,
            file,
            line,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn god_object_is_warning_when_confident_singleton_is_info() {
        let (lvl, msg) = advice_for("GodObject", 0.9);
        assert_eq!(lvl, RuleLevel::Warning);
        assert!(msg.contains("Advisory"));
        let (lvl2, _) = advice_for("GodObject", 0.5);
        assert_eq!(
            lvl2,
            RuleLevel::Info,
            "low-confidence god-object stays a hint"
        );
        let (lvl3, msg3) = advice_for("Singleton", 0.95);
        assert_eq!(
            lvl3,
            RuleLevel::Info,
            "Singleton is never an error — tradeoff, not defect"
        );
        assert!(msg3.contains("tradeoffs"));
    }

    #[test]
    fn map_suggestions_reads_instances() {
        let store = CozoStore::new_in_memory().unwrap();
        // seed a node + a god-object instance
        store
            .run_mutable(
                "{ ?[id, name, node_type, file_path, start_line, end_line] <- \
             [['n1','Big','STRUCT','src/big.rs',0,9]] \
             :put code_node {id => name, node_type, file_path, start_line, end_line} }",
            )
            .unwrap();
        store.run_mutable(
            "{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- \
             [['GodObject::n1','GodObject','n1',0.9,'[]','','t']] \
             :put cg_pattern_instance {id => pattern, anchor_node, confidence, evidence_json, span, source} }",
        ).unwrap();

        let sugg = map_suggestions(&store).unwrap();
        assert_eq!(sugg.len(), 1);
        assert_eq!(sugg[0].level, RuleLevel::Warning);
        assert_eq!(sugg[0].symbol, "Big");
        assert_eq!(sugg[0].rule_id, "pattern/godobject");
        assert_eq!(sugg[0].line, 1);
    }
}
