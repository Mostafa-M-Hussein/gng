//! Layer 3 — Reasoning engine (Cozo Datalog).
//!
//! The detection rules. A named Datalog query expresses each pattern's
//! conjunction over `cg_signal`; Rust then assembles `evidence_json` (awkward in
//! Datalog) and materialises `cg_pattern_instance` via `:put`. Recomputed in the
//! post-index phase, never at read time, so reads stay cheap.
//!
//! Every instance carries the signals that fired (evidence) plus a confidence
//! (the min of its contributing signal confidences — the weakest link).

use crate::cozo_store::CozoStore;
use crate::pattern_reasoning::ontology::{
    PATTERN_BUILDER, PATTERN_CONSOLIDATE_SHARED_STATE, PATTERN_FACTORY, PATTERN_GOD_OBJECT,
    PATTERN_OBSERVER, PATTERN_SINGLETON, PATTERN_STRATEGY,
};

/// The three signals whose conjunction defines a Singleton (spec §6 / ontology).
const SINGLETON_SIGNALS: [&str; 3] = [
    "has_static_self_storage",
    "private_or_no_public_ctor",
    "static_accessor_returns_self",
];

/// Remove all derived rows (signals + instances + edges) so a recompute is a
/// clean delete-then-rederive. Never touches `code_node`/`code_edge` or the
/// seeded `cg_pattern_def` ontology.
pub fn clear_derived(store: &CozoStore) -> anyhow::Result<()> {
    let _ = store.run_mutable(
        "{?[node_id, signal] := *cg_signal{node_id, signal} :rm cg_signal {node_id, signal}}",
    );
    let _ = store.run_mutable("{?[id] := *cg_pattern_instance{id} :rm cg_pattern_instance {id}}");
    let _ = store.run_mutable(
        "{?[src, dst, role] := *cg_pattern_edge{src, dst, role} :rm cg_pattern_edge {src, dst, role}}",
    );
    Ok(())
}

/// Datalog Singleton rule: the three signals must all fire on one anchor.
/// Returns the materialised instance count.
pub fn derive_singletons(store: &CozoStore) -> anyhow::Result<usize> {
    let query = r#"?[anchor, c1, c2, c3] :=
        *cg_signal{node_id: anchor, signal: "has_static_self_storage", confidence: c1},
        *cg_signal{node_id: anchor, signal: "private_or_no_public_ctor", confidence: c2},
        *cg_signal{node_id: anchor, signal: "static_accessor_returns_self", confidence: c3}"#;
    let rows = store
        .run_query(query)
        .map_err(|e| anyhow::anyhow!("singleton rule failed: {}", e))?;

    let mut literals = Vec::new();
    for row in rows.rows {
        if row.len() < 4 {
            continue;
        }
        let Some(anchor) = CozoStore::as_str(row[0].clone()) else {
            continue;
        };
        let c1 = CozoStore::as_float(row[1].clone()).unwrap_or(0.0);
        let c2 = CozoStore::as_float(row[2].clone()).unwrap_or(0.0);
        let c3 = CozoStore::as_float(row[3].clone()).unwrap_or(0.0);
        let conf = c1.min(c2).min(c3);
        let evidence = evidence_json(&SINGLETON_SIGNALS, &[c1, c2, c3]);
        let id = format!("Singleton::{}", anchor);
        literals.push(format!(
            "['{}','{}','{}',{:.4},'{}','','datalog/all_of']",
            id, PATTERN_SINGLETON, anchor, conf, evidence
        ));
    }

    if literals.is_empty() {
        return Ok(0);
    }
    let count = literals.len();
    let script = format!(
        "{{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- [{}] \
         :put cg_pattern_instance {{id => pattern, anchor_node, confidence, evidence_json, span, source}} }}",
        literals.join(",")
    );
    store
        .run_mutable(&script)
        .map_err(|e| anyhow::anyhow!("singleton :put failed: {}", e))?;
    Ok(count)
}

/// Tunable God-Object thresholds (anti-pattern). A type qualifies only when it
/// has BOTH too many methods AND too many fields — the conjunction excludes
/// method-heavy util bags (no fields) and field-heavy DTOs (no methods).
const GOD_OBJECT_METHOD_MIN: i64 = 12;
const GOD_OBJECT_FIELD_MIN: i64 = 8;
const CONSOLIDATE_INSTANTIATION_MIN: i64 = 3;
const CONSOLIDATE_FIELD_MIN: i64 = 2;

