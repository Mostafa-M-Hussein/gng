//! Layer 1 — Signal extractor.
//!
//! Reuses the real parse → graph pipeline (`CodeParser` + `GraphBuilder`) and
//! emits flat facts into the `cg_signal` vocabulary, the Rust↔Datalog contract.
//! Confidence is computed *here*, in Rust (Datalog is poor at scoring); all the
//! AST/heuristic complexity stays on this side of the boundary.
//!
//! [`extract`] is a pure function over graph nodes + edges + source text, so it
//! is unit-testable from a code snippet without a database. Storage into Cozo
//! and the post-index recompute are wired in a later step.
#![allow(dead_code)]

use crate::cozo_store::CozoStore;
use crate::graph::GraphNode;
use std::collections::{HashMap, HashSet};

/// The frozen v1 `cg_signal` vocabulary.
///
/// This is the Rust↔Datalog interface and is **expensive to change after M2**
/// (spec §10). Reasoning rules in `reasoning.rs` may only read signals named
/// here.
pub const SIGNAL_NAMES: &[&str] = &[
    "has_static_self_storage",
    "private_or_no_public_ctor",
    "static_accessor_returns_self",
    "method_count",
    "field_count",
    "public_method_count",
    "fan_in",
    "fan_out",
    "instantiation_site_count",
    // M2 breadth signals
    "name_ends_builder",
    "self_returning_method_count",
    "has_build_terminal",
    "name_contains_factory",
    "name_is_shared_resource",
    "abstract_factory_method_count",
    "holds_abstract_field",
    "holds_observer_collection",
    "has_register_method",
    "has_notify_method",
];

/// `extractor` provenance tag stamped on every signal this module writes.
pub const EXTRACTOR: &str = "rust-ast-v1";

/// One derived signal fact about a graph node.
///
/// `value` is a string so the relation can hold booleans (`"true"`) and counts
/// (`"7"`) uniformly. `confidence` is computed in Rust per the heuristic that
/// fired (counts are facts → 1.0; structural booleans score by how specific the
/// match was).
#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    pub node_id: String,
    pub signal: String,
    pub value: String,
    pub confidence: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    Ts,
    Other,
}

fn lang_of(path: &str) -> Lang {
    let p = path.to_ascii_lowercase();
    if p.ends_with(".rs") {
        Lang::Rust
    } else if p.ends_with(".ts")
        || p.ends_with(".tsx")
        || p.ends_with(".js")
        || p.ends_with(".jsx")
        || p.ends_with(".mts")
        || p.ends_with(".cts")
    {
        Lang::Ts
    } else {
        Lang::Other
    }
}

/// Mirrors `GraphBuilder::make_id` / `make_element_id` slugging so we can
/// reconstruct the synthetic `<file>_class_<name>` key that every `HAS_METHOD`
/// edge uses as its source — regardless of the type's real kind (struct/class).
fn slug(s: &str) -> String {
    s.replace(['/', '\\', '.', '-', ' '], "_").to_lowercase()
}

fn is_type_like(kind: &str) -> bool {
    matches!(
        kind,
        "STRUCT" | "CLASS" | "INTERFACE" | "ENUM" | "CONTROLLER" | "SERVICE" | "REPOSITORY"
    )
}

fn is_ctor_name(name: &str, lang: Lang) -> bool {
    match lang {
        Lang::Rust => {
            name == "new" || name == "default" || name == "create" || name.starts_with("with_")
        }
        Lang::Ts => name == "constructor",
        Lang::Other => false,
    }
}

/// The signature region of a node, read from source (the parser leaves method
/// `signature`/`return_type` empty on this path). Joins lines from the node's
/// start until the body/terminator so checks see the full `pub fn foo() -> Bar`.
fn sig_text(node: &GraphNode, sources: &HashMap<String, String>) -> String {
    let Some(src) = sources.get(&node.file_path) else {
        return String::new();
    };
    let lines: Vec<&str> = src.lines().collect();
    if node.start_line == 0 {
        return String::new();
    }
    // `start_line` here is the parser's 0-based tree-sitter row, so it indexes
    // directly into `lines` (no -1). The recompute path normalises DB rows to
    // match before calling extract.
    let lo = node.start_line;
    if lo >= lines.len() {
        return String::new();
    }
    let hi = (lo + 5).min(lines.len());
    let mut out = String::new();
    for l in &lines[lo..hi] {
        out.push_str(l);
        out.push(' ');
        if l.contains('{') || l.contains(';') || l.contains("=>") {
            break;
        }
    }
    out
}

