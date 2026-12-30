//! Intra-procedural data-flow (def-use) resolver — the "smart graph" layer.
//!
//! Within a single function body we track variable *definitions* (parameters
//! and assignment left-hand sides) and every subsequent *use* of that name,
//! producing a def→use pair per (variable, def-line, use-line). This is a
//! reaching-definition approximation: each use links to the most recent
//! preceding definition of the same name in source order.
//!
//! ## Data-driven, per-language design
//!
//! The walk is generic. Each language contributes a [`LangSpec`] describing the
//! handful of tree-sitter node kinds that matter — which nodes open a new
//! function scope, which introduce a binding, which hold parameters, what the
//! identifier node is called, and which nodes are member/attribute accesses
//! (where only the base object is a variable use). A generic reaching-def walk
//! (`resolve_one_function`) drives entirely off that spec, so adding a language
//! is a matter of filling in one `LangSpec`, not writing a new walker.
//!
//! Node kinds were verified **empirically** against each grammar (see the
//! `probe`-style dumps that guided this file), never guessed.
//!
//! ## Conservative by construction
//!
//! The rule is: *a missing edge is fine, a wrong edge is not.* Anything the
//! generic walk can't classify as a clean binding is treated as a *use* (or
//! skipped), never invented as a definition — so type names, member targets and
//! unusual patterns don't fabricate false def-use edges. Languages we can't
//! model reliably return `None` from [`spec_for`] and emit nothing.

use crate::config::Language;
use crate::graph::{EdgeRelation, GraphBuilder, GraphEdge, GraphNode};
use crate::parser::{ElementKind, ParseResult};
use std::collections::HashSet;
use tree_sitter::Node;

/// A single intra-procedural def→use dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefUse {
    /// Enclosing function name.
    pub function: String,
    /// The variable that flows from the definition to the use.
    pub variable: String,
    /// 1-indexed line of the definition (assignment LHS / parameter).
    pub def_line: usize,
    /// 1-indexed line of the use.
    pub use_line: usize,
}

// Internal ordered record: (name, 1-indexed line, monotonic sequence).
type Site = (String, usize, usize);

/// Per-language description that drives the generic reaching-def walk.
///
/// The five core fields are the language "shape"; the remaining fields are
/// documented extensions that capture the small amount of per-grammar field
/// naming variance (LHS/RHS field names, loop nodes, keyword-argument nodes).
#[derive(Debug, Clone, Copy)]
pub struct LangSpec {
    /// Node kinds that open a new function/closure scope. The walk never
    /// descends into a *nested* one, so its locals don't bleed outward.
    pub function_nodes: &'static [&'static str],
    /// Assignment/declaration node kinds that introduce a binding (RHS is read,
    /// LHS is bound). Loop bindings live in `for_nodes` instead.
    pub binding_nodes: &'static [&'static str],
    /// Node kinds that hold a function's formal parameters.
    pub param_container_nodes: &'static [&'static str],
    /// The plain identifier node kind for this grammar (e.g. `identifier`,
    /// `variable_name` for PHP).
    pub identifier_node: &'static str,
    /// Member/attribute access node kinds — only the base object is a variable
    /// use; the member name is not a local.
    pub field_expr_nodes: &'static [&'static str],

    // ── extensions (documented) ───────────────────────────────────────────
    /// Loop node kinds that bind a loop variable and then execute a body
    /// (`for … in`, `for … of`, `foreach`, range-for). Handled specially so the
    /// loop variable is a def and the iterable a use, then the body is walked.
    pub for_nodes: &'static [&'static str],
    /// Candidate field names for a binding's *target* (LHS), tried in order.
    pub lhs_fields: &'static [&'static str],
    /// Candidate field names for a binding's *value* (RHS), tried in order.
    /// When none match, every non-target child is treated as a use.
    pub rhs_fields: &'static [&'static str],
    /// Nodes where only the `value` field is a use — the other child is a
    /// keyword/label, not a variable (Python `keyword_argument`).
    pub kwarg_value_nodes: &'static [&'static str],
}

/// Field names that name the *bound* identifier of a parameter across grammars.
const PARAM_NAME_FIELDS: &[&str] = &["name", "pattern", "declarator"];

/// Container/pattern node kinds whose children are themselves binding targets
/// (tuple/list destructuring, expression lists).
const DESTRUCTURE_NODES: &[&str] = &[
    "tuple_pattern",
    "pattern_list",
    "list_pattern",
    "tuple",
    "list",
    "expression_list",
    "array_pattern",
    "object_pattern",
    "identifier_list",
    "variable_list", // Lua assignment target list
    "pattern",       // Swift `let`/`var` and `for` bind through a `pattern` wrapper
];

// ── Language specs ────────────────────────────────────────────────────────

const PYTHON: LangSpec = LangSpec {
    function_nodes: &["function_definition", "lambda"],
    binding_nodes: &["assignment", "augmented_assignment"],
    param_container_nodes: &["parameters", "lambda_parameters"],
    identifier_node: "identifier",
    field_expr_nodes: &["attribute"],
    for_nodes: &["for_statement"],
    lhs_fields: &["left"],
    rhs_fields: &["right"],
    kwarg_value_nodes: &["keyword_argument"],
};

// Shared by JavaScript, TypeScript and TSX (TS/TSX are supersets of JS for the
// node kinds that matter here).
const JS_TS: LangSpec = LangSpec {
    function_nodes: &[
        "function_declaration",
        "function_expression",
        "function",
        "arrow_function",
        "method_definition",
        "generator_function",
        "generator_function_declaration",
    ],
    binding_nodes: &[
        "variable_declarator",
        "assignment_expression",
        "augmented_assignment_expression",
    ],
    param_container_nodes: &["formal_parameters"],
    identifier_node: "identifier",
    field_expr_nodes: &["member_expression"],
    for_nodes: &["for_in_statement"],
    lhs_fields: &["name", "left"],
    rhs_fields: &["value", "right"],
    kwarg_value_nodes: &[],
};

