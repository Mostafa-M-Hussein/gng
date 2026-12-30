//! Layer 2 — Ontology (`cg_pattern_def`).
//!
//! The versioned catalogue of *what each pattern looks like*. One ontology
//! concept, but per-language rows (a Rust `OnceLock` Singleton and a TS
//! module-singleton are different signatures of the same idea). Seeded into
//! `cg_pattern_def` idempotently during the post-index recompute; versioned with
//! `schema_version` so a stale ontology can't emit garbage.
//!
//! `signature_json` documents which `cg_signal` facts define the pattern (and,
//! for the anti-pattern, the tunable thresholds). The actual detection lives in
//! `reasoning.rs`; suggestion thresholds are read by `suggest.rs`.

use crate::cozo_store::CozoStore;

/// Pattern categories (GoF buckets + anti-pattern).
pub const CATEGORY_CREATIONAL: &str = "creational";
#[allow(dead_code)] // M2 pattern categories
pub const CATEGORY_STRUCTURAL: &str = "structural";
#[allow(dead_code)] // M2 pattern categories
pub const CATEGORY_BEHAVIORAL: &str = "behavioral";
pub const CATEGORY_ANTI: &str = "anti";
pub const CATEGORY_OPPORTUNITY: &str = "opportunity";

/// Canonical pattern names detected in M1.
pub const PATTERN_SINGLETON: &str = "Singleton";
pub const PATTERN_GOD_OBJECT: &str = "GodObject";
pub const PATTERN_BUILDER: &str = "Builder";
pub const PATTERN_FACTORY: &str = "Factory";
pub const PATTERN_STRATEGY: &str = "Strategy";
pub const PATTERN_OBSERVER: &str = "Observer";
pub const PATTERN_CONSOLIDATE_SHARED_STATE: &str = "ConsolidateSharedState";

/// One ontology row: a pattern's signature in a given language.
pub struct PatternDef {
    pub pattern: &'static str,
    pub lang: &'static str,
    pub category: &'static str,
    /// Comma-separated participant roles.
    pub roles: &'static str,
    /// JSON describing the detection signature (double-quotes only, so it nests
    /// safely inside a Cozo single-quoted string literal).
    pub signature_json: &'static str,
}