fn is_public_method(m: &GraphNode, lang: Lang, sources: &HashMap<String, String>) -> bool {
    let sig = sig_text(m, sources);
    match lang {
        Lang::Rust => {
            sig.contains("pub fn")
                || sig.contains("pub async fn")
                || sig.trim_start().starts_with("pub ")
        }
        Lang::Ts => {
            let s = sig.trim_start();
            !(sig.contains("private ") || sig.contains("protected ") || s.starts_with('#'))
        }
        Lang::Other => false,
    }
}

/// Does the method have no receiver (Rust associated fn / TS `static`)?
fn is_associated(m: &GraphNode, lang: Lang, sources: &HashMap<String, String>) -> bool {
    let sig = sig_text(m, sources);
    match lang {
        Lang::Rust => !sig.contains("self"),
        Lang::Ts => sig.contains("static "),
        Lang::Other => false,
    }
}

fn push_count(out: &mut Vec<Signal>, id: &str, sig: &str, n: usize) {
    out.push(Signal {
        node_id: id.to_string(),
        signal: sig.to_string(),
        value: n.to_string(),
        confidence: 1.0,
    });
}

fn push_bool(out: &mut Vec<Signal>, id: &str, sig: &str, conf: f64) {
    out.push(Signal {
        node_id: id.to_string(),
        signal: sig.to_string(),
        value: "true".to_string(),
        confidence: conf,
    });
}

/// Field count from the type's declaration. Rust struct fields live in the
/// struct span (methods are in separate impl blocks, so no noise). TS class
/// bodies include method bodies, so we count only lines that look like a
/// *property declaration* (`[modifiers] name: Type` / `name = value`), never
/// in-method statements like `this.x = ...`. Refined for the God-Object rule.
fn field_count(ty: &GraphNode, sources: &HashMap<String, String>, lang: Lang) -> usize {
    let Some(src) = sources.get(&ty.file_path) else {
        return 0;
    };
    let lines: Vec<&str> = src.lines().collect();
    if ty.end_line == 0 {
        return 0;
    }
    let lo = ty.start_line;
    let hi = (ty.end_line + 1).min(lines.len());
    if lo >= hi {
        return 0;
    }
    let mut count = 0;
    for raw in &lines[lo..hi] {
        let l = raw.trim();
        if l.is_empty() || l.starts_with("//") || l.starts_with('*') || l.starts_with("/*") {
            continue;
        }
        // Methods / calls / blocks are not fields.
        if l.contains('(') {
            continue;
        }
        match lang {
            Lang::Rust => {
                if l.contains("struct ") || l.contains("impl ") || l.contains("enum ") {
                    continue;
                }
                let rest = strip_prefixes(l, &["pub(crate) ", "pub(super) ", "pub "]);
                if let Some(idx) = rest.find(':') {
                    if is_ident(rest[..idx].trim()) {
                        count += 1;
                    }
                }
            }
            Lang::Ts => {
                if l.starts_with("this.")
                    || l.starts_with("return")
                    || l.starts_with("const ")
                    || l.starts_with("let ")
                    || l.starts_with("var ")
                    || l.starts_with("if ")
                    || l.starts_with("for ")
                    || l.starts_with("while ")
                    || l.starts_with("get ")
                    || l.starts_with("set ")
                    || l.starts_with('}')
                    || l.starts_with('{')
                    || l.starts_with("class ")
                    || l.starts_with("interface ")
                {
                    continue;
                }
                let rest = strip_prefixes(
                    l,
                    &[
                        "private ",
                        "public ",
                        "protected ",
                        "readonly ",
                        "static ",
                        "declare ",
                        "abstract ",
                        "override ",
                    ],
                );
                if let Some(idx) = rest.find(|c| c == ':' || c == '=') {
                    if is_ident(rest[..idx].trim().trim_end_matches('?')) {
                        count += 1;
                    }
                }
            }
            Lang::Other => {}
        }
    }
    count
}

/// Strip any of the given leading modifier prefixes (repeatedly).
fn strip_prefixes<'a>(mut s: &'a str, prefixes: &[&str]) -> &'a str {
    let mut changed = true;
    while changed {
        changed = false;
        for p in prefixes {
            if let Some(r) = s.strip_prefix(p) {
                s = r;
                changed = true;
            }
        }
    }
    s
}