const RUST: LangSpec = LangSpec {
    function_nodes: &["function_item", "closure_expression"],
    binding_nodes: &[
        "let_declaration",
        "assignment_expression",
        "compound_assignment_expr",
    ],
    param_container_nodes: &["parameters", "closure_parameters"],
    identifier_node: "identifier",
    field_expr_nodes: &["field_expression"],
    for_nodes: &["for_expression"],
    lhs_fields: &["pattern", "left"],
    rhs_fields: &["value", "right"],
    kwarg_value_nodes: &[],
};

const GO: LangSpec = LangSpec {
    function_nodes: &["function_declaration", "method_declaration", "func_literal"],
    // range_clause is a binding with no body of its own (the `for` body is a
    // sibling), so it belongs here, not in for_nodes.
    binding_nodes: &[
        "short_var_declaration",
        "var_spec",
        "const_spec",
        "assignment_statement",
        "range_clause",
    ],
    param_container_nodes: &["parameter_list"],
    identifier_node: "identifier",
    field_expr_nodes: &["selector_expression"],
    for_nodes: &[],
    lhs_fields: &["left", "name"],
    rhs_fields: &["right", "value"],
    kwarg_value_nodes: &[],
};

const JAVA: LangSpec = LangSpec {
    function_nodes: &[
        "method_declaration",
        "constructor_declaration",
        "lambda_expression",
    ],
    binding_nodes: &["variable_declarator", "assignment_expression"],
    param_container_nodes: &["formal_parameters"],
    identifier_node: "identifier",
    field_expr_nodes: &["field_access"],
    for_nodes: &["enhanced_for_statement"],
    lhs_fields: &["name", "left"],
    rhs_fields: &["value", "right"],
    kwarg_value_nodes: &[],
};

const CSHARP: LangSpec = LangSpec {
    function_nodes: &[
        "method_declaration",
        "constructor_declaration",
        "local_function_statement",
        "lambda_expression",
    ],
    binding_nodes: &["variable_declarator", "assignment_expression"],
    param_container_nodes: &["parameter_list"],
    identifier_node: "identifier",
    field_expr_nodes: &["member_access_expression"],
    for_nodes: &["foreach_statement"],
    lhs_fields: &["name", "left"],
    // C# `variable_declarator` has an *unnamed* value child; the walk falls back
    // to "every non-target child is a use", so an empty match here is fine.
    rhs_fields: &["value", "right"],
    kwarg_value_nodes: &[],
};

const RUBY: LangSpec = LangSpec {
    function_nodes: &["method", "singleton_method"],
    binding_nodes: &["assignment", "operator_assignment"],
    param_container_nodes: &["method_parameters"],
    identifier_node: "identifier",
    field_expr_nodes: &[],
    // `for i in items` — the `for` node fields are pattern/value/body. The extra
    // pattern/value fallbacks below don't affect assignments (left/right win first).
    for_nodes: &["for"],
    lhs_fields: &["left", "pattern"],
    rhs_fields: &["right", "value"],
    kwarg_value_nodes: &[],
};

const PHP: LangSpec = LangSpec {
    function_nodes: &[
        "function_definition",
        "method_declaration",
        "anonymous_function",
        "arrow_function",
    ],
    binding_nodes: &["assignment_expression", "augmented_assignment_expression"],
    param_container_nodes: &["formal_parameters"],
    identifier_node: "variable_name",
    field_expr_nodes: &["member_access_expression"],
    for_nodes: &["foreach_statement"],
    lhs_fields: &["left"],
    rhs_fields: &["right", "value"],
    kwarg_value_nodes: &[],
};

const C: LangSpec = LangSpec {
    function_nodes: &["function_definition"],
    binding_nodes: &["init_declarator", "assignment_expression"],
    param_container_nodes: &["parameter_list"],
    identifier_node: "identifier",
    field_expr_nodes: &["field_expression"],
    for_nodes: &[],
    lhs_fields: &["declarator", "left"],
    rhs_fields: &["value", "right"],
    kwarg_value_nodes: &[],
};

const CPP: LangSpec = LangSpec {
    function_nodes: &["function_definition", "lambda_expression"],
    binding_nodes: &["init_declarator", "assignment_expression"],
    param_container_nodes: &["parameter_list"],
    identifier_node: "identifier",
    field_expr_nodes: &["field_expression"],
    for_nodes: &["for_range_loop"],
    lhs_fields: &["declarator", "left"],
    rhs_fields: &["value", "right"],
    kwarg_value_nodes: &[],
};

// Bash — functions take no named parameters ($1/$2 are positional expansions),
// so there is no param container. `variable_name` is both the assignment target
// and the identifier inside a `$var` expansion, so def and use share one kind.
const BASH: LangSpec = LangSpec {
    function_nodes: &["function_definition"],
    binding_nodes: &["variable_assignment"],
    param_container_nodes: &[],
    identifier_node: "variable_name",
    field_expr_nodes: &[],
    for_nodes: &["for_statement"],
    lhs_fields: &["name", "variable"],
    rhs_fields: &["value"],
    kwarg_value_nodes: &[],
};

const DART: LangSpec = LangSpec {
    function_nodes: &[
        "function_declaration",
        "function_expression",
        "method_signature",
    ],
    binding_nodes: &["initialized_variable_definition", "assignment_expression"],
    param_container_nodes: &["formal_parameter_list"],
    identifier_node: "identifier",
    field_expr_nodes: &["member_expression"],
    for_nodes: &["for_statement"],
    lhs_fields: &["name", "left"],
    rhs_fields: &["value", "right"],
    kwarg_value_nodes: &[],
};

const SCALA: LangSpec = LangSpec {
    function_nodes: &["function_definition", "lambda_expression"],
    binding_nodes: &["val_definition", "var_definition", "assignment_expression"],
    param_container_nodes: &["parameters"],
    identifier_node: "identifier",
    field_expr_nodes: &["field_expression"],
    // for-comprehensions bind via nested `enumerator` nodes (no lhs/rhs field);
    // left as a gap rather than risk a wrong edge.
    for_nodes: &[],
    lhs_fields: &["pattern", "left"],
    rhs_fields: &["value", "right"],
    kwarg_value_nodes: &[],
};

