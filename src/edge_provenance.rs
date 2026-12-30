//! Edge provenance — how much do we trust a given code-graph edge?
//!
//! Not every edge in the graph is an equally hard fact. A same-file `CALLS`
//! resolved straight from the AST is *certain*; a cross-file `CALLS` linked by
//! name-matching heuristics is only a guess. Persisting that distinction means a
//! guessed edge never masquerades as a certain fact downstream.
//!
//! Each edge carries three provenance columns:
//! - `tier`: `"certain"` (a direct fact) or `"may"` (an inference / guess).
//! - `confidence`: `0.0..=1.0` — how strongly we believe the edge holds.
//! - `extractor`: which pass produced it (`ast`, `cross-file-resolver`, ...).
//!
//! The guiding rule: **default to `"may"`** for anything we can't positively
//! classify, so an unknown edge is never dressed up as `"certain"`.

/// Compute `(tier, confidence, extractor)` for an edge of the given relation.
///
/// `relation` is the uppercase edge label as stored in `code_edge`
/// (e.g. `"CALLS"`, `"IMPORTS"`). `cross_file` is true when the edge's source
/// and target live in different files — cross-file links are resolved by
/// heuristic name-matching rather than a direct AST fact, so they drop to the
/// `"may"` tier.
pub fn provenance_for(relation: &str, cross_file: bool) -> (&'static str, f64, &'static str) {
    match relation {
        // Direct AST facts within a single file — the parser saw them verbatim.
        "CONTAINS" | "EXTENDS" | "IMPLEMENTS" | "HAS_METHOD" => ("certain", 1.0, "ast"),
        "CALLS" => {
            if cross_file {
                // Linked by name-matching across files — an educated guess.
                ("may", 0.6, "cross-file-resolver")
            } else {
                ("certain", 1.0, "ast")
            }
        }
        // Import statements are read straight from source but the resolved
        // target module can be ambiguous, so just shy of a hard fact.
        "IMPORTS" => ("certain", 0.95, "ast"),
        // Type usages / generic references are inferred from type context.
        "USES_TYPE" | "REFERENCES" => ("may", 0.7, "ast-types"),
        // Anything we can't positively classify defaults to a guess — a guess
        // must never look like a certain fact.
        _ => ("may", 0.5, "unknown"),
    }
}

#[cfg(test)]
mod tests {
    use super::provenance_for;

    #[test]
    fn same_file_calls_is_certain() {
        let (tier, conf, extractor) = provenance_for("CALLS", false);
        assert_eq!(tier, "certain");
        assert_eq!(conf, 1.0);
        assert_eq!(extractor, "ast");
    }

    #[test]
    fn cross_file_calls_is_may() {
        let (tier, conf, extractor) = provenance_for("CALLS", true);
        assert_eq!(tier, "may");
        assert_eq!(conf, 0.6);
        assert_eq!(extractor, "cross-file-resolver");
    }

    #[test]
    fn structural_edges_are_certain() {
        for rel in ["CONTAINS", "EXTENDS", "IMPLEMENTS", "HAS_METHOD"] {
            let (tier, conf, _) = provenance_for(rel, false);
            assert_eq!(tier, "certain", "{rel} should be certain");
            assert_eq!(conf, 1.0);
        }
    }

    #[test]
    fn imports_is_high_confidence_certain() {
        let (tier, conf, extractor) = provenance_for("IMPORTS", false);
        assert_eq!(tier, "certain");
        assert_eq!(conf, 0.95);
        assert_eq!(extractor, "ast");
    }

    #[test]
    fn type_edges_are_may() {
        for rel in ["USES_TYPE", "REFERENCES"] {
            let (tier, conf, extractor) = provenance_for(rel, false);
            assert_eq!(tier, "may", "{rel} should be may");
            assert_eq!(conf, 0.7);
            assert_eq!(extractor, "ast-types");
        }
    }

    #[test]
    fn unknown_relation_defaults_to_may() {
        let (tier, conf, extractor) = provenance_for("SOMETHING_NEW", false);
        assert_eq!(tier, "may");
        assert_eq!(conf, 0.5);
        assert_eq!(extractor, "unknown");
    }
}