/// Is `s` a plain identifier (a field name, not `this.x` or an expression)?
fn is_ident(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// Scan the file for single-instance storage of this type (Rust: OnceLock /
/// Lazy / lazy_static / static mut / thread_local of the type or Self; TS:
/// module-level `const x = new T()` or a `static instance` field). Stored in a
/// fn body, so this reads source text rather than the (signature-only) graph.
fn detect_static_self_storage(
    ty: &GraphNode,
    sources: &HashMap<String, String>,
    lang: Lang,
) -> Option<f64> {
    let src = sources.get(&ty.file_path)?;
    let tn = ty.name.as_str();
    let mut best: Option<f64> = None;
    let bump = |c: f64, best: &mut Option<f64>| {
        *best = Some(best.map_or(c, |b: f64| b.max(c)));
    };
    for l in src.lines() {
        match lang {
            Lang::Rust => {
                if !(l.contains(tn) || l.contains("Self")) {
                    continue;
                }
                if l.contains("OnceLock") || l.contains("OnceCell") {
                    bump(0.95, &mut best);
                } else if l.contains("lazy_static") || l.contains("Lazy") {
                    bump(0.9, &mut best);
                } else if l.contains("thread_local") {
                    bump(0.85, &mut best);
                } else if l.contains("static mut") {
                    bump(0.85, &mut best);
                }
            }
            Lang::Ts => {
                let new_expr = format!("new {}", tn);
                if l.contains(&new_expr) && (l.contains("const ") || l.contains("static ")) {
                    bump(0.8, &mut best);
                } else if l.contains("static") && l.contains("instance") {
                    bump(0.75, &mut best);
                }
            }
            Lang::Other => {}
        }
    }
    best
}

/// True when the type has no *public* constructor (Rust: no public `new`/etc;
/// TS: an explicitly `private`/`protected` constructor). Weak alone — Singleton
/// detection requires this in conjunction with static storage + accessor.
fn detect_private_or_no_public_ctor(
    methods: &[&GraphNode],
    lang: Lang,
    sources: &HashMap<String, String>,
) -> Option<f64> {
    match lang {
        Lang::Rust => {
            let has_pub_ctor = methods
                .iter()
                .any(|m| is_ctor_name(&m.name, lang) && is_public_method(m, lang, sources));
            if has_pub_ctor {
                return None;
            }
            let has_priv_ctor = methods
                .iter()
                .any(|m| is_ctor_name(&m.name, lang) && !is_public_method(m, lang, sources));
            if has_priv_ctor { Some(0.85) } else { Some(0.6) }
        }
        Lang::Ts => {
            let ctor = methods.iter().find(|m| m.name == "constructor")?;
            let sig = sig_text(ctor, sources);
            if sig.contains("private") || sig.contains("protected") {
                Some(0.9)
            } else {
                None
            }
        }
        Lang::Other => None,
    }
}

/// True when the type exposes a static/associated accessor returning itself
/// (`fn instance() -> &'static Self`, `static getInstance(): T`).
fn detect_static_accessor_returns_self(
    ty: &GraphNode,
    methods: &[&GraphNode],
    lang: Lang,
    sources: &HashMap<String, String>,
) -> Option<f64> {
    let tn = ty.name.as_str();
    let mut best: Option<f64> = None;
    for m in methods {
        if !is_associated(m, lang, sources) {
            continue;
        }
        let hay = sig_text(m, sources);
        let returns_self =
            hay.contains("Self") || hay.contains(tn) || (lang == Lang::Ts && hay.contains("this"));
        if !returns_self {
            continue;
        }
        let c = if hay.contains("Self") || hay.contains(&format!("&'static {}", tn)) {
            0.9
        } else if hay.contains(&format!("&{}", tn)) || hay.contains(&format!("-> {}", tn)) {
            0.85
        } else if hay.contains(tn) {
            0.8
        } else {
            0.7
        };
        best = Some(best.map_or(c, |b: f64| b.max(c)));
    }
    best
}

#[derive(PartialEq)]
enum FieldKind {
    AbstractSingle,
    AbstractCollection,
    Concrete,
}

/// Split an identifier into lowercased words on snake_case `_`/`-` and camelCase
/// boundaries (`AppConfig` -> [app, config]; `Restorer` -> [restorer]).
fn split_identifier_words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if c == '_' || c == '-' {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
        } else if c.is_uppercase() && prev_lower {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            cur.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else {
            cur.push(c.to_ascii_lowercase());
            prev_lower = c.is_lowercase();
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// Exact method-name match.
fn name_is_exact(name: &str, set: &[&str]) -> bool {
    set.contains(&name)
}

/// Exact-or-prefix match (for factory verbs like `create_*`, `make_*`).
fn name_is_prefix(name: &str, set: &[&str]) -> bool {
    set.iter().any(|k| name == *k || name.starts_with(k))
}

/// Does the method return Self / the owning type (a chaining setter)?
fn method_returns_self(
    m: &GraphNode,
    ty: &GraphNode,
    lang: Lang,
    sources: &HashMap<String, String>,
) -> bool {
    let sig = sig_text(m, sources);
    match lang {
        Lang::Rust => {
            sig.contains("-> Self")
                || sig.contains("-> &mut Self")
                || sig.contains(&format!("-> {}", ty.name))
        }
        Lang::Ts => sig.contains(": this") || sig.contains(&format!(": {}", ty.name)),
        Lang::Other => false,
    }
}

/// Does the method return an abstraction (trait object / interface), not concrete self?
fn method_returns_abstract(m: &GraphNode, lang: Lang, sources: &HashMap<String, String>) -> bool {
    let sig = sig_text(m, sources);
    match lang {
        Lang::Rust => {
            sig.contains("Box<dyn ")
                || sig.contains("Rc<dyn ")
                || sig.contains("Arc<dyn ")
                || sig.contains("-> impl ")
        }
        Lang::Ts => {
            if let Some(idx) = sig.rfind("):") {
                let ret = sig[idx + 2..].trim().trim_end_matches('{').trim();
                !ret.is_empty()
                    && ret != "this"
                    && ret != "void"
                    && ret
                        .chars()
                        .next()
                        .map(|c| c.is_uppercase())
                        .unwrap_or(false)
            } else {
                false
            }
        }
        Lang::Other => false,
    }
}

/// TS heuristic: a field type that is a capitalised interface name.
fn ts_field_is_interface(ty_str: &str) -> bool {
    let t = ty_str.trim().trim_end_matches([',', ';']).trim();
    !t.is_empty()
        && t.chars().next().map(|c| c.is_uppercase()).unwrap_or(false)
        && !t.contains('<')
        && !t.ends_with("[]")
        && ![
            "String", "Number", "Boolean", "Date", "Object", "Array", "Error", "Function",
            "Symbol", "Set", "Map", "Promise", "RegExp",
        ]
        .contains(&t)
}

/// TS: a `Foo[]` array of a capitalised non-primitive (reads as abstract collection).
fn ts_collection_of_interface(ty_str: &str, lang: Lang) -> bool {
    if lang != Lang::Ts {
        return false;
    }
    let t = ty_str.trim().trim_end_matches([',', ';']).trim();
    if let Some(base) = t.strip_suffix("[]") {
        // accept `Foo[]` and generic `Foo<T>[]` of a capitalised non-primitive
        let name = base.split('<').next().unwrap_or(base).trim();
        return !name.is_empty()
            && name
                .chars()
                .next()
                .map(|c| c.is_uppercase())
                .unwrap_or(false)
            && !["String", "Number", "Boolean", "Date", "Object", "Array"].contains(&name);
    }
    false
}

/// Classify each declared field of the type by abstractness/collection-ness.
fn field_decls(
    ty: &GraphNode,
    sources: &HashMap<String, String>,
    lang: Lang,
) -> Vec<(String, FieldKind)> {
    let Some(src) = sources.get(&ty.file_path) else {
        return Vec::new();
    };
    let lines: Vec<&str> = src.lines().collect();
    if ty.end_line == 0 {
        return Vec::new();
    }
    let lo = ty.start_line;
    let hi = (ty.end_line + 1).min(lines.len());
    if lo >= hi {
        return Vec::new();
    }
    let mut out = Vec::new();
    for raw in &lines[lo..hi] {
        let l = raw.trim();
        if l.is_empty() || l.starts_with("//") || l.starts_with('*') || l.starts_with("/*") {
            continue;
        }
        let Some(colon) = l.find(':') else {
            continue;
        };
        // A method has parens BEFORE the colon (`foo(): T`); a field's TYPE may
        // contain parens (a `Fn(..)` callback) AFTER the colon — keep those.
        if l[..colon].contains('(') {
            continue;
        }
        let name = l[..colon]
            .split_whitespace()
            .last()
            .unwrap_or("")
            .trim_end_matches('?')
            .to_string();
        if name.is_empty() {
            continue;
        }
        let ty_str = &l[colon + 1..];
        let is_collection = ty_str.contains("Vec<")
            || ty_str.contains("Vec <")
            || ty_str.contains("[]")
            || ty_str.contains("Array<")
            || ty_str.contains("HashMap<")
            || ty_str.contains("Map<");
        let ts_iface =
            lang == Lang::Ts && ts_field_is_interface(ty_str) && !ts_is_concrete_class(ty_str, src);
        let is_abstract = ty_str.contains("dyn ")
            || ty_str.contains("dyn<")
            || ty_str.contains("impl ")
            || ts_iface;
        let kind = if is_abstract && is_collection {
            FieldKind::AbstractCollection
        } else if is_abstract {
            FieldKind::AbstractSingle
        } else if is_collection && ts_collection_of_interface(ty_str, lang) {
            FieldKind::AbstractCollection
        } else {
            FieldKind::Concrete
        };
        out.push((name, kind));
    }
    out
}

/// TS: is `ty_str` a type the file declares as a concrete (non-abstract) `class`?
/// A strategy field is an interface/abstract class; a concrete class is composition.
fn ts_is_concrete_class(ty_str: &str, src: &str) -> bool {
    let t = ty_str.trim().trim_end_matches([',', ';']).trim();
    src.contains(&format!("class {}", t))
        && !src.contains(&format!("interface {}", t))
        && !src.contains(&format!("abstract class {}", t))
}

/// Read a method's full source body (start_line is the parser's 0-based row).
fn method_body(m: &GraphNode, sources: &HashMap<String, String>) -> String {
    let Some(src) = sources.get(&m.file_path) else {
        return String::new();
    };
    let lines: Vec<&str> = src.lines().collect();
    if m.start_line >= lines.len() {
        return String::new();
    }
    let hi = (m.end_line + 1).min(lines.len());
    lines[m.start_line..hi].join("\n")
}

/// Does any method DELEGATE to one of the named fields — i.e. call a (behavioural)
/// method on `self.<n>` / `this.<n>`? Merely inspecting the field (`is_some`,
/// `as_ref`, `unwrap`, …) or storing it is NOT delegation (that's the difference
/// between a Strategy context and a type that just holds a trait object).
fn delegates_to(
    field_names: &[String],
    methods: &[&GraphNode],
    lang: Lang,
    sources: &HashMap<String, String>,
) -> bool {
    const INSPECT: &[&str] = &[
        "is_some",
        "is_none",
        "as_ref",
        "as_mut",
        "unwrap",
        "take",
        "clone",
        "is_empty",
        "len",
        "iter",
        "replace",
        "insert",
        "get_or_insert",
        "borrow",
        "borrow_mut",
        "lock",
    ];
    let prefix = if lang == Lang::Ts { "this." } else { "self." };
    methods.iter().any(|m| {
        let body = method_body(m, sources);
        field_names.iter().any(|n| {
            let pat = format!("{}{}.", prefix, n);
            body.match_indices(&pat).any(|(i, _)| {
                let after = &body[i + pat.len()..];
                let meth: String = after
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                !meth.is_empty() && !INSPECT.contains(&meth.as_str())
            })
        })
    })
}

/// Extract every v1 signal for every type-like node in the graph.
///
/// `edges` are `(source_id, target_id, relation)` triples (relation upper-cased,
/// e.g. `"HAS_METHOD"`, `"CALLS"`). `sources` maps `file_path` → full source so
/// body-level signals (static storage) can be detected. Pure and deterministic.
pub fn extract(
    nodes: &[GraphNode],
    edges: &[(String, String, String)],
    sources: &HashMap<String, String>,
) -> Vec<Signal> {
    let by_id: HashMap<&str, &GraphNode> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();

    // HAS_METHOD edges are keyed by the synthetic `<file>_class_<name>` source.
    let mut methods_by_class: HashMap<&str, Vec<&GraphNode>> = HashMap::new();
    for (s, t, r) in edges {
        if r == "HAS_METHOD" {
            if let Some(m) = by_id.get(t.as_str()) {
                methods_by_class.entry(s.as_str()).or_default().push(m);
            }
        }
    }

    let mut out = Vec::new();
    for ty in nodes.iter().filter(|n| is_type_like(&n.kind)) {
        let lang = lang_of(&ty.file_path);
        if lang == Lang::Other {
            continue;
        }
        let class_key = format!("{}_class_{}", slug(&ty.file_path), slug(&ty.name));
        let methods: Vec<&GraphNode> = methods_by_class
            .get(class_key.as_str())
            .cloned()
            .unwrap_or_default();

        // ---- structural counts (facts → confidence 1.0) ----
        push_count(&mut out, &ty.id, "method_count", methods.len());
        push_count(
            &mut out,
            &ty.id,
            "public_method_count",
            methods
                .iter()
                .filter(|m| is_public_method(m, lang, sources))
                .count(),
        );
        push_count(
            &mut out,
            &ty.id,
            "field_count",
            field_count(ty, sources, lang),
        );

        // ---- coupling: fan-in / fan-out / instantiation sites ----
        let mut members: HashSet<&str> = methods.iter().map(|m| m.id.as_str()).collect();
        members.insert(ty.id.as_str());
        members.insert(class_key.as_str());

        let mut fan_in = 0usize;
        let mut fan_out = 0usize;
        let mut inst_sources: HashSet<&str> = HashSet::new();
        for (s, t, r) in edges {
            if r != "CALLS" {
                continue;
            }
            let s_in = members.contains(s.as_str());
            let t_in = members.contains(t.as_str());
            if t_in && !s_in {
                fan_in += 1;
                if t.as_str() == ty.id.as_str() {
                    // direct construction of the type node (e.g. TS `new X()`)
                    inst_sources.insert(s.as_str());
                } else if let Some(tn) = by_id.get(t.as_str()) {
                    if is_ctor_name(&tn.name, lang) {
                        inst_sources.insert(s.as_str());
                    }
                }
            }
            if s_in && !t_in {
                fan_out += 1;
            }
        }
        push_count(&mut out, &ty.id, "fan_in", fan_in);
        push_count(&mut out, &ty.id, "fan_out", fan_out);
        push_count(
            &mut out,
            &ty.id,
            "instantiation_site_count",
            inst_sources.len(),
        );

        // ---- Singleton booleans (emitted only when they fire) ----
        if let Some(c) = detect_static_self_storage(ty, sources, lang) {
            push_bool(&mut out, &ty.id, "has_static_self_storage", c);
        }
        if let Some(c) = detect_private_or_no_public_ctor(&methods, lang, sources) {
            push_bool(&mut out, &ty.id, "private_or_no_public_ctor", c);
        }
        if let Some(c) = detect_static_accessor_returns_self(ty, &methods, lang, sources) {
            push_bool(&mut out, &ty.id, "static_accessor_returns_self", c);
        }

        // ---- M2 breadth signals ----
        if ty.name.ends_with("Builder") {
            push_bool(&mut out, &ty.id, "name_ends_builder", 1.0);
        }
        let self_returning = methods
            .iter()
            .filter(|m| method_returns_self(m, ty, lang, sources))
            .count();
        push_count(
            &mut out,
            &ty.id,
            "self_returning_method_count",
            self_returning,
        );
        if methods.iter().any(|m| {
            name_is_exact(&m.name, &["build", "finish", "done"])
                && !method_returns_self(m, ty, lang, sources)
        }) {
            push_bool(&mut out, &ty.id, "has_build_terminal", 1.0);
        }

        if ty.name.to_lowercase().contains("factory") {
            push_bool(&mut out, &ty.id, "name_contains_factory", 1.0);
        }

        // Consolidate-shared-state: a shared-resource-looking name (precision lever).
        {
            const SHARED_TERMS: &[&str] = &[
                "config",
                "settings",
                "client",
                "connection",
                "pool",
                "cache",
                "registry",
                "manager",
                "service",
                "store",
                "context",
                "container",
                "database",
            ];
            let words = split_identifier_words(&ty.name);
            if words.iter().any(|w| SHARED_TERMS.contains(&w.as_str())) {
                push_bool(&mut out, &ty.id, "name_is_shared_resource", 1.0);
            }
        }

        let factory_methods = methods
            .iter()
            .filter(|m| {
                name_is_prefix(&m.name, &["create", "make", "from", "new_", "of", "build_"])
                    && method_returns_abstract(m, lang, sources)
                    && !method_returns_self(m, ty, lang, sources)
            })
            .count();
        push_count(
            &mut out,
            &ty.id,
            "abstract_factory_method_count",
            factory_methods,
        );

        let decls = field_decls(ty, sources, lang);
        let abstract_names: Vec<String> = decls
            .iter()
            .filter(|(_, k)| *k == FieldKind::AbstractSingle)
            .map(|(n, _)| n.clone())
            .collect();
        if !abstract_names.is_empty() && delegates_to(&abstract_names, &methods, lang, sources) {
            push_bool(&mut out, &ty.id, "holds_abstract_field", 0.8);
        }
        if decls
            .iter()
            .any(|(_, k)| *k == FieldKind::AbstractCollection)
        {
            push_bool(&mut out, &ty.id, "holds_observer_collection", 0.85);
        }
        if methods.iter().any(|m| {
            name_is_exact(
                &m.name,
                &[
                    "subscribe",
                    "register",
                    "add_observer",
                    "add_listener",
                    "on",
                    "observe",
                    "addListener",
                    "addObserver",
                    "connect",
                ],
            )
        }) {
            push_bool(&mut out, &ty.id, "has_register_method", 1.0);
        }
        if methods.iter().any(|m| {
            name_is_exact(
                &m.name,
                &["notify", "emit", "publish", "fire", "broadcast", "dispatch"],
            )
        }) {
            push_bool(&mut out, &ty.id, "has_notify_method", 1.0);
        }
    }
    out
}

/// Persist extracted signals into `cg_signal` (bulk `:put`, chunked). Values are
/// slug/number/`"true"` so they nest safely in Cozo single-quoted literals.
pub fn store(cozo: &CozoStore, sigs: &[Signal]) -> anyhow::Result<()> {
    if sigs.is_empty() {
        return Ok(());
    }
    let literals: Vec<String> = sigs
        .iter()
        .map(|s| {
            format!(
                "['{}','{}','{}',{:.4},'{}']",
                s.node_id, s.signal, s.value, s.confidence, EXTRACTOR
            )
        })
        .collect();
    for chunk in literals.chunks(500) {
        let script = format!(
            "{{ ?[node_id, signal, value, confidence, extractor] <- [{}] \
             :put cg_signal {{node_id, signal => value, confidence, extractor}} }}",
            chunk.join(",")
        );
        cozo.run_mutable(&script)
            .map_err(|e| anyhow::anyhow!("cg_signal :put failed: {}", e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse a snippet through the REAL pipeline and return (nodes, edges, sources).
    fn graph_of(
        path: &str,
        code: &str,
    ) -> (
        Vec<GraphNode>,
        Vec<(String, String, String)>,
        HashMap<String, String>,
    ) {
        let mut parser = crate::parser::CodeParser::new();
        let result = parser.parse(std::path::Path::new(path), code).unwrap();
        let builder = crate::graph::GraphBuilder::new();
        let changes = builder.build(&result);
        let edges = changes
            .edges
            .iter()
            .map(|e| {
                (
                    e.source_id.clone(),
                    e.target_id.clone(),
                    e.relation.as_str().to_string(),
                )
            })
            .collect();
        let mut sources = HashMap::new();
        sources.insert(path.to_string(), code.to_string());
        (changes.nodes, edges, sources)
    }

    fn has(sigs: &[Signal], signal: &str) -> bool {
        sigs.iter().any(|s| s.signal == signal && s.value == "true")
    }
    fn conf(sigs: &[Signal], signal: &str) -> Option<f64> {
        sigs.iter()
            .find(|s| s.signal == signal)
            .map(|s| s.confidence)
    }
    fn count(sigs: &[Signal], signal: &str) -> Option<usize> {
        sigs.iter()
            .find(|s| s.signal == signal)
            .and_then(|s| s.value.parse().ok())
    }

    #[test]
    fn rust_oncelock_singleton_fires_all_three() {
        let code = r#"
pub struct Config {
    value: i32,
}

impl Config {
    fn new() -> Self {
        Config { value: 0 }
    }
    pub fn instance() -> &'static Config {
        static INSTANCE: std::sync::OnceLock<Config> = std::sync::OnceLock::new();
        INSTANCE.get_or_init(Config::new)
    }
    pub fn value(&self) -> i32 {
        self.value
    }
}
"#;
        let (nodes, edges, sources) = graph_of("src/config.rs", code);
        let sigs = extract(&nodes, &edges, &sources);
        assert!(
            has(&sigs, "has_static_self_storage"),
            "OnceLock<Config> should fire static storage"
        );
        assert!(
            has(&sigs, "private_or_no_public_ctor"),
            "private new() should fire no-public-ctor"
        );
        assert!(
            has(&sigs, "static_accessor_returns_self"),
            "instance()->&'static Config should fire accessor"
        );
        assert_eq!(conf(&sigs, "has_static_self_storage"), Some(0.95));
    }

    #[test]
    fn rust_public_ctor_struct_is_not_singleton() {
        // A normal config holder: public new(), no single-instance storage.
        let code = r#"
pub struct Settings {
    name: String,
}

impl Settings {
    pub fn new(name: String) -> Self {
        Settings { name }
    }
    pub fn name(&self) -> &str {
        &self.name
    }
}
"#;
        let (nodes, edges, sources) = graph_of("src/settings.rs", code);
        let sigs = extract(&nodes, &edges, &sources);
        assert!(
            !has(&sigs, "has_static_self_storage"),
            "no static storage expected"
        );
        assert!(
            conf(&sigs, "private_or_no_public_ctor").is_none(),
            "public new() means a public constructor exists → signal must NOT fire"
        );
    }

    #[test]
    fn ts_getinstance_singleton_fires_all_three() {
        let code = r#"
export class ConfigService {
    private static instance: ConfigService;
    private value: number = 0;

    private constructor() {}

    static getInstance(): ConfigService {
        if (!ConfigService.instance) {
            ConfigService.instance = new ConfigService();
        }
        return ConfigService.instance;
    }

    public getValue(): number {
        return this.value;
    }
}
"#;
        let (nodes, edges, sources) = graph_of("src/config.ts", code);
        let sigs = extract(&nodes, &edges, &sources);
        assert!(
            has(&sigs, "has_static_self_storage"),
            "static instance field should fire storage"
        );
        assert!(
            has(&sigs, "private_or_no_public_ctor"),
            "private constructor should fire"
        );
        assert!(
            has(&sigs, "static_accessor_returns_self"),
            "static getInstance(): ConfigService should fire"
        );
    }

    #[test]
    fn builder_signals_fire() {
        let code = r#"
pub struct FooBuilder { name: String }
impl FooBuilder {
    pub fn name(mut self, n: String) -> Self { self.name = n; self }
    pub fn size(mut self, s: i32) -> Self { self }
    pub fn build(self) -> Foo { Foo {} }
}
pub struct Foo {}
"#;
        let (nodes, edges, sources) = graph_of("src/b.rs", code);
        let sigs = extract(&nodes, &edges, &sources);
        assert!(
            sigs.iter()
                .any(|s| s.signal == "name_ends_builder" && s.value == "true")
        );
        assert!(
            sigs.iter()
                .any(|s| s.signal == "has_build_terminal" && s.value == "true")
        );
        assert!(count(&sigs, "self_returning_method_count").unwrap_or(0) >= 2);
    }

    #[test]
    fn observer_and_strategy_field_signals_disambiguate() {
        let observer = r#"
pub struct Bus { listeners: Vec<Box<dyn Listener>> }
impl Bus {
    pub fn subscribe(&mut self, l: Box<dyn Listener>) { self.listeners.push(l); }
    pub fn notify(&self) { for l in &self.listeners { l.on(); } }
}
pub trait Listener { fn on(&self); }
"#;
        let (n, e, s) = graph_of("src/o.rs", observer);
        let sigs = extract(&n, &e, &s);
        assert!(
            sigs.iter()
                .any(|x| x.signal == "holds_observer_collection" && x.value == "true")
        );
        assert!(
            sigs.iter()
                .any(|x| x.signal == "has_register_method" && x.value == "true")
        );
        assert!(
            sigs.iter()
                .any(|x| x.signal == "has_notify_method" && x.value == "true")
        );
        let strategy = r#"
pub struct Ctx { strat: Box<dyn Strat> }
impl Ctx { pub fn run(&self) { self.strat.go(); } }
pub trait Strat { fn go(&self); }
"#;
        let (n2, e2, s2) = graph_of("src/s.rs", strategy);
        let sigs2 = extract(&n2, &e2, &s2);
        assert!(
            sigs2
                .iter()
                .any(|x| x.signal == "holds_abstract_field" && x.value == "true")
        );
        assert!(
            !sigs2
                .iter()
                .any(|x| x.signal == "holds_observer_collection")
        );
    }

    #[test]
    fn factory_signal_requires_abstract_return() {
        let code = r#"
pub struct ShapeFactory {}
impl ShapeFactory {
    pub fn create(kind: i32) -> Box<dyn Shape> { Box::new(Circle {}) }
}
pub trait Shape {}
pub struct Circle {}
"#;
        let (n, e, s) = graph_of("src/f.rs", code);
        let sigs = extract(&n, &e, &s);
        assert!(
            sigs.iter()
                .any(|x| x.signal == "name_contains_factory" && x.value == "true")
        );
        assert!(count(&sigs, "abstract_factory_method_count").unwrap_or(0) >= 1);
    }

    #[test]
    fn shared_resource_name_signal_fires() {
        let yes = r#"
pub struct AppConfig { host: String, port: u16 }
impl AppConfig { pub fn new() -> Self { AppConfig { host: String::new(), port: 0 } } }
"#;
        let (n, e, s) = graph_of("src/c.rs", yes);
        let sigs = extract(&n, &e, &s);
        assert!(
            sigs.iter()
                .any(|x| x.signal == "name_is_shared_resource" && x.value == "true")
        );

        let no = r#"
pub struct Point { x: i32, y: i32 }
impl Point { pub fn new() -> Self { Point { x: 0, y: 0 } } }
"#;
        let (n2, e2, s2) = graph_of("src/p.rs", no);
        let sigs2 = extract(&n2, &e2, &s2);
        assert!(!sigs2.iter().any(|x| x.signal == "name_is_shared_resource"));

        // word-boundary: "Restorer" contains the substring "store" but not as a WORD.
        let restorer = r#"
pub struct Restorer { target: String, state: u32 }
impl Restorer { pub fn new() -> Self { Restorer { target: String::new(), state: 0 } } }
"#;
        let (n3, e3, s3) = graph_of("src/r.rs", restorer);
        let sigs3 = extract(&n3, &e3, &s3);
        assert!(!sigs3.iter().any(|x| x.signal == "name_is_shared_resource"));
    }

    #[test]
    fn counts_are_emitted_for_types() {
        let code = r#"
pub struct Widget {
    a: i32,
    b: i32,
}

impl Widget {
    pub fn one(&self) {}
    pub fn two(&self) {}
    fn three(&self) {}
}
"#;
        let (nodes, edges, sources) = graph_of("src/widget.rs", code);
        let sigs = extract(&nodes, &edges, &sources);
        assert_eq!(count(&sigs, "method_count"), Some(3), "three impl methods");
        assert_eq!(count(&sigs, "public_method_count"), Some(2), "two are pub");
        assert!(
            count(&sigs, "field_count").unwrap_or(0) >= 2,
            "two struct fields"
        );
        assert!(conf(&sigs, "method_count").is_some());
    }
}