// Zig `variable_declaration` names its target and value as *unnamed* children, so
// there is no lhs/rhs field — the generic positional fallback in `handle_binding`
// takes the first named child as the target. `for (x) |i|` payload loops bind via
// a `payload` node (no field); left as a gap.
const ZIG: LangSpec = LangSpec {
    function_nodes: &["function_declaration"],
    binding_nodes: &["variable_declaration"],
    param_container_nodes: &["parameters"],
    identifier_node: "identifier",
    field_expr_nodes: &["field_expression"],
    for_nodes: &[],
    lhs_fields: &[],
    rhs_fields: &[],
    kwarg_value_nodes: &[],
};

// Lua `assignment_statement` (both bare and wrapped in `local … = …`) lists its
// target `variable_list` and value `expression_list` as unnamed children, so the
// positional fallback applies; `variable_list` is a destructure container so its
// identifiers bind. Generic-for (`for k in pairs(t)`) binds via `for_generic_clause`
// (no field); left as a gap.
const LUA: LangSpec = LangSpec {
    function_nodes: &["function_declaration", "function_definition"],
    binding_nodes: &["assignment_statement"],
    param_container_nodes: &["parameters"],
    identifier_node: "identifier",
    field_expr_nodes: &["dot_index_expression"],
    for_nodes: &[],
    lhs_fields: &[],
    rhs_fields: &[],
    kwarg_value_nodes: &[],
};

// Swift binds `let`/`var` and `for` items through a `pattern` wrapper (added to
// `DESTRUCTURE_NODES`), so the target's `simple_identifier` is reached. Parameters
// are direct `parameter` children of the function (no container), so `parameter`
// itself is the "container". Member access is `navigation_expression` (base is the
// first named child; the `.member` suffix is ignored).
const SWIFT: LangSpec = LangSpec {
    function_nodes: &["function_declaration"],
    binding_nodes: &["property_declaration"],
    param_container_nodes: &["parameter"],
    identifier_node: "simple_identifier",
    field_expr_nodes: &["navigation_expression"],
    for_nodes: &["for_statement"],
    lhs_fields: &["name", "item"],
    rhs_fields: &["value", "collection"],
    kwarg_value_nodes: &[],
};

/// The [`LangSpec`] for a language, or `None` when data-flow is not (yet)
/// modelled for it. `None` languages emit nothing — never a wrong edge.
pub fn spec_for(lang: Language) -> Option<LangSpec> {
    match lang {
        Language::Python => Some(PYTHON),
        Language::JavaScript | Language::TypeScript | Language::Tsx => Some(JS_TS),
        Language::Rust => Some(RUST),
        Language::Go => Some(GO),
        Language::Java => Some(JAVA),
        Language::CSharp => Some(CSHARP),
        Language::Ruby => Some(RUBY),
        Language::Php => Some(PHP),
        Language::C => Some(C),
        Language::Cpp => Some(CPP),
        Language::Bash => Some(BASH),
        Language::Dart => Some(DART),
        Language::Scala => Some(SCALA),
        Language::Zig => Some(ZIG),
        Language::Lua => Some(LUA),
        Language::Swift => Some(SWIFT),
        // Not modelled — and deliberately so:
        //   Haskell — pure functional: no assignment statements and no function
        //     `body` field; bindings are `let`/`where` equations that need a
        //     different (equation-oriented) model.
        //   Elixir  — `def` is a macro `call`, not a function-scope node, so there
        //     is nothing for the generic walker to anchor a scope on.
        //   Julia   — the function node exposes no `body` field (statements are
        //     direct children) and params share the `argument_list` kind with call
        //     sites, so params can't be told apart from arguments safely.
        //   Astro   — no `tree-sitter-astro` grammar; `.astro` files embed JS/TS.
        // Each stays `None` so it emits nothing rather than a wrong edge.
        _ => None,
    }
}

/// The tree-sitter grammar handle for a modelled language.
fn ts_language(lang: Language) -> Option<tree_sitter::Language> {
    Some(match lang {
        Language::Python => tree_sitter_python::LANGUAGE.into(),
        Language::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        Language::Rust => tree_sitter_rust::LANGUAGE.into(),
        Language::Go => tree_sitter_go::LANGUAGE.into(),
        Language::Java => tree_sitter_java::LANGUAGE.into(),
        Language::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
        Language::Ruby => tree_sitter_ruby::LANGUAGE.into(),
        Language::Php => tree_sitter_php::LANGUAGE_PHP.into(),
        Language::C => tree_sitter_c::LANGUAGE.into(),
        Language::Cpp => tree_sitter_cpp::LANGUAGE.into(),
        Language::Bash => tree_sitter_bash::LANGUAGE.into(),
        Language::Julia => tree_sitter_julia::LANGUAGE.into(),
        Language::Swift => tree_sitter_swift::LANGUAGE.into(),
        Language::Lua => tree_sitter_lua::LANGUAGE.into(),
        Language::Dart => tree_sitter_dart::LANGUAGE.into(),
        Language::Scala => tree_sitter_scala::LANGUAGE.into(),
        Language::Zig => tree_sitter_zig::LANGUAGE.into(),
        _ => return None,
    })
}

/// Map a file path to its language via the shared extension detector.
fn detect_language(file_path: &str) -> Language {
    let ext = file_path
        .rsplit('.')
        .next()
        .filter(|e| !e.contains('/') && !e.contains('\\'))
        .unwrap_or("");
    Language::from_extension(ext)
}

// ── Public generic entry points ───────────────────────────────────────────

/// Resolve def-use pairs for every function in `source`, for `lang`.
pub fn resolve_defuse(source: &str, lang: Language) -> Vec<DefUse> {
    resolve_impl(source, lang, None)
}

