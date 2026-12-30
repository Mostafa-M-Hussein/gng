//! Inheritance / implementation hierarchy layer (#6).
//!
//! A focused view over the graph's inheritance data: given a type, walk *up* to
//! its ancestors and *down* to its descendants, and list the interfaces it
//! implements plus the types that implement it. This makes OO blast-radius
//! concrete — "everything that would break if I change this base class /
//! interface" — which the flat call graph can't express.
//!
//! The indexer encodes inheritance two ways, and this layer reads both so it
//! works regardless of language:
//!   1. `EXTENDS` / `IMPLEMENTS` edges (subtype → supertype / implementor →
//!      interface). The target id may be unresolved (an external or not-yet-linked
//!      base), so we resolve it to a name best-effort.
//!   2. synthetic TYPE nodes named `Child::extends::Parent` /
//!      `Child::implements::Iface`, which carry both endpoints as plain names.
//!
//! Everything is keyed by **name** so the two encodings merge cleanly, and the
//! walk is transitive + cycle-safe. Pure and store-agnostic: the caller projects
//! the graph to `(node_id, name)` pairs and `(src_id, tgt_id, relation)` triples.

use std::collections::{HashMap, HashSet};

/// The inheritance neighborhood of one type.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TypeHierarchy {
    /// The queried type's display name.
    pub name: String,
    /// Transitive ancestors via `extends` (sorted for stable output).
    pub supertypes: Vec<String>,
    /// Transitive descendants via reverse `extends`.
    pub subtypes: Vec<String>,
    /// Interfaces the type (or an ancestor) declares via `implements`.
    pub implements: Vec<String>,
    /// Types that implement this type (when it is an interface).
    pub implementors: Vec<String>,
    /// True when the type is not mentioned anywhere in the projected graph.
    pub unknown: bool,
}

const EXTENDS: &str = "EXTENDS";
const IMPLEMENTS: &str = "IMPLEMENTS";