/// God-Object rule: method_count and field_count both over threshold on one
/// anchor. Counts are stored as strings in `cg_signal`, so they are parsed and
/// compared in Rust (Cozo numeric coercion over string values is awkward).
pub fn derive_god_objects(store: &CozoStore) -> anyhow::Result<usize> {
    let query = r#"?[anchor, mc, fc] :=
        *cg_signal{node_id: anchor, signal: "method_count", value: mc},
        *cg_signal{node_id: anchor, signal: "field_count", value: fc}"#;
    let rows = store
        .run_query(query)
        .map_err(|e| anyhow::anyhow!("god-object rule failed: {}", e))?;

    let mut literals = Vec::new();
    for row in rows.rows {
        if row.len() < 3 {
            continue;
        }
        let Some(anchor) = CozoStore::as_str(row[0].clone()) else {
            continue;
        };
        let mc: i64 = CozoStore::as_str(row[1].clone())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let fc: i64 = CozoStore::as_str(row[2].clone())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if mc < GOD_OBJECT_METHOD_MIN || fc < GOD_OBJECT_FIELD_MIN {
            continue;
        }
        let conf = god_object_confidence(mc, fc);
        let evidence = format!(
            "[{{\"signal\":\"method_count\",\"value\":{}}},{{\"signal\":\"field_count\",\"value\":{}}}]",
            mc, fc
        );
        let id = format!("GodObject::{}", anchor);
        literals.push(format!(
            "['{}','{}','{}',{:.4},'{}','','datalog/thresholds']",
            id, PATTERN_GOD_OBJECT, anchor, conf, evidence
        ));
    }

    if literals.is_empty() {
        return Ok(0);
    }
    let count = literals.len();
    let script = format!(
        "{{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- [{}] \
         :put cg_pattern_instance {{id => pattern, anchor_node, confidence, evidence_json, span, source}} }}",
        literals.join(",")
    );
    store
        .run_mutable(&script)
        .map_err(|e| anyhow::anyhow!("god-object :put failed: {}", e))?;
    Ok(count)
}

/// Confidence grows with how far the type exceeds the thresholds, capped at 0.95.
fn god_object_confidence(mc: i64, fc: i64) -> f64 {
    let over = ((mc - GOD_OBJECT_METHOD_MIN) + (fc - GOD_OBJECT_FIELD_MIN)) as f64;
    (0.6 + over * 0.01).min(0.95)
}

/// Builder rule: a `*Builder`-named type, OR (>=2 self-returning chained setters
/// AND a non-Self terminal build()/finish()/done()).
pub fn derive_builders(store: &CozoStore) -> anyhow::Result<usize> {
    let named = store.run_query(
        "?[anchor] := *cg_signal{node_id: anchor, signal: \"name_ends_builder\"}, \
         *cg_signal{node_id: anchor, signal: \"has_build_terminal\"}",
    )?;
    let shaped = store.run_query(
        "?[anchor, sc] := *cg_signal{node_id: anchor, signal: \"self_returning_method_count\", value: sc}, \
         *cg_signal{node_id: anchor, signal: \"has_build_terminal\"}",
    )?;
    use std::collections::BTreeMap;
    let mut anchors: BTreeMap<String, f64> = BTreeMap::new();
    for row in named.rows {
        if let Some(a) = CozoStore::as_str(row[0].clone()) {
            anchors.insert(a, 0.8);
        }
    }
    for row in shaped.rows {
        let Some(a) = CozoStore::as_str(row[0].clone()) else {
            continue;
        };
        let sc: i64 = CozoStore::as_str(row[1].clone())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if sc >= 2 {
            let e = anchors.entry(a).or_insert(0.8);
            *e = 0.9;
        }
    }
    if anchors.is_empty() {
        return Ok(0);
    }
    let mut literals = Vec::new();
    for (anchor, conf) in &anchors {
        let evidence = "[{\"signal\":\"name_ends_builder|self_returning+build_terminal\"}]";
        literals.push(format!(
            "['Builder::{}','{}','{}',{:.4},'{}','','rust/thresholds']",
            anchor, PATTERN_BUILDER, anchor, conf, evidence
        ));
    }
    let count = literals.len();
    let script = format!(
        "{{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- [{}] \
         :put cg_pattern_instance {{id => pattern, anchor_node, confidence, evidence_json, span, source}} }}",
        literals.join(",")
    );
    store
        .run_mutable(&script)
        .map_err(|e| anyhow::anyhow!("builder :put failed: {}", e))?;
    Ok(count)
}