/// Resolve def-use pairs only for functions named `function`, for `lang`.
pub fn resolve_named(source: &str, function: &str, lang: Language) -> Vec<DefUse> {
    resolve_impl(source, lang, Some(function))
}

/// Back-compat Python entry point (whole-file). Used by tests and callers that
/// already know the source is Python.
#[allow(dead_code)]
pub fn resolve_python_defuse(source: &str) -> Vec<DefUse> {
    resolve_defuse(source, Language::Python)
}

/// Back-compat Python entry point (single named function).
#[allow(dead_code)]
pub fn resolve_python_defuse_named(source: &str, function: &str) -> Vec<DefUse> {
    resolve_named(source, function, Language::Python)
}

fn resolve_impl(source: &str, lang: Language, only: Option<&str>) -> Vec<DefUse> {
    let spec = match spec_for(lang) {
        Some(s) => s,
        None => return Vec::new(),
    };
    let ts_lang = match ts_language(lang) {
        Some(l) => l,
        None => return Vec::new(),
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&ts_lang).is_err() {
        return Vec::new();
    }
    let tree = match parser.parse(source, None) {
        Some(t) => t,
        None => return Vec::new(),
    };
    let src = source.as_bytes();

    let mut fns: Vec<Node> = Vec::new();
    collect_fn_defs(tree.root_node(), &spec, &mut fns);

    let mut out: Vec<DefUse> = Vec::new();
    for fnode in fns {
        let name = function_name(&fnode, &spec, src);
        if let Some(want) = only {
            if name != want {
                continue;
            }
        }
        out.extend(resolve_one_function(&fnode, &name, src, &spec));
    }
    out
}

/// Recursively gather every function-scope node.
fn collect_fn_defs<'a>(node: Node<'a>, spec: &LangSpec, acc: &mut Vec<Node<'a>>) {
    if spec.function_nodes.contains(&node.kind()) {
        acc.push(node);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_fn_defs(child, spec, acc);
    }
}

/// The declared name of a function node. Uses the `name` field when present;
/// falls back to the first identifier inside the `declarator` (C/C++).
fn function_name(node: &Node, spec: &LangSpec, src: &[u8]) -> String {
    if let Some(n) = node.child_by_field_name("name") {
        return n.utf8_text(src).unwrap_or("").to_string();
    }
    if let Some(d) = node.child_by_field_name("declarator") {
        if let Some(id) = first_identifier(&d, spec) {
            return id.utf8_text(src).unwrap_or("").to_string();
        }
    }
    String::new()
}

fn first_identifier<'a>(node: &Node<'a>, spec: &LangSpec) -> Option<Node<'a>> {
    if node.kind() == spec.identifier_node {
        return Some(*node);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(found) = first_identifier(&child, spec) {
            return Some(found);
        }
    }
    None
}

/// Resolve def-use pairs for one function body.
fn resolve_one_function(fnode: &Node, name: &str, src: &[u8], spec: &LangSpec) -> Vec<DefUse> {
    let mut defs: Vec<Site> = Vec::new();
    let mut uses: Vec<Site> = Vec::new();
    let mut seq: usize = 0;

    let header_line = fnode.start_position().row + 1;
    let body = fnode.child_by_field_name("body");

    // Parameters are definitions live from the function header line.
    let mut containers: Vec<Node> = Vec::new();
    find_param_containers(fnode, spec, body.as_ref(), &mut containers);
    for c in &containers {
        collect_params(c, spec, header_line, &mut defs, &mut seq, src);
    }

    // Walk the body in source order, classifying identifiers as def or use.
    if let Some(b) = body {
        walk(&b, spec, &mut defs, &mut uses, &mut seq, src);
    }

    link_reaching_defs(name, &defs, &uses)
}

/// Link each use to the most recent preceding definition of the same name.
fn link_reaching_defs(name: &str, defs: &[Site], uses: &[Site]) -> Vec<DefUse> {
    let mut out: Vec<DefUse> = Vec::new();
    for (uname, uline, useq) in uses {
        let mut best: Option<&Site> = None;
        for d in defs {
            if &d.0 == uname && d.2 < *useq {
                match best {
                    Some(b) if b.2 >= d.2 => {}
                    _ => best = Some(d),
                }
            }
        }
        if let Some((_, dline, _)) = best {
            let edge = DefUse {
                function: name.to_string(),
                variable: uname.clone(),
                def_line: *dline,
                use_line: *uline,
            };
            if !out.contains(&edge) {
                out.push(edge);
            }
        }
    }
    out
}

/// Find parameter containers within a function node, without descending into its
/// body or any nested function scope (so closures' params stay separate).
fn find_param_containers<'a>(
    node: &Node<'a>,
    spec: &LangSpec,
    body: Option<&Node<'a>>,
    out: &mut Vec<Node<'a>>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(b) = body {
            if child.id() == b.id() {
                continue;
            }
        }
        if spec.function_nodes.contains(&child.kind()) {
            continue;
        }
        if spec.param_container_nodes.contains(&child.kind()) {
            out.push(child);
            continue; // don't descend into a found container
        }
        find_param_containers(&child, spec, body, out);
    }
}

/// Extract parameter definitions (bound at the header line).
fn collect_params(
    container: &Node,
    spec: &LangSpec,
    header_line: usize,
    defs: &mut Vec<Site>,
    seq: &mut usize,
    src: &[u8],
) {
    let mut cursor = container.walk();
    for param in container.named_children(&mut cursor) {
        if param.kind() == spec.identifier_node {
            if let Ok(t) = param.utf8_text(src) {
                defs.push((t.to_string(), header_line, *seq));
                *seq += 1;
            }
            continue;
        }
        // Otherwise take the identifier(s) under the parameter's name/pattern
        // field, ignoring type annotations and default-value expressions.
        let mut pc = param.walk();
        for (i, child) in param.children(&mut pc).enumerate() {
            if let Some(fname) = param.field_name_for_child(i as u32) {
                if PARAM_NAME_FIELDS.contains(&fname) {
                    collect_def_idents(&child, spec, header_line, defs, seq, src);
                }
            }
        }
    }
}

