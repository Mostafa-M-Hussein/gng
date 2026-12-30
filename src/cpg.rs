//! Code Property Graph (CPG) — the unified view (#11) + program-dependence (#10).
//!
//! No new extraction: this assembles the layers already produced by the other
//! resolvers into one view for a single function — its calls (CALL graph), its
//! control flow (CFG), its data flow (DFG def-use), and the **control
//! dependence** derived from the CFG branches (the PDG's control edges). This is
//! the "unified queryable CPG view over AST+CALL+CFG+DDG" the source-of-truth
//! calls for, computed on demand so it works regardless of the GL_CFG/GL_DFG
//! index gates.

use crate::cfg_resolver::{self, FunctionCfg};
use crate::config::Language;
use crate::dataflow_resolver::{self, DefUse};
use crate::graph::EdgeRelation;
use std::collections::HashMap;

/// A control-dependence edge (the PDG): `dependent` executes only because of the
/// branch decision at `condition`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlDep {
    pub dependent: String,
    pub condition: String,
}

pub struct CpgView {
    pub symbol: String,
    pub language: Language,
    /// Whether CFG/DFG resolvers cover this language at all.
    pub supported: bool,
    pub callees: Vec<String>,
    pub cfg: Option<FunctionCfg>,
    pub defuse: Vec<DefUse>,
    pub control_deps: Vec<ControlDep>,
}

/// Control dependence, derived from CFG branch edges: whatever a TRUE_BRANCH /
/// FALSE_BRANCH points at is control-dependent on the block it branches from.
pub fn derive_control_deps(cfg: Option<&FunctionCfg>) -> Vec<ControlDep> {
    let Some(cfg) = cfg else {
        return Vec::new();
    };
    let label: HashMap<&str, String> = cfg
        .blocks
        .iter()
        .map(|b| (b.id.as_str(), format!("{}@L{}", b.label, b.line)))
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for e in &cfg.edges {
        if matches!(
            e.relation,
            EdgeRelation::TrueBranch | EdgeRelation::FalseBranch
        ) {
            let dependent = label
                .get(e.target.as_str())
                .cloned()
                .unwrap_or_else(|| e.target.clone());
            let condition = label
                .get(e.source.as_str())
                .cloned()
                .unwrap_or_else(|| e.source.clone());
            if seen.insert((dependent.clone(), condition.clone())) {
                out.push(ControlDep {
                    dependent,
                    condition,
                });
            }
        }
    }
    out
}

/// Assemble the CPG view for `symbol` from `content` (the full source of its
/// file) plus its `callees` (already fetched from the CALL graph). Pure —
/// recomputes CFG + DFG on demand so it does not depend on the index gates.
pub fn assemble(symbol: &str, lang: Language, content: &str, callees: Vec<String>) -> CpgView {
    let supported =
        cfg_resolver::spec_for(lang).is_some() || dataflow_resolver::spec_for(lang).is_some();
    let cfg = cfg_resolver::resolve_cfg_named(content, symbol, lang)
        .into_iter()
        .find(|c| c.function == symbol)
        .or_else(|| {
            cfg_resolver::resolve_cfg_named(content, symbol, lang)
                .into_iter()
                .next()
        });
    let defuse = dataflow_resolver::resolve_named(content, symbol, lang);
    let control_deps = derive_control_deps(cfg.as_ref());
    CpgView {
        symbol: symbol.to_string(),
        language: lang,
        supported,
        callees,
        cfg,
        defuse,
        control_deps,
    }
}

/// Render the unified CPG view for humans/agents.
pub fn format_cpg(v: &CpgView) -> String {
    let mut out = format!("Code Property Graph — `{}` [{:?}]\n", v.symbol, v.language);
    if !v.supported {
        out.push_str(&format!(
            "  (CFG/DFG not yet supported for {:?} — showing call graph only)\n",
            v.language
        ));
    }

    out.push_str(&format!("\nCALLS ({}):\n", v.callees.len()));
    if v.callees.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for c in v.callees.iter().take(40) {
            out.push_str(&format!("  -> {c}\n"));
        }
    }

    match &v.cfg {
        Some(cfg) if !cfg.edges.is_empty() => {
            out.push_str(&format!(
                "\nCONTROL FLOW ({} blocks, {} edges):\n",
                cfg.blocks.len(),
                cfg.edges.len()
            ));
            let label: HashMap<&str, String> = cfg
                .blocks
                .iter()
                .map(|b| (b.id.as_str(), format!("{}@L{}", b.label, b.line)))
                .collect();
            for e in cfg.edges.iter().take(60) {
                let s = label
                    .get(e.source.as_str())
                    .map(String::as_str)
                    .unwrap_or(&e.source);
                let t = label
                    .get(e.target.as_str())
                    .map(String::as_str)
                    .unwrap_or(&e.target);
                out.push_str(&format!("  {s} --{}--> {t}\n", e.relation.as_str()));
            }
        }
        _ => out.push_str("\nCONTROL FLOW: (none)\n"),
    }

    out.push_str(&format!("\nDATA FLOW (def-use, {}):\n", v.defuse.len()));
    if v.defuse.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for d in v.defuse.iter().take(60) {
            out.push_str(&format!(
                "  {} : def L{} -> use L{}\n",
                d.variable, d.def_line, d.use_line
            ));
        }
    }

    out.push_str(&format!(
        "\nCONTROL DEPENDENCE (PDG, {}):\n",
        v.control_deps.len()
    ));
    if v.control_deps.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for c in v.control_deps.iter().take(60) {
            out.push_str(&format!("  {} depends-on {}\n", c.dependent, c.condition));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PY: &str = r#"
def charge(amount):
    total = amount
    if amount > 0:
        fee = total * 2
        total = total + fee
    else:
        total = 0
    log(total)
    return total
"#;

    #[test]
    fn assembles_all_layers_for_python() {
        let v = assemble("charge", Language::Python, PY, vec!["log".into()]);
        assert!(v.supported, "python is CPG-supported");
        assert_eq!(
            v.callees,
            vec!["log".to_string()],
            "call graph passed through"
        );
        assert!(v.cfg.is_some(), "control flow computed");
        assert!(
            v.defuse.iter().any(|d| d.variable == "total"),
            "data flow found the `total` def-use: {:?}",
            v.defuse
        );
    }

    #[test]
    fn derives_control_dependence_from_branches() {
        let v = assemble("charge", Language::Python, PY, vec![]);
        // The if/else creates blocks that are control-dependent on the condition.
        assert!(
            !v.control_deps.is_empty(),
            "the if/else yields control-dependence edges: {:?}",
            v.control_deps
        );
    }

    #[test]
    fn unsupported_language_degrades_gracefully() {
        // Haskell has neither a CFG nor a DFG spec (unlike Bash, which now has DFG).
        let v = assemble("x", Language::Haskell, "f a = g a\n", vec!["helper".into()]);
        assert!(!v.supported);
        assert!(v.cfg.is_none());
        assert!(v.defuse.is_empty());
        // Still surfaces the call graph.
        let s = format_cpg(&v);
        assert!(s.contains("helper"), "call graph still shown: {s}");
    }

    #[test]
    fn format_is_readable() {
        let v = assemble("charge", Language::Python, PY, vec!["log".into()]);
        let s = format_cpg(&v);
        assert!(s.contains("CALLS"));
        assert!(s.contains("CONTROL FLOW"));
        assert!(s.contains("DATA FLOW"));
        assert!(s.contains("CONTROL DEPENDENCE"));
    }
}