/// Factory rule: at least one abstract-returning factory method (name `*Factory`
/// only boosts confidence — name alone is not enough, to avoid decoy names).
pub fn derive_factories(store: &CozoStore) -> anyhow::Result<usize> {
    let methoded = store.run_query(
        "?[anchor, c] := *cg_signal{node_id: anchor, signal: \"abstract_factory_method_count\", value: c}",
    )?;
    let named = store
        .run_query("?[anchor] := *cg_signal{node_id: anchor, signal: \"name_contains_factory\"}")?;
    use std::collections::BTreeSet;
    let mut named_set: BTreeSet<String> = BTreeSet::new();
    for row in named.rows {
        if let Some(a) = CozoStore::as_str(row[0].clone()) {
            named_set.insert(a);
        }
    }
    let mut literals = Vec::new();
    for row in methoded.rows {
        let Some(a) = CozoStore::as_str(row[0].clone()) else {
            continue;
        };
        let c: i64 = CozoStore::as_str(row[1].clone())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if c < 1 {
            continue;
        }
        let conf = if named_set.contains(&a) { 0.9 } else { 0.75 };
        let evidence = "[{\"signal\":\"abstract_factory_method_count\"}]";
        literals.push(format!(
            "['Factory::{}','{}','{}',{:.4},'{}','','rust/thresholds']",
            a, PATTERN_FACTORY, a, conf, evidence
        ));
    }
    if literals.is_empty() {
        return Ok(0);
    }
    let count = literals.len();
    let script = format!(
        "{{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- [{}] \
         :put cg_pattern_instance {{id => pattern, anchor_node, confidence, evidence_json, span, source}} }}",
        literals.join(",")
    );
    store
        .run_mutable(&script)
        .map_err(|e| anyhow::anyhow!("factory :put failed: {}", e))?;
    Ok(count)
}

/// Strategy rule: holds a single delegated-to abstract field AND is NOT
/// observer-shaped (no abstract collection). Behavioral → confidence 0.75.
pub fn derive_strategies(store: &CozoStore) -> anyhow::Result<usize> {
    let rows = store.run_query(
        "?[anchor] := *cg_signal{node_id: anchor, signal: \"holds_abstract_field\"}, \
         not *cg_signal{node_id: anchor, signal: \"holds_observer_collection\"}",
    )?;
    let mut literals = Vec::new();
    for row in rows.rows {
        let Some(anchor) = CozoStore::as_str(row[0].clone()) else {
            continue;
        };
        let evidence = "[{\"signal\":\"holds_abstract_field\"}]";
        literals.push(format!(
            "['Strategy::{}','{}','{}',0.7500,'{}','','rust/thresholds']",
            anchor, PATTERN_STRATEGY, anchor, evidence
        ));
    }
    if literals.is_empty() {
        return Ok(0);
    }
    let count = literals.len();
    let script = format!(
        "{{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- [{}] \
         :put cg_pattern_instance {{id => pattern, anchor_node, confidence, evidence_json, span, source}} }}",
        literals.join(",")
    );
    store
        .run_mutable(&script)
        .map_err(|e| anyhow::anyhow!("strategy :put failed: {}", e))?;
    Ok(count)
}

/// Observer rule: holds an observer collection AND has both a register and a notify method.
pub fn derive_observers(store: &CozoStore) -> anyhow::Result<usize> {
    let rows = store.run_query(
        "?[anchor] := *cg_signal{node_id: anchor, signal: \"holds_observer_collection\"}, \
         *cg_signal{node_id: anchor, signal: \"has_register_method\"}, \
         *cg_signal{node_id: anchor, signal: \"has_notify_method\"}",
    )?;
    let mut literals = Vec::new();
    for row in rows.rows {
        let Some(anchor) = CozoStore::as_str(row[0].clone()) else {
            continue;
        };
        let evidence = "[{\"signal\":\"holds_observer_collection+register+notify\"}]";
        literals.push(format!(
            "['Observer::{}','{}','{}',0.8500,'{}','','rust/thresholds']",
            anchor, PATTERN_OBSERVER, anchor, evidence
        ));
    }
    if literals.is_empty() {
        return Ok(0);
    }
    let count = literals.len();
    let script = format!(
        "{{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- [{}] \
         :put cg_pattern_instance {{id => pattern, anchor_node, confidence, evidence_json, span, source}} }}",
        literals.join(",")
    );
    store
        .run_mutable(&script)
        .map_err(|e| anyhow::anyhow!("observer :put failed: {}", e))?;
    Ok(count)
}