/// Push identifiers under a binding-target subtree as definitions at `line`.
/// Only simple identifiers and destructuring containers bind; anything else is
/// conservatively skipped (no fabricated def).
fn collect_def_idents(
    node: &Node,
    spec: &LangSpec,
    line: usize,
    defs: &mut Vec<Site>,
    seq: &mut usize,
    src: &[u8],
) {
    if node.kind() == spec.identifier_node {
        if let Ok(t) = node.utf8_text(src) {
            defs.push((t.to_string(), line, *seq));
            *seq += 1;
        }
        return;
    }
    if DESTRUCTURE_NODES.contains(&node.kind()) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            collect_def_idents(&child, spec, line, defs, seq, src);
        }
    }
}

/// First present field among `fields`.
fn first_field<'a>(node: &Node<'a>, fields: &[&str]) -> Option<Node<'a>> {
    for f in fields {
        if let Some(c) = node.child_by_field_name(f) {
            return Some(c);
        }
    }
    None
}

/// Scoped recursive walk. Definitions land in `defs`, uses in `uses`, each
/// stamped with a monotonic `seq` so a use evaluated before a same-line
/// redefinition still links to the earlier definition.
fn walk(
    node: &Node,
    spec: &LangSpec,
    defs: &mut Vec<Site>,
    uses: &mut Vec<Site>,
    seq: &mut usize,
    src: &[u8],
) {
    let kind = node.kind();

    // Nested functions/closures are separate scopes — resolved on their own.
    if spec.function_nodes.contains(&kind) {
        return;
    }

    if spec.for_nodes.contains(&kind) {
        handle_for(node, spec, defs, uses, seq, src);
        return;
    }

    if spec.binding_nodes.contains(&kind) {
        handle_binding(node, spec, defs, uses, seq, src);
        return;
    }

    // Keyword argument `name=value`: only the value is a use.
    if spec.kwarg_value_nodes.contains(&kind) {
        if let Some(v) = node.child_by_field_name("value") {
            walk(&v, spec, defs, uses, seq, src);
        }
        return;
    }

    // Member/attribute access: only the base object is a use.
    if spec.field_expr_nodes.contains(&kind) {
        if let Some(obj) = node.named_child(0) {
            walk(&obj, spec, defs, uses, seq, src);
        }
        return;
    }

    if kind == spec.identifier_node {
        if let Ok(t) = node.utf8_text(src) {
            uses.push((t.to_string(), node.start_position().row + 1, *seq));
            *seq += 1;
        }
        return;
    }

    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk(&child, spec, defs, uses, seq, src);
    }
}

/// Assignment/declaration: read the RHS (uses see the *old* defs), then bind the
/// LHS (a new def). Augmented forms (`x += y`) also read the LHS first.
fn handle_binding(
    node: &Node,
    spec: &LangSpec,
    defs: &mut Vec<Site>,
    uses: &mut Vec<Site>,
    seq: &mut usize,
    src: &[u8],
) {
    let kind = node.kind();
    let is_aug =
        kind.contains("augmented") || kind.contains("compound") || kind == "operator_assignment";

    let lhs = first_field(node, spec.lhs_fields);
    let rhs = first_field(node, spec.rhs_fields);

    // Field-less binding (e.g. Zig `variable_declaration`, Lua `assignment_statement`):
    // no LHS/RHS field name matched at all. Fall back to *position* — the first named
    // child is the target, the rest are values. Values are read (uses) before the
    // target is bound, preserving reaching-def order. This branch only fires when the
    // spec's field names find nothing, so it never alters a modelled language's result.
    if lhs.is_none() && rhs.is_none() && !is_aug {
        let mut cursor = node.walk();
        let children: Vec<Node> = node.named_children(&mut cursor).collect();
        if let Some((target, values)) = children.split_first() {
            for v in values {
                walk(v, spec, defs, uses, seq, src);
            }
            collect_targets(target, spec, defs, uses, seq, src);
        }
        return;
    }

    // `x += …` reads the old x before rebinding.
    if is_aug {
        if let Some(l) = &lhs {
            if l.kind() == spec.identifier_node {
                if let Ok(t) = l.utf8_text(src) {
                    uses.push((t.to_string(), l.start_position().row + 1, *seq));
                    *seq += 1;
                }
            }
        }
    }

    match &rhs {
        Some(r) => walk(r, spec, defs, uses, seq, src),
        None => {
            // The value has no field name (e.g. C# variable_declarator). Treat
            // every non-target child as a use.
            let lhs_id = lhs.as_ref().map(|n| n.id());
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if Some(child.id()) == lhs_id {
                    continue;
                }
                walk(&child, spec, defs, uses, seq, src);
            }
        }
    }

    if let Some(l) = &lhs {
        collect_targets(l, spec, defs, uses, seq, src);
    }
}

/// Loop binding: read the iterable (use), bind the loop variable (def), then
/// walk the body.
fn handle_for(
    node: &Node,
    spec: &LangSpec,
    defs: &mut Vec<Site>,
    uses: &mut Vec<Site>,
    seq: &mut usize,
    src: &[u8],
) {
    let lhs = first_field(node, spec.lhs_fields);
    let rhs = first_field(node, spec.rhs_fields);

    if let Some(r) = &rhs {
        walk(r, spec, defs, uses, seq, src);
    }
    if let Some(l) = &lhs {
        collect_targets(l, spec, defs, uses, seq, src);
    }

    if let Some(b) = node.child_by_field_name("body") {
        walk(&b, spec, defs, uses, seq, src);
    } else {
        let skip: Vec<usize> = [lhs.as_ref(), rhs.as_ref()]
            .iter()
            .filter_map(|n| n.map(|x| x.id()))
            .collect();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if skip.contains(&child.id()) {
                continue;
            }
            walk(&child, spec, defs, uses, seq, src);
        }
    }
}

