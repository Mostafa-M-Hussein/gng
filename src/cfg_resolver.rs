//! Intra-procedural control-flow (CFG) resolver — the "control graph" layer.
//!
//! Sibling of [`crate::dataflow_resolver`]. Where the data-flow layer tracks how
//! *values* move (def→use), this layer tracks how *control* moves: which basic
//! block flows into which, which branch a conditional takes, and which handler a
//! `try` body can throw to.
//!
//! ## Data-driven, per-language design
//!
//! The walk is generic. Each language contributes a [`CfgLangSpec`] naming the
//! handful of tree-sitter node kinds that carry control flow — the function body
//! block, the statement wrapper, conditionals, loops, `try`/handler/`finally`,
//! and the `return`/`break`/`continue` jumps — plus the field names that hold a
//! conditional's then/else branches and a loop/try body. A generic builder
//! (`build_stmt` / `build_seq`) drives entirely off that spec, so adding a
//! language is filling in one `CfgLangSpec`, not writing a new walker.
//!
//! Node kinds and field names were verified **empirically** against each grammar
//! (a throwaway probe test that dumped the parse tree), never guessed.
//!
//! ## Conservative by construction
//!
//! *A missing edge is fine, a wrong one is not.* We emit only edges we can derive
//! with confidence from the grammar. Break/continue jumps are recorded as
//! flow-terminating (their target loop/label is not chased) rather than risk a
//! wrong back-edge. Languages with no exception model (Rust, Go) emit no
//! `THROWS_TO`. Languages we cannot model reliably return `None` from
//! [`spec_for`] and emit nothing.
//!
//! ## Edge kinds
//!
//! - `FLOWS_TO` — sequential fall-through, loop entry, loop-back, and finally-join.
//! - `TRUE_BRANCH` / `FALSE_BRANCH` — the then/else edges off a conditional.
//! - `THROWS_TO` — from a `try` region to each of its handlers.

use crate::config::Language;
use crate::graph::{EdgeRelation, GraphBuilder, GraphEdge, GraphNode};
use crate::parser::{ElementKind, ParseResult};
use std::collections::HashSet;
use tree_sitter::Node;

/// A basic block (statement or control node) in one function's CFG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CfgBlock {
    /// Stable id: `cfgblk:<func_id>:<n>`.
    pub id: String,
    /// Short human label (`if`, `for`, `try`, or the statement's node kind).
    pub label: String,
    /// 1-indexed line where the block begins.
    pub line: usize,
}

/// A single control-flow edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CfgEdge {
    pub source: String,
    pub target: String,
    pub relation: EdgeRelation,
}

/// The control-flow graph of one function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionCfg {
    pub function: String,
    pub blocks: Vec<CfgBlock>,
    pub edges: Vec<CfgEdge>,
}

/// Per-language description that drives the generic CFG builder.
#[derive(Debug, Clone, Copy)]
pub struct CfgLangSpec {
    /// Node kinds that open a function/method scope (a CFG is built per such node).
    pub function_nodes: &'static [&'static str],
    /// Node kinds whose named children are a statement sequence (a "block").
    pub block_nodes: &'static [&'static str],
    /// Statement wrapper kinds unwrapped to their inner control expression
    /// (e.g. Rust/JS wrap `if`/`for` inside `expression_statement`).
    pub stmt_wrapper_nodes: &'static [&'static str],
    /// Conditional node kinds (also `elif_clause`, which reuses if fields).
    pub if_nodes: &'static [&'static str],
    /// Loop node kinds (`for`/`while`/`do`/`loop`).
    pub loop_nodes: &'static [&'static str],
    /// `try` node kinds.
    pub try_nodes: &'static [&'static str],
    /// Handler clause kinds inside a `try` (`except_clause`/`catch_clause`).
    pub handler_nodes: &'static [&'static str],
    /// `finally` clause kinds.
    pub finally_nodes: &'static [&'static str],
    /// Wrapper kinds around an else branch (`else_clause`) whose body is unwrapped.
    pub else_wrapper_nodes: &'static [&'static str],
    /// `return`-style flow-terminating kinds.
    pub return_nodes: &'static [&'static str],
    /// `break`-style jumps (conservatively treated as flow-terminating).
    pub break_nodes: &'static [&'static str],
    /// `continue`-style jumps (conservatively treated as flow-terminating).
    pub continue_nodes: &'static [&'static str],
    /// Field name(s) for a conditional's then branch.
    pub consequence_fields: &'static [&'static str],
    /// Field name(s) for a conditional's else branch.
    pub alternative_fields: &'static [&'static str],
    /// Field name(s) for a loop/try/handler body.
    pub body_fields: &'static [&'static str],
}

/// Cap on blocks per function so a pathological body can't explode the graph.
const MAX_BLOCKS: usize = 300;

// ── Language specs ────────────────────────────────────────────────────────