/// Consolidate-shared-state opportunity: a stateful, shared-resource-named type
/// constructed at many independent sites — candidate to consolidate into one
/// shared owner. Advisory (non-dogmatic). Requires the name signal to have fired.
pub fn derive_consolidation_opportunities(store: &CozoStore) -> anyhow::Result<usize> {
    let query = r#"?[anchor, ic, fc] :=
        *cg_signal{node_id: anchor, signal: "instantiation_site_count", value: ic},
        *cg_signal{node_id: anchor, signal: "field_count", value: fc},
        *cg_signal{node_id: anchor, signal: "name_is_shared_resource"}"#;
    let rows = store
        .run_query(query)
        .map_err(|e| anyhow::anyhow!("consolidate rule failed: {}", e))?;
    let mut literals = Vec::new();
    for row in rows.rows {
        if row.len() < 3 {
            continue;
        }
        let Some(anchor) = CozoStore::as_str(row[0].clone()) else {
            continue;
        };
        let ic: i64 = CozoStore::as_str(row[1].clone())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let fc: i64 = CozoStore::as_str(row[2].clone())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if ic < CONSOLIDATE_INSTANTIATION_MIN || fc < CONSOLIDATE_FIELD_MIN {
            continue;
        }
        let evidence = format!(
            "[{{\"signal\":\"instantiation_site_count\",\"value\":{}}},{{\"signal\":\"field_count\",\"value\":{}}},{{\"signal\":\"name_is_shared_resource\"}}]",
            ic, fc
        );
        let id = format!("Consolidate::{}", anchor);
        literals.push(format!(
            "['{}','{}','{}',0.7500,'{}','','datalog/thresholds']",
            id, PATTERN_CONSOLIDATE_SHARED_STATE, anchor, evidence
        ));
    }
    if literals.is_empty() {
        return Ok(0);
    }
    let count = literals.len();
    let script = format!(
        "{{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- [{}] \
         :put cg_pattern_instance {{id => pattern, anchor_node, confidence, evidence_json, span, source}} }}",
        literals.join(",")
    );
    store
        .run_mutable(&script)
        .map_err(|e| anyhow::anyhow!("consolidate :put failed: {}", e))?;
    Ok(count)
}

/// Build a compact evidence array (double-quotes only, so it nests inside a
/// Cozo single-quoted string literal).
fn evidence_json(signals: &[&str], confidences: &[f64]) -> String {
    let parts: Vec<String> = signals
        .iter()
        .zip(confidences.iter())
        .map(|(s, c)| format!("{{\"signal\":\"{}\",\"confidence\":{:.4}}}", s, c))
        .collect();
    format!("[{}]", parts.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_signal(store: &CozoStore, node: &str, signal: &str, conf: f64) {
        let script = format!(
            "{{ ?[node_id, signal, value, confidence, extractor] <- [['{}','{}','true',{},'test']] \
             :put cg_signal {{node_id, signal => value, confidence, extractor}} }}",
            node, signal, conf
        );
        store.run_mutable(&script).unwrap();
    }

    #[test]
    fn all_three_signals_yield_one_singleton_instance() {
        let store = CozoStore::new_in_memory().unwrap();
        for s in SINGLETON_SIGNALS {
            put_signal(&store, "mod_struct_foo", s, 0.9);
        }
        // A decoy with only two of the three signals must NOT be detected.
        put_signal(&store, "mod_struct_bar", "has_static_self_storage", 0.95);
        put_signal(&store, "mod_struct_bar", "private_or_no_public_ctor", 0.85);

        let n = derive_singletons(&store).unwrap();
        assert_eq!(n, 1, "only the node with all three signals is a Singleton");

        let rows = store
            .run_query(
                "?[anchor, conf] := *cg_pattern_instance{anchor_node: anchor, confidence: conf}",
            )
            .unwrap();
        assert_eq!(rows.rows.len(), 1);
        let anchor = CozoStore::as_str(rows.rows[0][0].clone()).unwrap();
        assert_eq!(anchor, "mod_struct_foo");

        // Evidence is recorded.
        let ev = store
            .run_query("?[e] := *cg_pattern_instance{evidence_json: e}")
            .unwrap();
        let ev = CozoStore::as_str(ev.rows[0][0].clone()).unwrap();
        assert!(
            ev.contains("has_static_self_storage"),
            "evidence lists the signals"
        );
    }

    #[test]
    fn clear_derived_removes_signals_and_instances() {
        let store = CozoStore::new_in_memory().unwrap();
        for s in SINGLETON_SIGNALS {
            put_signal(&store, "n1", s, 0.9);
        }
        derive_singletons(&store).unwrap();
        clear_derived(&store).unwrap();

        let sigs = store.run_query("?[n] := *cg_signal{node_id: n}").unwrap();
        let inst = store
            .run_query("?[i] := *cg_pattern_instance{id: i}")
            .unwrap();
        assert_eq!(sigs.rows.len(), 0, "signals cleared");
        assert_eq!(inst.rows.len(), 0, "instances cleared");
    }
}
