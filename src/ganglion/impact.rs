//! Pure impact model for `gg rollback`. Given a Ganglion's member symbols and the
//! graph's external callers, classify each member as safe / breaks-callers /
//! synapse-to-another-ganglion. No git, no store — fully unit-testable.

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Callsite {
    pub symbol: String,
    pub file: String,
    pub line: i64,
}

#[derive(Debug, Default)]
pub struct ImpactReport {
    /// Members safe to remove (no external users, or only same-Ganglion users).
    pub safe: Vec<String>,
    /// (member, callsites) — used by ordinary (non-Ganglion) code; removing breaks them.
    pub breaks: Vec<(String, Vec<Callsite>)>,
    /// (dependent ganglion id, callsites) — a synapse; that Ganglion must also be
    /// rolled back (or this one kept).
    pub cascade: Vec<(String, Vec<Callsite>)>,
}

/// Classify each member. `callers[sym]` lists every EXTERNAL callsite of `sym`.
/// `symbol_owner[callerSym]` maps a calling symbol to the Ganglion id that owns it
/// (absent -> ordinary code). `this_id` is the Ganglion being rolled back — its own
/// members calling each other are internal (ignored).
pub fn classify(
    members: &[String],
    callers: &HashMap<String, Vec<Callsite>>,
    symbol_owner: &HashMap<String, String>,
    this_id: &str,
) -> ImpactReport {
    use std::collections::BTreeMap;
    let member_set: std::collections::HashSet<&str> = members.iter().map(|s| s.as_str()).collect();
    let mut report = ImpactReport::default();
    let mut cascade_by_gg: BTreeMap<String, Vec<Callsite>> = BTreeMap::new();

    for m in members {
        let external: Vec<&Callsite> = callers
            .get(m)
            .map(|v| {
                v.iter()
                    // ignore callers that are this Ganglion's own members (internal)
                    .filter(|c| {
                        !member_set.contains(c.symbol.as_str())
                            && symbol_owner.get(&c.symbol).map(|o| o.as_str()) != Some(this_id)
                    })
                    .collect()
            })
            .unwrap_or_default();

        if external.is_empty() {
            report.safe.push(m.clone());
            continue;
        }

        // Split external callers into other-ganglion (synapse) vs ordinary (breaks).
        let mut ordinary: Vec<Callsite> = Vec::new();
        for c in external {
            match symbol_owner.get(&c.symbol) {
                Some(gg) if gg != this_id => {
                    cascade_by_gg.entry(gg.clone()).or_default().push(c.clone());
                }
                _ => ordinary.push(c.clone()),
            }
        }
        if !ordinary.is_empty() {
            report.breaks.push((m.clone(), ordinary));
        }
    }
    report.cascade = cascade_by_gg.into_iter().collect();
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cs(sym: &str) -> Callsite {
        Callsite {
            symbol: sym.into(),
            file: "f.rs".into(),
            line: 1,
        }
    }

    #[test]
    fn member_with_no_external_callers_is_safe() {
        let members = vec!["A::x".to_string()];
        let callers = HashMap::new();
        let owner = HashMap::new();
        let r = classify(&members, &callers, &owner, "gg_A");
        assert_eq!(r.safe, vec!["A::x".to_string()]);
        assert!(r.breaks.is_empty() && r.cascade.is_empty());
    }

    #[test]
    fn member_called_internally_only_is_safe() {
        let members = vec!["A::x".to_string(), "A::y".to_string()];
        let mut callers = HashMap::new();
        callers.insert("A::x".to_string(), vec![cs("A::y")]);
        let mut owner = HashMap::new();
        owner.insert("A::y".to_string(), "gg_A".to_string());
        let r = classify(&members, &callers, &owner, "gg_A");
        assert!(r.safe.contains(&"A::x".to_string()));
        assert!(r.breaks.is_empty() && r.cascade.is_empty());
    }

    #[test]
    fn member_called_by_ordinary_symbol_breaks() {
        let members = vec!["A::x".to_string()];
        let mut callers = HashMap::new();
        callers.insert("A::x".to_string(), vec![cs("main")]);
        let owner = HashMap::new();
        let r = classify(&members, &callers, &owner, "gg_A");
        assert!(r.safe.is_empty());
        assert_eq!(r.breaks.len(), 1);
        assert_eq!(r.breaks[0].0, "A::x");
    }

    #[test]
    fn member_called_by_another_ganglion_is_a_synapse_cascade() {
        let members = vec!["A::x".to_string()];
        let mut callers = HashMap::new();
        callers.insert("A::x".to_string(), vec![cs("B::feature")]);
        let mut owner = HashMap::new();
        owner.insert("B::feature".to_string(), "gg_B".to_string());
        let r = classify(&members, &callers, &owner, "gg_A");
        assert!(r.safe.is_empty() && r.breaks.is_empty());
        assert_eq!(r.cascade.len(), 1);
        assert_eq!(r.cascade[0].0, "gg_B");
    }

    #[test]
    fn mixed_external_callers_prefers_cascade_and_breaks_over_safe() {
        let members = vec!["A::x".to_string()];
        let mut callers = HashMap::new();
        callers.insert("A::x".to_string(), vec![cs("main"), cs("B::f")]);
        let mut owner = HashMap::new();
        owner.insert("B::f".to_string(), "gg_B".to_string());
        let r = classify(&members, &callers, &owner, "gg_A");
        assert!(r.safe.is_empty());
        assert_eq!(r.breaks.len(), 1);
        assert_eq!(r.cascade.len(), 1);
    }
}