/// Build the hierarchy neighborhood for `type_name`.
///
/// * `id_to_name` — every graph node projected to `(node_id, name)`.
/// * `edges` — every graph edge projected to `(src_id, tgt_id, relation)`.
pub fn hierarchy(
    type_name: &str,
    id_to_name: &[(String, String)],
    edges: &[(String, String, String)],
) -> TypeHierarchy {
    let name_of: HashMap<&str, &str> = id_to_name
        .iter()
        .map(|(id, name)| (id.as_str(), name.as_str()))
        .collect();

    // Resolve an edge endpoint id to a type name: direct hit, else a node whose
    // id ends with the (short) target id, else the raw id cleaned up.
    let resolve = |id: &str| -> String {
        if let Some(n) = name_of.get(id) {
            return n.to_string();
        }
        if let Some((_, n)) = id_to_name.iter().find(|(nid, _)| {
            nid.ends_with(id) && (nid.as_str() == id || nid.ends_with(&format!("_{id}")))
        }) {
            return n.clone();
        }
        // Last resort: a bare name (e.g. an external base) — strip an id prefix.
        id.rsplit("::").next().unwrap_or(id).to_string()
    };

    // Collect (child, parent) name pairs for each relation from both encodings.
    let mut extends: HashSet<(String, String)> = HashSet::new();
    let mut implements: HashSet<(String, String)> = HashSet::new();

    for (_, name) in id_to_name {
        if let Some((a, b)) = name.split_once("::extends::") {
            extends.insert((a.trim().to_string(), b.trim().to_string()));
        } else if let Some((a, b)) = name.split_once("::implements::") {
            implements.insert((a.trim().to_string(), b.trim().to_string()));
        }
    }
    for (src, tgt, rel) in edges {
        let child = name_of
            .get(src.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| resolve(src));
        let parent = resolve(tgt);
        if child.is_empty() || parent.is_empty() {
            continue;
        }
        match rel.as_str() {
            EXTENDS => {
                extends.insert((child, parent));
            }
            IMPLEMENTS => {
                implements.insert((child, parent));
            }
            _ => {}
        }
    }

    let known: HashSet<&str> = name_of
        .values()
        .copied()
        .chain(extends.iter().flat_map(|(a, b)| [a.as_str(), b.as_str()]))
        .chain(
            implements
                .iter()
                .flat_map(|(a, b)| [a.as_str(), b.as_str()]),
        )
        .collect();
    let unknown = !known.contains(type_name);

    // Transitive walk over (child, parent) pairs. `up` follows child→parent
    // (ancestors); otherwise parent→child (descendants). Cycle-safe.
    let walk = |pairs: &HashSet<(String, String)>, up: bool| -> Vec<String> {
        let mut seen: HashSet<String> = HashSet::from([type_name.to_string()]);
        let mut frontier = vec![type_name.to_string()];
        let mut out: HashSet<String> = HashSet::new();
        while let Some(cur) = frontier.pop() {
            for (child, parent) in pairs {
                let (from, to) = if up { (child, parent) } else { (parent, child) };
                if *from == cur && seen.insert(to.clone()) {
                    out.insert(to.clone());
                    frontier.push(to.clone());
                }
            }
        }
        let mut v: Vec<String> = out.into_iter().collect();
        v.sort();
        v
    };

    let supertypes = walk(&extends, true);
    let subtypes = walk(&extends, false);

    // Interfaces implemented by the type or any of its ancestors.
    let bases: HashSet<&str> = std::iter::once(type_name)
        .chain(supertypes.iter().map(|s| s.as_str()))
        .collect();
    let mut impls: Vec<String> = implements
        .iter()
        .filter(|(child, _)| bases.contains(child.as_str()))
        .map(|(_, parent)| parent.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    impls.sort();

    let mut implementors: Vec<String> = implements
        .iter()
        .filter(|(_, parent)| parent == type_name)
        .map(|(child, _)| child.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    implementors.sort();

    TypeHierarchy {
        name: type_name.to_string(),
        supertypes,
        subtypes,
        implements: impls,
        implementors,
        unknown,
    }
}

/// Render a `TypeHierarchy` as a compact human-readable block.
pub fn format_hierarchy(h: &TypeHierarchy) -> String {
    if h.unknown {
        return format!("No type named '{}' in the graph.", h.name);
    }
    let mut out = format!("Hierarchy of {}\n", h.name);
    let section = |label: &str, items: &[String]| -> String {
        if items.is_empty() {
            String::new()
        } else {
            format!("  {label}: {}\n", items.join(", "))
        }
    };
    out.push_str(&section("extends (ancestors)", &h.supertypes));
    out.push_str(&section("extended by (descendants)", &h.subtypes));
    out.push_str(&section("implements", &h.implements));
    out.push_str(&section("implemented by", &h.implementors));
    if h.supertypes.is_empty()
        && h.subtypes.is_empty()
        && h.implements.is_empty()
        && h.implementors.is_empty()
    {
        out.push_str("  (no inheritance or implementation relationships)\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Animal ← Dog, Animal ← Cat, Dog ← Puppy; Animal implements Comparable;
    // Serializable implemented by Dog.
    fn fixture() -> (Vec<(String, String)>, Vec<(String, String, String)>) {
        let nodes = vec![
            ("id_animal".into(), "Animal".into()),
            ("id_dog".into(), "Dog".into()),
            ("id_cat".into(), "Cat".into()),
            ("id_puppy".into(), "Puppy".into()),
            ("id_comparable".into(), "Comparable".into()),
            ("id_serializable".into(), "Serializable".into()),
        ];
        let edges = vec![
            ("id_dog".into(), "id_animal".into(), "EXTENDS".into()),
            ("id_cat".into(), "id_animal".into(), "EXTENDS".into()),
            ("id_puppy".into(), "id_dog".into(), "EXTENDS".into()),
            (
                "id_animal".into(),
                "id_comparable".into(),
                "IMPLEMENTS".into(),
            ),
            (
                "id_dog".into(),
                "id_serializable".into(),
                "IMPLEMENTS".into(),
            ),
        ];
        (nodes, edges)
    }

    #[test]
    fn ancestors_are_transitive() {
        let (n, e) = fixture();
        let h = hierarchy("Puppy", &n, &e);
        assert_eq!(h.supertypes, vec!["Animal".to_string(), "Dog".to_string()]);
    }

    #[test]
    fn descendants_are_transitive() {
        let (n, e) = fixture();
        let h = hierarchy("Animal", &n, &e);
        assert_eq!(
            h.subtypes,
            vec!["Cat".to_string(), "Dog".to_string(), "Puppy".to_string()]
        );
    }

    #[test]
    fn direct_and_inherited_interfaces() {
        let (n, e) = fixture();
        let h = hierarchy("Dog", &n, &e);
        assert!(h.implements.contains(&"Serializable".to_string()));
        assert!(
            h.implements.contains(&"Comparable".to_string()),
            "inherited via Animal: {:?}",
            h.implements
        );
    }

    #[test]
    fn implementors_reverse_lookup() {
        let (n, e) = fixture();
        let h = hierarchy("Comparable", &n, &e);
        assert!(h.implementors.contains(&"Animal".to_string()));
    }

    #[test]
    fn reads_synthetic_extends_type_nodes() {
        // The Python-style encoding: inheritance as `Child::extends::Parent` nodes.
        let nodes = vec![
            ("c1".to_string(), "Animal".to_string()),
            ("c2".to_string(), "Dog".to_string()),
            ("t1".to_string(), "Dog::extends::Animal".to_string()),
            ("t2".to_string(), "Cat::extends::Animal".to_string()),
        ];
        let h = hierarchy("Animal", &nodes, &[]);
        assert_eq!(h.subtypes, vec!["Cat".to_string(), "Dog".to_string()]);
    }

    #[test]
    fn resolves_unresolved_short_edge_target() {
        // EXTENDS edge whose target is a short/unresolved id that is a suffix of
        // the real node id (as the Rust/Python indexer emits).
        let nodes = vec![
            ("__m_class_animal".to_string(), "Animal".to_string()),
            ("__m_class_dog".to_string(), "Dog".to_string()),
        ];
        let edges = vec![(
            "__m_class_dog".to_string(),
            "class_animal".to_string(),
            "EXTENDS".to_string(),
        )];
        let h = hierarchy("Animal", &nodes, &edges);
        assert_eq!(h.subtypes, vec!["Dog".to_string()], "{h:?}");
    }

    #[test]
    fn external_supertype_kept_as_name() {
        let nodes = vec![("id_dog".to_string(), "Dog".to_string())];
        let edges = vec![(
            "id_dog".to_string(),
            "ThirdPartyBase".to_string(),
            "EXTENDS".to_string(),
        )];
        let h = hierarchy("Dog", &nodes, &edges);
        assert_eq!(h.supertypes, vec!["ThirdPartyBase".to_string()]);
    }

    #[test]
    fn cycle_is_safe() {
        let nodes = vec![("a".into(), "A".into()), ("b".into(), "B".into())];
        let edges = vec![
            ("a".to_string(), "b".to_string(), "EXTENDS".to_string()),
            ("b".to_string(), "a".to_string(), "EXTENDS".to_string()),
        ];
        let h = hierarchy("A", &nodes, &edges);
        assert_eq!(h.supertypes, vec!["B".to_string()]);
    }

    #[test]
    fn unknown_type_flagged() {
        let (n, e) = fixture();
        let h = hierarchy("Nonexistent", &n, &e);
        assert!(h.unknown);
        assert!(format_hierarchy(&h).contains("No type named"));
    }

    #[test]
    fn format_lists_relationships() {
        let (n, e) = fixture();
        let s = format_hierarchy(&hierarchy("Dog", &n, &e));
        assert!(s.contains("extends (ancestors): Animal"));
        assert!(s.contains("extended by (descendants): Puppy"));
    }
}