/// Record definition targets from an assignment/for LHS. Simple identifiers and
/// destructuring bind new names; member/subscript targets (`self.x`, `a[i]`) are
/// not local definitions — their base identifiers are recorded as uses instead.
fn collect_targets(
    node: &Node,
    spec: &LangSpec,
    defs: &mut Vec<Site>,
    uses: &mut Vec<Site>,
    seq: &mut usize,
    src: &[u8],
) {
    let kind = node.kind();
    if kind == spec.identifier_node {
        if let Ok(t) = node.utf8_text(src) {
            defs.push((t.to_string(), node.start_position().row + 1, *seq));
            *seq += 1;
        }
        return;
    }
    if DESTRUCTURE_NODES.contains(&kind) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            collect_targets(&child, spec, defs, uses, seq, src);
        }
        return;
    }
    // Member/subscript/other: not a new local — its base identifiers are uses.
    walk(node, spec, defs, uses, seq, src);
}

// ── Indexer wiring: emit graph nodes + edges ──────────────────────────────

fn is_callable(kind: ElementKind) -> bool {
    matches!(
        kind,
        ElementKind::Function | ElementKind::Method | ElementKind::Route
    )
}

/// Node id of the innermost function/method that lexically encloses `line`, or
/// the file node id when the flow is at module scope.
fn enclosing_id(
    file_path: &str,
    line: usize,
    parse: &ParseResult,
    builder: &GraphBuilder,
) -> String {
    let enclosing = parse
        .elements
        .iter()
        .filter(|e| is_callable(e.kind) && e.start_line <= line && line <= e.end_line)
        .max_by_key(|e| e.start_line);
    match enclosing {
        Some(e) => builder.node_id_for(file_path, e, &parse.elements),
        None => builder.file_node_id(file_path),
    }
}