const PYTHON: CfgLangSpec = CfgLangSpec {
    function_nodes: &["function_definition"],
    block_nodes: &["block"],
    stmt_wrapper_nodes: &["expression_statement"],
    if_nodes: &["if_statement", "elif_clause"],
    loop_nodes: &["for_statement", "while_statement"],
    try_nodes: &["try_statement"],
    handler_nodes: &["except_clause", "except_group_clause"],
    finally_nodes: &["finally_clause"],
    else_wrapper_nodes: &["else_clause"],
    return_nodes: &["return_statement"],
    break_nodes: &["break_statement"],
    continue_nodes: &["continue_statement"],
    consequence_fields: &["consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

// Shared by JavaScript, TypeScript and TSX.
const JS_TS: CfgLangSpec = CfgLangSpec {
    function_nodes: &[
        "function_declaration",
        "function_expression",
        "function",
        "arrow_function",
        "method_definition",
        "generator_function",
        "generator_function_declaration",
    ],
    block_nodes: &["statement_block"],
    stmt_wrapper_nodes: &["expression_statement"],
    if_nodes: &["if_statement"],
    loop_nodes: &[
        "for_statement",
        "for_in_statement",
        "while_statement",
        "do_statement",
    ],
    try_nodes: &["try_statement"],
    handler_nodes: &["catch_clause"],
    finally_nodes: &["finally_clause"],
    else_wrapper_nodes: &["else_clause"],
    return_nodes: &["return_statement"],
    break_nodes: &["break_statement"],
    continue_nodes: &["continue_statement"],
    consequence_fields: &["consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

// Rust — control structures are *expressions* wrapped in `expression_statement`.
// Rust has no exception model, so no try/handler/finally kinds.
const RUST: CfgLangSpec = CfgLangSpec {
    function_nodes: &["function_item"],
    block_nodes: &["block"],
    stmt_wrapper_nodes: &["expression_statement"],
    if_nodes: &["if_expression"],
    loop_nodes: &["for_expression", "while_expression", "loop_expression"],
    try_nodes: &[],
    handler_nodes: &[],
    finally_nodes: &[],
    else_wrapper_nodes: &["else_clause"],
    return_nodes: &["return_expression"],
    break_nodes: &["break_expression"],
    continue_nodes: &["continue_expression"],
    consequence_fields: &["consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

// Go — no exception model (errors + defer/recover), so no try edges.
const GO: CfgLangSpec = CfgLangSpec {
    function_nodes: &["function_declaration", "method_declaration"],
    block_nodes: &["block"],
    stmt_wrapper_nodes: &["expression_statement"],
    if_nodes: &["if_statement"],
    loop_nodes: &["for_statement"],
    try_nodes: &[],
    handler_nodes: &[],
    finally_nodes: &[],
    else_wrapper_nodes: &["else_clause"],
    return_nodes: &["return_statement"],
    break_nodes: &["break_statement"],
    continue_nodes: &["continue_statement"],
    consequence_fields: &["consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

const JAVA: CfgLangSpec = CfgLangSpec {
    function_nodes: &["method_declaration", "constructor_declaration"],
    block_nodes: &["block"],
    stmt_wrapper_nodes: &["expression_statement"],
    if_nodes: &["if_statement"],
    loop_nodes: &[
        "for_statement",
        "enhanced_for_statement",
        "while_statement",
        "do_statement",
    ],
    try_nodes: &["try_statement", "try_with_resources_statement"],
    handler_nodes: &["catch_clause"],
    finally_nodes: &["finally_clause"],
    else_wrapper_nodes: &["else_clause"],
    return_nodes: &["return_statement"],
    break_nodes: &["break_statement"],
    continue_nodes: &["continue_statement"],
    consequence_fields: &["consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

// C — no exception model in the standard grammar, so no try edges.
const C: CfgLangSpec = CfgLangSpec {
    function_nodes: &["function_definition"],
    block_nodes: &["compound_statement"],
    stmt_wrapper_nodes: &["expression_statement"],
    if_nodes: &["if_statement"],
    loop_nodes: &["for_statement", "while_statement", "do_statement"],
    try_nodes: &[],
    handler_nodes: &[],
    finally_nodes: &[],
    else_wrapper_nodes: &["else_clause"],
    return_nodes: &["return_statement"],
    break_nodes: &["break_statement"],
    continue_nodes: &["continue_statement"],
    consequence_fields: &["consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

// C++ — adds range-for and try/catch (no `finally`).
const CPP: CfgLangSpec = CfgLangSpec {
    function_nodes: &["function_definition", "lambda_expression"],
    block_nodes: &["compound_statement"],
    stmt_wrapper_nodes: &["expression_statement"],
    if_nodes: &["if_statement"],
    loop_nodes: &[
        "for_statement",
        "for_range_loop",
        "while_statement",
        "do_statement",
    ],
    try_nodes: &["try_statement"],
    handler_nodes: &["catch_clause"],
    finally_nodes: &[],
    else_wrapper_nodes: &["else_clause"],
    return_nodes: &["return_statement"],
    break_nodes: &["break_statement"],
    continue_nodes: &["continue_statement"],
    consequence_fields: &["consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

// C# — `else` points straight at the block (no `else_clause` wrapper).
const CSHARP: CfgLangSpec = CfgLangSpec {
    function_nodes: &[
        "method_declaration",
        "constructor_declaration",
        "local_function_statement",
    ],
    block_nodes: &["block"],
    stmt_wrapper_nodes: &["expression_statement"],
    if_nodes: &["if_statement"],
    loop_nodes: &[
        "for_statement",
        "foreach_statement",
        "while_statement",
        "do_statement",
    ],
    try_nodes: &["try_statement"],
    handler_nodes: &["catch_clause"],
    finally_nodes: &["finally_clause"],
    else_wrapper_nodes: &[],
    return_nodes: &["return_statement"],
    break_nodes: &["break_statement"],
    continue_nodes: &["continue_statement"],
    consequence_fields: &["consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

// PHP — the if consequence lives in the `body` field (not `consequence`).
const PHP: CfgLangSpec = CfgLangSpec {
    function_nodes: &[
        "function_definition",
        "method_declaration",
        "anonymous_function",
        "arrow_function",
    ],
    block_nodes: &["compound_statement"],
    stmt_wrapper_nodes: &["expression_statement"],
    if_nodes: &["if_statement"],
    loop_nodes: &[
        "for_statement",
        "foreach_statement",
        "while_statement",
        "do_statement",
    ],
    try_nodes: &["try_statement"],
    handler_nodes: &["catch_clause"],
    finally_nodes: &["finally_clause"],
    else_wrapper_nodes: &["else_clause"],
    return_nodes: &["return_statement"],
    break_nodes: &["break_statement"],
    continue_nodes: &["continue_statement"],
    consequence_fields: &["body", "consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

// Ruby — if/loops model cleanly through `then`/`do`/`else` block wrappers.
// `begin`/`rescue`/`ensure` exposes no body field, so exception flow is left
// unmodelled (a missing edge over a wrong one).
const RUBY: CfgLangSpec = CfgLangSpec {
    function_nodes: &["method", "singleton_method"],
    block_nodes: &["body_statement", "then", "do", "else"],
    stmt_wrapper_nodes: &[],
    if_nodes: &["if", "elsif", "unless"],
    loop_nodes: &["while", "until", "for"],
    try_nodes: &[],
    handler_nodes: &[],
    finally_nodes: &[],
    else_wrapper_nodes: &[],
    return_nodes: &["return"],
    break_nodes: &["break"],
    continue_nodes: &["next"],
    consequence_fields: &["consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

// Lua — no exception model and no `continue` keyword.
const LUA: CfgLangSpec = CfgLangSpec {
    function_nodes: &["function_declaration", "function_definition"],
    block_nodes: &["block"],
    stmt_wrapper_nodes: &[],
    if_nodes: &["if_statement", "elseif_statement"],
    loop_nodes: &["for_statement", "while_statement", "repeat_statement"],
    try_nodes: &[],
    handler_nodes: &[],
    finally_nodes: &[],
    else_wrapper_nodes: &["else_statement"],
    return_nodes: &["return_statement"],
    break_nodes: &["break_statement"],
    continue_nodes: &[],
    consequence_fields: &["consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

// Scala — control structures are *expressions*; no break/continue keywords. A
// `catch` body is a `case_block` (not a plain block), so the handler edge may be
// absent, but the try body and `finally` still model.
const SCALA: CfgLangSpec = CfgLangSpec {
    function_nodes: &["function_definition", "lambda_expression"],
    block_nodes: &["block"],
    stmt_wrapper_nodes: &[],
    if_nodes: &["if_expression"],
    loop_nodes: &["while_expression", "for_expression", "do_while_expression"],
    try_nodes: &["try_expression"],
    handler_nodes: &["catch_clause"],
    finally_nodes: &["finally_clause"],
    else_wrapper_nodes: &[],
    return_nodes: &["return_expression"],
    break_nodes: &[],
    continue_nodes: &[],
    consequence_fields: &["consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

// Dart — the function body nests as `function_body > block` (unwrapped by
// `stmts_of`); `else` points straight at the block. Exception flow is left
// unmodelled: a Dart `catch`/`finally` body is a *sibling* block of the clause
// marker (not a child), which the handler model can't associate.
const DART: CfgLangSpec = CfgLangSpec {
    function_nodes: &[
        "function_declaration",
        "method_signature",
        "function_expression",
    ],
    block_nodes: &["block", "function_body"],
    stmt_wrapper_nodes: &["expression_statement"],
    if_nodes: &["if_statement"],
    loop_nodes: &["for_statement", "while_statement", "do_statement"],
    try_nodes: &[],
    handler_nodes: &[],
    finally_nodes: &[],
    else_wrapper_nodes: &[],
    return_nodes: &["return_statement"],
    break_nodes: &["break_statement"],
    continue_nodes: &["continue_statement"],
    consequence_fields: &["consequence"],
    alternative_fields: &["alternative"],
    body_fields: &["body"],
};

/// The [`CfgLangSpec`] for a language, or `None` when control flow is not (yet)
/// modelled. `None` languages emit nothing — never a wrong edge.
pub fn spec_for(lang: Language) -> Option<CfgLangSpec> {
    match lang {
        Language::Python => Some(PYTHON),
        Language::JavaScript | Language::TypeScript | Language::Tsx => Some(JS_TS),
        Language::Rust => Some(RUST),
        Language::Go => Some(GO),
        Language::Java => Some(JAVA),
        Language::C => Some(C),
        Language::Cpp => Some(CPP),
        Language::CSharp => Some(CSHARP),
        Language::Php => Some(PHP),
        Language::Ruby => Some(RUBY),
        Language::Lua => Some(LUA),
        Language::Scala => Some(SCALA),
        Language::Dart => Some(DART),
        // Not modelled — and deliberately so:
        //   Swift — every control-flow body is a field-less `statements` child
        //     (if/for/while have no consequence/body field), so the field-based
        //     builder can't locate the branches.
        //   Bash  — an `if` body is a bare sibling list after the `then` keyword,
        //     with no consequence field to anchor the then/else branches.
        //   Zig   — the `else_clause` is an unfielded child of `if_statement`
        //     (the `alternative` field is nested *inside* the else_clause), so the
        //     builder can't reach the false branch by field lookup.
        //   Haskell/Elixir/Julia/Astro — no imperative function body to model
        //     (also unmodelled by the data-flow layer).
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
        Language::C => tree_sitter_c::LANGUAGE.into(),
        Language::Cpp => tree_sitter_cpp::LANGUAGE.into(),
        Language::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
        Language::Php => tree_sitter_php::LANGUAGE_PHP.into(),
        Language::Ruby => tree_sitter_ruby::LANGUAGE.into(),
        Language::Lua => tree_sitter_lua::LANGUAGE.into(),
        Language::Scala => tree_sitter_scala::LANGUAGE.into(),
        Language::Dart => tree_sitter_dart::LANGUAGE.into(),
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

// ── Public entry points ───────────────────────────────────────────────────

/// Build the CFG of every function in `source`, for `lang`.
#[allow(dead_code)]
pub fn resolve_cfg(source: &str, lang: Language) -> Vec<FunctionCfg> {
    resolve_cfg_impl(source, lang, None)
}

/// Build the CFG only of functions named `function`, for `lang`.
pub fn resolve_cfg_named(source: &str, function: &str, lang: Language) -> Vec<FunctionCfg> {
    resolve_cfg_impl(source, lang, Some(function))
}

fn resolve_cfg_impl(source: &str, lang: Language, only: Option<&str>) -> Vec<FunctionCfg> {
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

    let mut out = Vec::new();
    for fnode in fns {
        let name = function_name(&fnode, &spec, src);
        if let Some(want) = only {
            if name != want {
                continue;
            }
        }
        // For the standalone API, block ids are scoped by function name.
        out.push(build_function_cfg(&fnode, &name, &name, &spec));
    }
    out
}

/// Recursively gather every function-scope node.
fn collect_fn_defs<'a>(node: Node<'a>, spec: &CfgLangSpec, acc: &mut Vec<Node<'a>>) {
    if spec.function_nodes.contains(&node.kind()) {
        acc.push(node);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_fn_defs(child, spec, acc);
    }
}

/// The declared name of a function node.
fn function_name(node: &Node, spec: &CfgLangSpec, src: &[u8]) -> String {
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

fn first_identifier<'a>(node: &Node<'a>, _spec: &CfgLangSpec) -> Option<Node<'a>> {
    if node.kind() == "identifier" {
        return Some(*node);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(found) = first_identifier(&child, _spec) {
            return Some(found);
        }
    }
    None
}

// ── The generic CFG builder ───────────────────────────────────────────────

/// Mutable state threaded through the recursive build.
struct Ctx<'a> {
    spec: &'a CfgLangSpec,
    func_id: String,
    n: usize,
    blocks: Vec<CfgBlock>,
    edges: Vec<CfgEdge>,
    seen_edges: HashSet<(String, String, &'static str)>,
}

impl<'a> Ctx<'a> {
    /// Allocate a new block; `None` once the per-function budget is exhausted.
    fn new_block(&mut self, label: &str, line: usize) -> Option<String> {
        if self.n >= MAX_BLOCKS {
            return None;
        }
        let id = format!("cfgblk:{}:{}", self.func_id, self.n);
        self.n += 1;
        self.blocks.push(CfgBlock {
            id: id.clone(),
            label: label.to_string(),
            line,
        });
        Some(id)
    }

    fn add_edge(&mut self, source: &str, target: &str, relation: EdgeRelation) {
        let key = (source.to_string(), target.to_string(), relation.as_str());
        if self.seen_edges.insert(key) {
            self.edges.push(CfgEdge {
                source: source.to_string(),
                target: target.to_string(),
                relation,
            });
        }
    }

    /// Unwrap a statement wrapper to its inner control node when applicable.
    fn effective<'b>(&self, node: Node<'b>) -> Node<'b> {
        if self.spec.stmt_wrapper_nodes.contains(&node.kind()) {
            if let Some(inner) = first_named_child(&node) {
                return inner;
            }
        }
        node
    }

    fn field<'b>(&self, node: &Node<'b>, names: &[&str]) -> Option<Node<'b>> {
        for f in names {
            if let Some(c) = node.child_by_field_name(f) {
                return Some(c);
            }
        }
        None
    }

    /// The statement list of a block node, or the node itself when it is a bare
    /// (brace-less) single statement.
    fn stmts_of<'b>(&self, node: Node<'b>) -> Vec<Node<'b>> {
        if self.spec.block_nodes.contains(&node.kind()) {
            let kids: Vec<Node<'b>> = named_kids(&node)
                .into_iter()
                .filter(|c| !c.kind().contains("comment"))
                .collect();
            // Unwrap a lone nested block wrapper (Dart `function_body > block`,
            // Zig `block_expression > block`). Bounded by the finite tree; only
            // fires when a block holds exactly one block-kind child.
            if kids.len() == 1 && self.spec.block_nodes.contains(&kids[0].kind()) {
                return self.stmts_of(kids[0]);
            }
            kids
        } else {
            vec![node]
        }
    }

    /// First block-kind child of `node` (a handler/finally clause body).
    fn find_block_child<'b>(&self, node: &Node<'b>) -> Option<Node<'b>> {
        if let Some(b) = self.field(node, self.spec.body_fields) {
            return Some(b);
        }
        for child in named_kids(node) {
            if self.spec.block_nodes.contains(&child.kind()) {
                return Some(child);
            }
        }
        None
    }

    /// Build a statement sequence, wiring sequential FLOWS_TO between statements.
    /// Returns the sequence entry block and its normal fall-through exits.
    fn build_seq(&mut self, stmts: &[Node]) -> (Option<String>, Vec<String>) {
        let mut entry: Option<String> = None;
        let mut prev_exits: Vec<String> = Vec::new();
        for (i, stmt) in stmts.iter().enumerate() {
            let (s_entry, s_exits) = self.build_stmt(*stmt);
            let s_entry = match s_entry {
                Some(e) => e,
                None => continue, // budget exhausted / empty
            };
            if i == 0 || entry.is_none() {
                entry = Some(s_entry.clone());
            }
            for p in &prev_exits {
                self.add_edge(p, &s_entry, EdgeRelation::FlowsTo);
            }
            prev_exits = s_exits;
        }
        (entry, prev_exits)
    }

    /// Build one statement's subgraph → (entry, normal exits).
    fn build_stmt(&mut self, node: Node) -> (Option<String>, Vec<String>) {
        let eff = self.effective(node);
        let kind = eff.kind();

        if self.spec.if_nodes.contains(&kind) {
            return self.build_if(eff);
        }
        if self.spec.loop_nodes.contains(&kind) {
            return self.build_loop(eff);
        }
        if self.spec.try_nodes.contains(&kind) {
            return self.build_try(eff);
        }

        let line = eff.start_position().row + 1;
        let label = label_for(kind);
        match self.new_block(&label, line) {
            Some(id) => {
                // return/break/continue terminate normal fall-through in this
                // linear sequence; we conservatively do not chase their targets.
                let terminates = self.spec.return_nodes.contains(&kind)
                    || self.spec.break_nodes.contains(&kind)
                    || self.spec.continue_nodes.contains(&kind);
                if terminates {
                    (Some(id), Vec::new())
                } else {
                    (Some(id.clone()), vec![id])
                }
            }
            None => (None, Vec::new()),
        }
    }

    fn build_if(&mut self, node: Node) -> (Option<String>, Vec<String>) {
        let line = node.start_position().row + 1;
        let b_if = match self.new_block("if", line) {
            Some(x) => x,
            None => return (None, Vec::new()),
        };
        let mut exits: Vec<String> = Vec::new();

        // Then branch.
        if let Some(then) = self.field(&node, self.spec.consequence_fields) {
            let stmts = self.stmts_of(then);
            let (entry, ex) = self.build_seq(&stmts);
            if let Some(e) = entry {
                self.add_edge(&b_if, &e, EdgeRelation::TrueBranch);
            }
            exits.extend(ex);
        }

        // Else / elif branch.
        if let Some(alt) = self.field(&node, self.spec.alternative_fields) {
            // Unwrap an `else_clause` wrapper to its inner block/if.
            let target = if self.spec.else_wrapper_nodes.contains(&alt.kind()) {
                self.else_body(alt)
            } else {
                alt
            };
            let (entry, ex) = if self.spec.if_nodes.contains(&self.effective(target).kind()) {
                self.build_stmt(target)
            } else if self.spec.block_nodes.contains(&target.kind()) {
                let stmts = self.stmts_of(target);
                self.build_seq(&stmts)
            } else {
                self.build_stmt(target)
            };
            if let Some(e) = entry {
                self.add_edge(&b_if, &e, EdgeRelation::FalseBranch);
            }
            exits.extend(ex);
        } else {
            // No else: the false path falls straight through.
            exits.push(b_if.clone());
        }

        (Some(b_if), exits)
    }

    /// The inner block/if under an `else_clause`.
    fn else_body<'b>(&self, else_node: Node<'b>) -> Node<'b> {
        if let Some(b) = self.field(&else_node, self.spec.body_fields) {
            return b;
        }
        for child in named_kids(&else_node) {
            if !child.kind().contains("comment") {
                return child;
            }
        }
        else_node
    }

    fn build_loop(&mut self, node: Node) -> (Option<String>, Vec<String>) {
        let line = node.start_position().row + 1;
        let label = label_for(node.kind());
        let b = match self.new_block(&label, line) {
            Some(x) => x,
            None => return (None, Vec::new()),
        };
        if let Some(body) = self.field(&node, self.spec.body_fields) {
            let stmts = self.stmts_of(body);
            let (entry, ex) = self.build_seq(&stmts);
            if let Some(e) = &entry {
                self.add_edge(&b, e, EdgeRelation::FlowsTo); // enter body
            }
            for x in &ex {
                self.add_edge(x, &b, EdgeRelation::FlowsTo); // loop-back
            }
        }
        // Loop exit (condition false) leaves from the header.
        (Some(b.clone()), vec![b])
    }

    fn build_try(&mut self, node: Node) -> (Option<String>, Vec<String>) {
        let line = node.start_position().row + 1;
        let b_try = match self.new_block("try", line) {
            Some(x) => x,
            None => return (None, Vec::new()),
        };
        let mut exits: Vec<String> = Vec::new();
        let mut handler_exits: Vec<String> = Vec::new();

        // Try body.
        if let Some(body) = self.field(&node, self.spec.body_fields) {
            let stmts = self.stmts_of(body);
            let (entry, ex) = self.build_seq(&stmts);
            if let Some(e) = &entry {
                self.add_edge(&b_try, e, EdgeRelation::FlowsTo);
            }
            exits.extend(ex);
        }

        // Handlers — the try region can throw to each.
        for child in named_kids(&node) {
            if self.spec.handler_nodes.contains(&child.kind()) {
                if let Some(hblock) = self.find_block_child(&child) {
                    let stmts = self.stmts_of(hblock);
                    let (entry, ex) = self.build_seq(&stmts);
                    if let Some(e) = &entry {
                        self.add_edge(&b_try, e, EdgeRelation::ThrowsTo);
                    }
                    handler_exits.extend(ex);
                }
            }
        }

        // Finally — both the normal and handler exits join into it.
        let mut finally_block: Option<Node> = None;
        for child in named_kids(&node) {
            if self.spec.finally_nodes.contains(&child.kind()) {
                finally_block = self.find_block_child(&child);
                break;
            }
        }
        if let Some(fb) = finally_block {
            let stmts = self.stmts_of(fb);
            let (entry, ex) = self.build_seq(&stmts);
            if let Some(e) = &entry {
                for x in exits.iter().chain(handler_exits.iter()) {
                    self.add_edge(x, e, EdgeRelation::FlowsTo);
                }
            }
            (Some(b_try), ex)
        } else {
            exits.extend(handler_exits);
            (Some(b_try), exits)
        }
    }
}

/// Friendly label for a control node kind.
fn label_for(kind: &str) -> String {
    if kind.starts_with("for") || kind == "enhanced_for_statement" {
        "for".to_string()
    } else if kind.starts_with("while") {
        "while".to_string()
    } else if kind.starts_with("do") {
        "do".to_string()
    } else if kind.starts_with("loop") {
        "loop".to_string()
    } else if kind.starts_with("return") {
        "return".to_string()
    } else if kind.starts_with("break") {
        "break".to_string()
    } else if kind.starts_with("continue") {
        "continue".to_string()
    } else {
        kind.to_string()
    }
}

fn named_kids<'a>(node: &Node<'a>) -> Vec<Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

fn first_named_child<'a>(node: &Node<'a>) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).next()
}

/// Build one function's CFG with block ids scoped by `func_id`.
fn build_function_cfg(fnode: &Node, name: &str, func_id: &str, spec: &CfgLangSpec) -> FunctionCfg {
    let mut ctx = Ctx {
        spec,
        func_id: func_id.to_string(),
        n: 0,
        blocks: Vec::new(),
        edges: Vec::new(),
        seen_edges: HashSet::new(),
    };
    if let Some(body) = fnode.child_by_field_name("body") {
        let stmts = ctx.stmts_of(body);
        ctx.build_seq(&stmts);
    }
    FunctionCfg {
        function: name.to_string(),
        blocks: ctx.blocks,
        edges: ctx.edges,
    }
}

// ── Indexer wiring: emit graph nodes + edges ──────────────────────────────

fn is_callable(kind: ElementKind) -> bool {
    matches!(
        kind,
        ElementKind::Function | ElementKind::Method | ElementKind::Route
    )
}

/// Node id of the innermost callable enclosing `line`, else the file node id.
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

/// Resolve intra-procedural control flow in one parsed file into graph nodes +
/// edges, ready to append to that file's `GraphChanges`. Block ids are scoped by
/// the enclosing function's graph node id so they stay unique file-wide.
/// Languages with no [`CfgLangSpec`] emit nothing.
pub fn resolve(
    file_path: &str,
    content: &str,
    parse: &ParseResult,
    builder: &GraphBuilder,
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let lang = detect_language(file_path);
    let spec = match spec_for(lang) {
        Some(s) => s,
        None => return (Vec::new(), Vec::new()),
    };
    let ts_lang = match ts_language(lang) {
        Some(l) => l,
        None => return (Vec::new(), Vec::new()),
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&ts_lang).is_err() {
        return (Vec::new(), Vec::new());
    }
    let tree = match parser.parse(content, None) {
        Some(t) => t,
        None => return (Vec::new(), Vec::new()),
    };
    let src = content.as_bytes();

    let mut fns: Vec<Node> = Vec::new();
    collect_fn_defs(tree.root_node(), &spec, &mut fns);

    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut seen_nodes: HashSet<String> = HashSet::new();
    let mut seen_edges: HashSet<(String, String, &'static str)> = HashSet::new();

    for fnode in fns {
        let name = function_name(&fnode, &spec, src);
        let start_line = fnode.start_position().row + 1;
        let func_id = enclosing_id(file_path, start_line, parse, builder);
        let cfg = build_function_cfg(&fnode, &name, &func_id, &spec);

        for b in cfg.blocks {
            if seen_nodes.insert(b.id.clone()) {
                nodes.push(GraphNode {
                    id: b.id,
                    name: b.label,
                    kind: "block".to_string(),
                    file_path: file_path.to_string(),
                    start_line: b.line,
                    end_line: b.line,
                    ..Default::default()
                });
            }
        }
        for e in cfg.edges {
            if seen_edges.insert((e.source.clone(), e.target.clone(), e.relation.as_str())) {
                edges.push(GraphEdge {
                    source_id: e.source,
                    target_id: e.target,
                    relation: e.relation,
                    target_name: None,
                    call_line: 0,
                });
            }
        }
    }

    (nodes, edges)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Does `cfg` contain an edge of `rel` between blocks labeled `from`→`to`?
    fn has_labeled_edge(cfg: &FunctionCfg, from: &str, to: &str, rel: EdgeRelation) -> bool {
        let label = |id: &str| -> String {
            cfg.blocks
                .iter()
                .find(|b| b.id == id)
                .map(|b| b.label.clone())
                .unwrap_or_default()
        };
        cfg.edges
            .iter()
            .any(|e| e.relation == rel && label(&e.source) == from && label(&e.target) == to)
    }

    fn has_rel(cfg: &FunctionCfg, rel: EdgeRelation) -> bool {
        cfg.edges.iter().any(|e| e.relation == rel)
    }

    fn one(source: &str, lang: Language) -> FunctionCfg {
        let mut all = resolve_cfg(source, lang);
        assert!(!all.is_empty(), "no function CFG produced");
        all.remove(0)
    }

    // ── Python ────────────────────────────────────────────────────────────

    #[test]
    fn cfg_python_if_else_branches() {
        let src =
            "def f(x):\n    if x > 0:\n        a = 1\n    else:\n        a = 2\n    return a\n";
        let cfg = one(src, Language::Python);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true branch {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false branch {:?}",
            cfg.edges
        );
    }

    #[test]
    fn cfg_python_try_except_throws() {
        let src = "def f():\n    try:\n        risky()\n    except ValueError:\n        handle()\n";
        let cfg = one(src, Language::Python);
        assert!(
            has_rel(&cfg, EdgeRelation::ThrowsTo),
            "throws {:?}",
            cfg.edges
        );
    }

    #[test]
    fn cfg_python_loop_backedge() {
        let src = "def f(x):\n    while x > 0:\n        x -= 1\n";
        let cfg = one(src, Language::Python);
        // Loop header flows into body and body flows back to the header.
        assert!(
            has_labeled_edge(&cfg, "while", "augmented_assignment", EdgeRelation::FlowsTo)
                && has_labeled_edge(&cfg, "augmented_assignment", "while", EdgeRelation::FlowsTo),
            "loop-back {:?} / {:?}",
            cfg.blocks,
            cfg.edges
        );
    }

    // ── JavaScript / TypeScript / TSX ────────────────────────────────────

    #[test]
    fn cfg_javascript_if_and_try() {
        let src = "function f(x) {\n  if (x > 0) { a = 1; } else { a = 2; }\n  try { risky(); } catch (e) { handle(e); }\n}\n";
        let cfg = one(src, Language::JavaScript);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::ThrowsTo),
            "throws {:?}",
            cfg.edges
        );
    }

    #[test]
    fn cfg_typescript_if_else() {
        let src =
            "function f(x: number) {\n  if (x > 0) { a = 1; } else { a = 2; }\n  return a;\n}\n";
        let cfg = one(src, Language::TypeScript);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
    }

    #[test]
    fn cfg_tsx_if_else() {
        let src = "function f(x: number) {\n  if (x > 0) { a = 1; } else { a = 2; }\n}\n";
        let cfg = one(src, Language::Tsx);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
    }

    // ── Rust ──────────────────────────────────────────────────────────────

    #[test]
    fn cfg_rust_if_else_and_loop() {
        let src = "fn f(x: i32) -> i32 {\n    if x > 0 { a = 1; } else { a = 2; }\n    while x > 0 { x -= 1; }\n    return a;\n}\n";
        let cfg = one(src, Language::Rust);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
        // Rust has no exceptions — never a THROWS_TO edge.
        assert!(!has_rel(&cfg, EdgeRelation::ThrowsTo), "no throws in rust");
    }

    // ── Go ────────────────────────────────────────────────────────────────

    #[test]
    fn cfg_go_if_else() {
        let src = "func f(x int) int {\n\tif x > 0 {\n\t\ta = 1\n\t} else {\n\t\ta = 2\n\t}\n\treturn a\n}\n";
        let cfg = one(src, Language::Go);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
    }

    // ── Java ──────────────────────────────────────────────────────────────

    #[test]
    fn cfg_java_if_and_try() {
        let src = "class C {\n  int f(int x) {\n    if (x > 0) { a = 1; } else { a = 2; }\n    try { risky(); } catch (Exception e) { handle(e); }\n    return a;\n  }\n}\n";
        let cfg = one(src, Language::Java);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::ThrowsTo),
            "throws {:?}",
            cfg.edges
        );
    }

    // ── Newly modelled languages ──────────────────────────────────────────

    #[test]
    fn cfg_c_if_else() {
        let src =
            "int f(int x) {\n  if (x) { return 1; } else { return 2; }\n  while (x) { x--; }\n}\n";
        let cfg = one(src, Language::C);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
    }

    #[test]
    fn cfg_cpp_if_and_try() {
        let src = "int f(int x) {\n  if (x) { return 1; } else { return 2; }\n  try { g(); } catch (int e) { h(); }\n}\n";
        let cfg = one(src, Language::Cpp);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::ThrowsTo),
            "throws {:?}",
            cfg.edges
        );
    }

    #[test]
    fn cfg_csharp_if_and_try() {
        let src = "class C {\n  int F(int x) {\n    if (x > 0) { return 1; } else { return 2; }\n    try { G(); } catch (System.Exception e) { H(); } finally { K(); }\n  }\n}\n";
        let cfg = one(src, Language::CSharp);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::ThrowsTo),
            "throws {:?}",
            cfg.edges
        );
    }

    #[test]
    fn cfg_php_if_and_try() {
        let src = "<?php\nfunction f($x) {\n  if ($x) { return 1; } else { return 2; }\n  try { g(); } catch (E $e) { h(); } finally { k(); }\n}\n";
        let cfg = one(src, Language::Php);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::ThrowsTo),
            "throws {:?}",
            cfg.edges
        );
    }

    #[test]
    fn cfg_ruby_if_else() {
        let src = "def f(x)\n  if x > 0\n    a = 1\n  else\n    a = 2\n  end\nend\n";
        let cfg = one(src, Language::Ruby);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
    }

    #[test]
    fn cfg_lua_if_else() {
        let src =
            "function f(x)\n  if x > 0 then\n    return 1\n  else\n    return 2\n  end\nend\n";
        let cfg = one(src, Language::Lua);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
    }

    #[test]
    fn cfg_scala_if_and_try() {
        let src = "def f(x: Int): Int = {\n  if (x > 0) { return 1 } else { return 2 }\n  try { g() } finally { k() }\n}\n";
        let cfg = one(src, Language::Scala);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
    }

    #[test]
    fn cfg_dart_if_else_and_loop() {
        // Dart exception flow is intentionally unmodelled (catch body is a sibling
        // of the clause marker); if/loops model cleanly through the nested body.
        let src = "int f(int x) {\n  if (x > 0) { return 1; } else { return 2; }\n  while (x > 0) { g(); }\n}\n";
        let cfg = one(src, Language::Dart);
        assert!(
            has_rel(&cfg, EdgeRelation::TrueBranch),
            "true {:?}",
            cfg.edges
        );
        assert!(
            has_rel(&cfg, EdgeRelation::FalseBranch),
            "false {:?}",
            cfg.edges
        );
    }

    // ── Gating + indexer emission ─────────────────────────────────────────

    #[test]
    fn cfg_unsupported_language_emits_nothing() {
        assert!(spec_for(Language::Bash).is_none());
        assert!(spec_for(Language::Swift).is_none());
        assert!(resolve_cfg("x=1\n", Language::Bash).is_empty());
    }

    #[test]
    fn cfg_resolve_emits_block_nodes_and_branch_edges() {
        use crate::parser::CodeElement;
        let content =
            "def f(x):\n    if x > 0:\n        a = 1\n    else:\n        a = 2\n    return a\n";
        let parse = ParseResult {
            file_path: "svc/a.py".to_string(),
            language: Language::Python,
            elements: vec![CodeElement {
                name: "f".to_string(),
                kind: ElementKind::Function,
                start_line: 1,
                end_line: 6,
                ..Default::default()
            }],
            imports: vec![],
            calls: vec![],
        };
        let builder = GraphBuilder::new();
        let (nodes, edges) = resolve("svc/a.py", content, &parse, &builder);

        let src_id = builder.node_id_for("svc/a.py", &parse.elements[0], &parse.elements);
        let prefix = format!("cfgblk:{}:", src_id);
        assert!(
            nodes
                .iter()
                .any(|n| n.id.starts_with(&prefix) && n.kind == "block"),
            "expected block nodes, got {:?}",
            nodes
        );
        assert!(
            edges.iter().any(|e| e.relation == EdgeRelation::TrueBranch),
            "expected TRUE_BRANCH edge, got {:?}",
            edges
        );
        assert!(
            edges
                .iter()
                .any(|e| e.relation == EdgeRelation::FalseBranch),
            "expected FALSE_BRANCH edge, got {:?}",
            edges
        );
    }

    #[test]
    fn cfg_resolve_unsupported_file_is_empty() {
        use crate::parser::CodeElement;
        let parse = ParseResult {
            file_path: "a.sh".to_string(),
            language: Language::Bash,
            elements: vec![CodeElement::default()],
            imports: vec![],
            calls: vec![],
        };
        let builder = GraphBuilder::new();
        let (nodes, edges) = resolve("a.sh", "x=1\n", &parse, &builder);
        assert!(nodes.is_empty() && edges.is_empty());
    }
}