/// The seeded M1 ontology: Singleton + God-Object, for Rust and TypeScript.
pub fn definitions() -> Vec<PatternDef> {
    let singleton_sig = r#"{"detect":"all_of","signals":["has_static_self_storage","private_or_no_public_ctor","static_accessor_returns_self"]}"#;
    let god_sig =
        r#"{"detect":"thresholds","method_count_gte":20,"field_count_gte":15,"coupling_gte":10}"#;
    let builder_sig = r#"{"detect":"any_of","signals":["name_ends_builder","self_returning+has_build_terminal"]}"#;
    let factory_sig = r#"{"detect":"all_of","signals":["abstract_factory_method_count>=1"]}"#;
    let strategy_sig = r#"{"detect":"all_of","signals":["holds_abstract_field(delegated)","not holds_observer_collection"]}"#;
    let observer_sig = r#"{"detect":"all_of","signals":["holds_observer_collection","has_register_method","has_notify_method"]}"#;
    let consolidate_sig = r#"{"detect":"all_of","signals":["instantiation_site_count>=3","field_count>=2","name_is_shared_resource"]}"#;
    vec![
        PatternDef {
            pattern: PATTERN_SINGLETON,
            lang: "rust",
            category: CATEGORY_CREATIONAL,
            roles: "singleton",
            signature_json: singleton_sig,
        },
        PatternDef {
            pattern: PATTERN_SINGLETON,
            lang: "ts",
            category: CATEGORY_CREATIONAL,
            roles: "singleton",
            signature_json: singleton_sig,
        },
        PatternDef {
            pattern: PATTERN_BUILDER,
            lang: "rust",
            category: CATEGORY_CREATIONAL,
            roles: "builder",
            signature_json: builder_sig,
        },
        PatternDef {
            pattern: PATTERN_BUILDER,
            lang: "ts",
            category: CATEGORY_CREATIONAL,
            roles: "builder",
            signature_json: builder_sig,
        },
        PatternDef {
            pattern: PATTERN_FACTORY,
            lang: "rust",
            category: CATEGORY_CREATIONAL,
            roles: "factory",
            signature_json: factory_sig,
        },
        PatternDef {
            pattern: PATTERN_FACTORY,
            lang: "ts",
            category: CATEGORY_CREATIONAL,
            roles: "factory",
            signature_json: factory_sig,
        },
        PatternDef {
            pattern: PATTERN_STRATEGY,
            lang: "rust",
            category: CATEGORY_BEHAVIORAL,
            roles: "strategy",
            signature_json: strategy_sig,
        },
        PatternDef {
            pattern: PATTERN_STRATEGY,
            lang: "ts",
            category: CATEGORY_BEHAVIORAL,
            roles: "strategy",
            signature_json: strategy_sig,
        },
        PatternDef {
            pattern: PATTERN_OBSERVER,
            lang: "rust",
            category: CATEGORY_BEHAVIORAL,
            roles: "observer",
            signature_json: observer_sig,
        },
        PatternDef {
            pattern: PATTERN_OBSERVER,
            lang: "ts",
            category: CATEGORY_BEHAVIORAL,
            roles: "observer",
            signature_json: observer_sig,
        },
        PatternDef {
            pattern: PATTERN_CONSOLIDATE_SHARED_STATE,
            lang: "rust",
            category: CATEGORY_OPPORTUNITY,
            roles: "shared_resource",
            signature_json: consolidate_sig,
        },
        PatternDef {
            pattern: PATTERN_CONSOLIDATE_SHARED_STATE,
            lang: "ts",
            category: CATEGORY_OPPORTUNITY,
            roles: "shared_resource",
            signature_json: consolidate_sig,
        },
        PatternDef {
            pattern: PATTERN_GOD_OBJECT,
            lang: "rust",
            category: CATEGORY_ANTI,
            roles: "god_object",
            signature_json: god_sig,
        },
        PatternDef {
            pattern: PATTERN_GOD_OBJECT,
            lang: "ts",
            category: CATEGORY_ANTI,
            roles: "god_object",
            signature_json: god_sig,
        },
    ]
}

/// Seed `cg_pattern_def` with the M1 ontology. Idempotent (`:put`), so it is
/// safe to call on every recompute. Never touches the core graph.
pub fn seed(store: &CozoStore) -> anyhow::Result<()> {
    let rows: Vec<String> = definitions()
        .iter()
        .map(|d| {
            format!(
                "['{}','{}','{}','{}','{}']",
                d.pattern, d.lang, d.category, d.roles, d.signature_json
            )
        })
        .collect();
    let script = format!(
        "{{ ?[pattern, lang, category, roles, signature_json] <- [{}] \
         :put cg_pattern_def {{pattern, lang => category, roles, signature_json}} }}",
        rows.join(",")
    );
    store
        .run_mutable(&script)
        .map_err(|e| anyhow::anyhow!("cg_pattern_def seed failed: {}", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_singleton_and_god_object_for_both_langs() {
        let store = CozoStore::new_in_memory().unwrap();
        seed(&store).unwrap();
        // Idempotent: seeding twice must not error or duplicate.
        seed(&store).unwrap();

        let rows = store
            .run_query("?[pattern, lang] := *cg_pattern_def{pattern, lang}")
            .unwrap();
        // M1 (Singleton, GodObject) + M2 (Builder, Factory, Strategy, Observer) x 2 langs.
        assert_eq!(
            rows.rows.len(),
            14,
            "14 ontology rows (7 patterns x 2 langs)"
        );

        let singletons = store
            .run_query("?[lang] := *cg_pattern_def{pattern, lang}, pattern = 'Singleton'")
            .unwrap();
        assert_eq!(singletons.rows.len(), 2, "Singleton seeded for rust + ts");

        let anti = store
            .run_query(
                "?[pattern, lang] := *cg_pattern_def{pattern, lang, category}, category = 'anti'",
            )
            .unwrap();
        assert_eq!(
            anti.rows.len(),
            2,
            "God-Object is the anti-pattern, both langs"
        );
    }
}