/// Resolve intra-procedural data-flow in one parsed file into graph nodes +
/// edges, ready to append to that file's `GraphChanges`.
///
/// **Edge volume**: to keep the graph sane we attribute at the *(function,
/// variable)* level, not one edge per token. Each variable that has at least one
/// def→use flow inside a function yields exactly one `variable` node and one
/// `DEF_USE` edge from the enclosing function to it. `call_line` carries the
/// definition line. Languages with no [`LangSpec`] emit nothing.
pub fn resolve(
    file_path: &str,
    content: &str,
    parse: &ParseResult,
    builder: &GraphBuilder,
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let lang = detect_language(file_path);
    if spec_for(lang).is_none() {
        return (Vec::new(), Vec::new());
    }

    let pairs = resolve_defuse(content, lang);
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut seen_nodes: HashSet<String> = HashSet::new();
    let mut seen_edges: HashSet<(String, String)> = HashSet::new();

    for d in &pairs {
        let source_id = enclosing_id(file_path, d.def_line, parse, builder);
        let target_id = format!("dfvar:{}:{}", source_id, d.variable);

        if seen_nodes.insert(target_id.clone()) {
            nodes.push(GraphNode {
                id: target_id.clone(),
                name: d.variable.clone(),
                kind: "variable".to_string(),
                file_path: file_path.to_string(),
                start_line: d.def_line,
                end_line: d.def_line,
                ..Default::default()
            });
        }

        if seen_edges.insert((source_id.clone(), target_id.clone())) {
            edges.push(GraphEdge {
                source_id,
                target_id,
                relation: EdgeRelation::DefUse,
                target_name: Some(d.variable.clone()),
                call_line: d.def_line,
            });
        }
    }

    (nodes, edges)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(source: &str) -> Vec<(String, usize, usize)> {
        resolve_python_defuse(source)
            .into_iter()
            .map(|d| (d.variable, d.def_line, d.use_line))
            .collect()
    }

    fn pairs_lang(source: &str, lang: Language) -> Vec<(String, usize, usize)> {
        resolve_defuse(source, lang)
            .into_iter()
            .map(|d| (d.variable, d.def_line, d.use_line))
            .collect()
    }

    // ── Python (ported behavior) ──────────────────────────────────────────

    #[test]
    fn assign_then_use() {
        let src = "def f():\n    x = compute()\n    g(x)\n";
        let p = pairs(src);
        assert!(
            p.contains(&("x".to_string(), 2, 3)),
            "expected def-use x L2->L3, got {:?}",
            p
        );
    }

    #[test]
    fn parameter_flows_to_use() {
        let src = "def f(y):\n    return y + 1\n";
        let p = pairs(src);
        assert!(
            p.contains(&("y".to_string(), 1, 2)),
            "expected param def-use y L1->L2, got {:?}",
            p
        );
    }

    #[test]
    fn use_links_to_latest_def() {
        let src = "def f():\n    x = 1\n    x = 2\n    use(x)\n";
        let p = pairs(src);
        assert!(p.contains(&("x".to_string(), 3, 4)), "got {:?}", p);
        assert!(
            !p.contains(&("x".to_string(), 2, 4)),
            "should not link to the shadowed def, got {:?}",
            p
        );
    }

    #[test]
    fn rhs_use_sees_prior_def_not_current() {
        let src = "def f():\n    x = 0\n    x = step(x)\n";
        let p = pairs(src);
        assert!(p.contains(&("x".to_string(), 2, 3)), "got {:?}", p);
        assert!(!p.contains(&("x".to_string(), 3, 3)), "got {:?}", p);
    }

    #[test]
    fn multi_variable_chain() {
        let src = "def f():\n    x = f()\n    y = g(x)\n    h(y)\n";
        let p = pairs(src);
        assert!(p.contains(&("x".to_string(), 2, 3)), "x flow, got {:?}", p);
        assert!(p.contains(&("y".to_string(), 3, 4)), "y flow, got {:?}", p);
    }

    #[test]
    fn attribute_member_not_a_variable() {
        let src = "def f(obj):\n    return obj.value\n";
        let p = pairs(src);
        assert!(p.contains(&("obj".to_string(), 1, 2)), "got {:?}", p);
        assert!(
            !p.iter().any(|(v, _, _)| v == "value"),
            "attribute member leaked as variable: {:?}",
            p
        );
    }

    #[test]
    fn python_for_loop_binding() {
        let src = "def f(items):\n    for i in items:\n        use(i)\n";
        let p = pairs(src);
        assert!(
            p.contains(&("items".to_string(), 1, 2)),
            "items flow {:?}",
            p
        );
        assert!(
            p.contains(&("i".to_string(), 2, 3)),
            "loop var flow {:?}",
            p
        );
    }

    // ── Newly supported languages ─────────────────────────────────────────

    #[test]
    fn javascript_defuse() {
        let src = "function f(a) {\n  let x = g(a);\n  return h(x);\n}\n";
        let p = pairs_lang(src, Language::JavaScript);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(p.contains(&("x".to_string(), 2, 3)), "local x {:?}", p);
    }

    #[test]
    fn typescript_defuse_with_types() {
        let src = "function f(a: number): number {\n  const y = a + 1;\n  return y * 2;\n}\n";
        let p = pairs_lang(src, Language::TypeScript);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(p.contains(&("y".to_string(), 2, 3)), "local y {:?}", p);
    }

    #[test]
    fn tsx_defuse() {
        let src = "function f(a: number) {\n  const x = g(a);\n  return h(x);\n}\n";
        let p = pairs_lang(src, Language::Tsx);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(p.contains(&("x".to_string(), 2, 3)), "local x {:?}", p);
    }

    #[test]
    fn rust_defuse() {
        let src = "fn f(a: i32) -> i32 {\n    let x = g(a);\n    x + 1\n}\n";
        let p = pairs_lang(src, Language::Rust);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(p.contains(&("x".to_string(), 2, 3)), "local x {:?}", p);
    }

    #[test]
    fn rust_for_loop_binding() {
        let src = "fn f(items: Vec<i32>) {\n    for i in items {\n        use_it(i);\n    }\n}\n";
        let p = pairs_lang(src, Language::Rust);
        assert!(p.contains(&("items".to_string(), 1, 2)), "iterable {:?}", p);
        assert!(p.contains(&("i".to_string(), 2, 3)), "loop var {:?}", p);
    }

    #[test]
    fn go_defuse() {
        let src = "func f(a int) int {\n    x := g(a)\n    return x + 1\n}\n";
        let p = pairs_lang(src, Language::Go);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(p.contains(&("x".to_string(), 2, 3)), "local x {:?}", p);
    }

    #[test]
    fn go_range_binding() {
        let src = "func f(items []int) {\n    for i := range items {\n        use(i)\n    }\n}\n";
        let p = pairs_lang(src, Language::Go);
        assert!(p.contains(&("items".to_string(), 1, 2)), "iterable {:?}", p);
        assert!(p.contains(&("i".to_string(), 2, 3)), "loop var {:?}", p);
    }

    #[test]
    fn java_defuse() {
        let src = "class C {\n  int f(int a) {\n    int x = g(a);\n    return x + 1;\n  }\n}\n";
        let p = pairs_lang(src, Language::Java);
        assert!(p.contains(&("a".to_string(), 2, 3)), "param a {:?}", p);
        assert!(p.contains(&("x".to_string(), 3, 4)), "local x {:?}", p);
    }

    #[test]
    fn java_enhanced_for() {
        let src =
            "class C {\n  void f(int[] items) {\n    for (int i : items) { use(i); }\n  }\n}\n";
        let p = pairs_lang(src, Language::Java);
        assert!(p.contains(&("items".to_string(), 2, 3)), "iterable {:?}", p);
        assert!(p.contains(&("i".to_string(), 3, 3)), "loop var {:?}", p);
    }

    // ── Bonus languages (simple flow) ─────────────────────────────────────

    #[test]
    fn csharp_defuse() {
        let src = "class C {\n  int F(int a) {\n    int x = G(a);\n    return x + 1;\n  }\n}\n";
        let p = pairs_lang(src, Language::CSharp);
        assert!(p.contains(&("a".to_string(), 2, 3)), "param a {:?}", p);
        assert!(p.contains(&("x".to_string(), 3, 4)), "local x {:?}", p);
    }

    #[test]
    fn ruby_defuse() {
        let src = "def f(a)\n  x = g(a)\n  x + 1\nend\n";
        let p = pairs_lang(src, Language::Ruby);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(p.contains(&("x".to_string(), 2, 3)), "local x {:?}", p);
    }

    #[test]
    fn php_defuse() {
        let src = "<?php\nfunction f($a) {\n  $x = g($a);\n  return $x + 1;\n}\n";
        let p = pairs_lang(src, Language::Php);
        assert!(p.contains(&("$a".to_string(), 2, 3)), "param a {:?}", p);
        assert!(p.contains(&("$x".to_string(), 3, 4)), "local x {:?}", p);
    }

    #[test]
    fn c_defuse() {
        let src = "int f(int a) {\n  int x = g(a);\n  return x + 1;\n}\n";
        let p = pairs_lang(src, Language::C);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(p.contains(&("x".to_string(), 2, 3)), "local x {:?}", p);
    }

    #[test]
    fn cpp_defuse() {
        let src = "int f(int a) {\n  auto x = g(a);\n  return x + 1;\n}\n";
        let p = pairs_lang(src, Language::Cpp);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(p.contains(&("x".to_string(), 2, 3)), "local x {:?}", p);
    }

    // ── Stub languages newly modelled ─────────────────────────────────────

    #[test]
    fn bash_defuse_local_and_for() {
        let src = "f() {\n  x=$(g)\n  echo \"$x\"\n  for i in $items; do use \"$i\"; done\n}\n";
        let p = pairs_lang(src, Language::Bash);
        assert!(p.contains(&("x".to_string(), 2, 3)), "local x {:?}", p);
        assert!(p.contains(&("i".to_string(), 4, 4)), "loop var i {:?}", p);
    }

    #[test]
    fn dart_defuse() {
        let src = "int f(int a) {\n  var x = g(a);\n  for (var i in items) {\n    use(i);\n  }\n  return x + 1;\n}\n";
        let p = pairs_lang(src, Language::Dart);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(p.contains(&("x".to_string(), 2, 6)), "local x {:?}", p);
        assert!(p.contains(&("i".to_string(), 3, 4)), "loop var i {:?}", p);
    }

    #[test]
    fn scala_defuse() {
        let src = "def f(a: Int): Int = {\n  val x = g(a)\n  x + 1\n}\n";
        let p = pairs_lang(src, Language::Scala);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(p.contains(&("x".to_string(), 2, 3)), "local x {:?}", p);
    }

    #[test]
    fn scala_member_not_a_variable() {
        let src = "def f(obj: O): Int = {\n  val y = obj.value\n  y\n}\n";
        let p = pairs_lang(src, Language::Scala);
        assert!(p.contains(&("obj".to_string(), 1, 2)), "obj base {:?}", p);
        assert!(
            !p.iter().any(|(v, _, _)| v == "value"),
            "member leaked as variable {:?}",
            p
        );
    }

    #[test]
    fn zig_defuse() {
        let src = "fn f(a: i32) i32 {\n    const x = g(a);\n    return x + 1;\n}\n";
        let p = pairs_lang(src, Language::Zig);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(p.contains(&("x".to_string(), 2, 3)), "local x {:?}", p);
    }

    #[test]
    fn lua_defuse_and_reassign() {
        // Exercises the positional binding fallback and reaching-def order: the
        // `x + 1` on line 3 must read the line-2 def before line 3 rebinds x.
        let src = "function f(a)\n  local x = g(a)\n  x = x + 1\n  return x\nend\n";
        let p = pairs_lang(src, Language::Lua);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(
            p.contains(&("x".to_string(), 2, 3)),
            "x def L2 -> use L3 {:?}",
            p
        );
        assert!(
            p.contains(&("x".to_string(), 3, 4)),
            "x def L3 -> use L4 {:?}",
            p
        );
    }

    #[test]
    fn lua_member_not_a_variable() {
        let src = "function f(obj)\n  local y = obj.value\n  return y\nend\n";
        let p = pairs_lang(src, Language::Lua);
        assert!(p.contains(&("obj".to_string(), 1, 2)), "obj base {:?}", p);
        assert!(
            !p.iter().any(|(v, _, _)| v == "value"),
            "member leaked as variable {:?}",
            p
        );
    }

    #[test]
    fn swift_defuse() {
        let src = "func f(a: Int) -> Int {\n    var z = a + 1\n    for i in items {\n        use(i)\n    }\n    return z\n}\n";
        let p = pairs_lang(src, Language::Swift);
        assert!(p.contains(&("a".to_string(), 1, 2)), "param a {:?}", p);
        assert!(p.contains(&("z".to_string(), 2, 6)), "local z {:?}", p);
        assert!(p.contains(&("i".to_string(), 3, 4)), "loop var i {:?}", p);
    }

    #[test]
    fn swift_member_not_a_variable() {
        let src = "func f(obj: O) -> Int {\n    let y = obj.value\n    return y\n}\n";
        let p = pairs_lang(src, Language::Swift);
        assert!(p.contains(&("obj".to_string(), 1, 2)), "obj base {:?}", p);
        assert!(
            !p.iter().any(|(v, _, _)| v == "value"),
            "member leaked as variable {:?}",
            p
        );
    }

    #[test]
    fn ruby_for_loop_binding() {
        let src = "def f(items)\n  for i in items\n    use(i)\n  end\nend\n";
        let p = pairs_lang(src, Language::Ruby);
        assert!(
            p.contains(&("items".to_string(), 1, 2)),
            "iterable items {:?}",
            p
        );
        assert!(p.contains(&("i".to_string(), 2, 3)), "loop var i {:?}", p);
    }

    // ── spec_for gating + indexer emission ────────────────────────────────

    #[test]
    fn unsupported_language_emits_nothing() {
        assert!(spec_for(Language::Haskell).is_none());
        assert!(spec_for(Language::Elixir).is_none());
        assert!(resolve_defuse("f a = g a\n", Language::Haskell).is_empty());
    }

    #[test]
    fn resolve_emits_defuse_nodes_and_edges() {
        use crate::parser::CodeElement;
        let content = "def f():\n    x = compute()\n    g(x)\n";
        let parse = ParseResult {
            file_path: "svc/a.py".to_string(),
            language: Language::Python,
            elements: vec![CodeElement {
                name: "f".to_string(),
                kind: ElementKind::Function,
                start_line: 1,
                end_line: 3,
                ..Default::default()
            }],
            imports: vec![],
            calls: vec![],
        };
        let builder = GraphBuilder::new();
        let (nodes, edges) = resolve("svc/a.py", content, &parse, &builder);

        let src_id = builder.node_id_for("svc/a.py", &parse.elements[0], &parse.elements);
        let target = format!("dfvar:{}:x", src_id);
        assert!(
            nodes.iter().any(|n| n.id == target && n.kind == "variable"),
            "expected variable node, got {:?}",
            nodes
        );
        assert!(
            edges.iter().any(|e| e.source_id == src_id
                && e.target_id == target
                && e.relation == EdgeRelation::DefUse),
            "expected DEF_USE edge, got {:?}",
            edges
        );
        // One edge per (function, variable) — deduped.
        assert_eq!(
            edges
                .iter()
                .filter(|e| e.relation == EdgeRelation::DefUse && e.target_id == target)
                .count(),
            1
        );
    }

    #[test]
    fn resolve_unsupported_file_is_empty() {
        use crate::parser::CodeElement;
        let parse = ParseResult {
            file_path: "a.hs".to_string(),
            language: Language::Haskell,
            elements: vec![CodeElement::default()],
            imports: vec![],
            calls: vec![],
        };
        let builder = GraphBuilder::new();
        let (nodes, edges) = resolve("a.hs", "f a = g a\n", &parse, &builder);
        assert!(nodes.is_empty() && edges.is_empty());
    }
}
