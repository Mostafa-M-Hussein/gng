//! Graph builder - converts parsed code into graph nodes and edges.

use crate::parser::{CodeElement, ElementKind, ParseResult};
use std::collections::HashSet;

/// A node in the code graph
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct GraphNode {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub file_path: String,
    pub start_line: usize,
    pub end_line: usize,
    // Semantic analysis fields
    pub start_col: usize,
    pub end_col: usize,
    pub signature: Option<String>,
    pub return_type: Option<String>,
    pub decorators: Vec<String>,
    pub framework_role: Option<String>,
}

/// An edge in the code graph
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GraphEdge {
    pub source_id: String,
    pub target_id: String,
    pub relation: EdgeRelation,
    /// Original callee name for cross-file CALLS resolution (e.g., "compress", "Compressor::compress")
    pub target_name: Option<String>,
    /// For CALLS edges: 1-indexed source line of the call expression in the
    /// caller's file. 0 when not applicable (CONTAINS, IMPORTS, etc.).
    pub call_line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum EdgeRelation {
    Contains,         // File contains class/function
    Calls,            // Function calls another function
    Imports,          // File imports module
    Extends,          // Class extends another
    Implements,       // Class implements interface
    HasMethod,        // Class has method
    HandlesRoute,     // Function handles HTTP route
    Injects,          // Dependency injection
    UsesType,         // Uses a type/interface
    References,       // Generic reference to symbol
    DefUse,           // Intra-function data flow: a variable definition reaches a use
    FlowsTo,          // Value flows from one position/symbol to another
    ReadsEnvVar,      // Function reads an environment variable
    ReadsConfig,      // Function reads a config key
    ReferencesSecret, // Function references a secret-looking key
    TrueBranch,       // Control-flow: conditional true/then edge
    FalseBranch,      // Control-flow: conditional false/else edge
    ThrowsTo,         // Control-flow: try region can throw to a handler
    ReadsTable,       // DB lineage: function reads (SELECT/FROM/JOIN) a table
    WritesTable,      // DB lineage: function writes (INSERT/UPDATE/DELETE) a table
    AltersTable,      // DB lineage: function alters (CREATE/ALTER/DROP) a table
    OwnedBy,          // Ownership: file → owner (CODEOWNERS)
    GovernedBy,
    Taints,
    AuthoredBy, // Policy: file/path → policy rule (.gng/policy.toml)
}

impl EdgeRelation {
    pub fn as_str(&self) -> &'static str {
        match self {
            EdgeRelation::Contains => "CONTAINS",
            EdgeRelation::Calls => "CALLS",
            EdgeRelation::Imports => "IMPORTS",
            EdgeRelation::Extends => "EXTENDS",
            EdgeRelation::Implements => "IMPLEMENTS",
            EdgeRelation::HasMethod => "HAS_METHOD",
            EdgeRelation::HandlesRoute => "HANDLES_ROUTE",
            EdgeRelation::Injects => "INJECTS",
            EdgeRelation::UsesType => "USES_TYPE",
            EdgeRelation::References => "REFERENCES",
            EdgeRelation::DefUse => "DEF_USE",
            EdgeRelation::FlowsTo => "FLOWS_TO",
            EdgeRelation::ReadsEnvVar => "READS_ENV_VAR",
            EdgeRelation::ReadsConfig => "READS_CONFIG",
            EdgeRelation::ReferencesSecret => "REFERENCES_SECRET",
            EdgeRelation::TrueBranch => "TRUE_BRANCH",
            EdgeRelation::FalseBranch => "FALSE_BRANCH",
            EdgeRelation::ThrowsTo => "THROWS_TO",
            EdgeRelation::ReadsTable => "READS_TABLE",
            EdgeRelation::WritesTable => "WRITES_TABLE",
            EdgeRelation::AltersTable => "ALTERS_TABLE",
            EdgeRelation::OwnedBy => "OWNED_BY",
            EdgeRelation::GovernedBy => "GOVERNED_BY",
            EdgeRelation::Taints => "TAINTS",
            EdgeRelation::AuthoredBy => "AUTHORED_BY",
        }
    }
}

/// Graph changes for a single file
#[derive(Debug, Clone)]
pub struct GraphChanges {
    pub file_path: String,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
}

/// Builds graph nodes and edges from parsed code
pub struct GraphBuilder;

impl GraphBuilder {
    pub fn new() -> Self {
        Self
    }

    /// Build graph changes from a parse result
    pub fn build(&self, result: &ParseResult) -> GraphChanges {
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        let mut seen_nodes: HashSet<String> = HashSet::new();

        // Use consistent ID for file node (same format as make_element_id)
        let file_id = self.make_element_id(&result.file_path, &result.file_path, ElementKind::File);

        // Create nodes for each code element
        for element in &result.elements {
            let node_id = self.element_node_id(&result.file_path, element, &result.elements);

            if seen_nodes.insert(node_id.clone()) {
                nodes.push(GraphNode {
                    id: node_id.clone(),
                    name: element.name.clone(),
                    kind: element.kind.as_str().to_string(),
                    file_path: result.file_path.clone(),
                    start_line: element.start_line,
                    end_line: element.end_line,
                    start_col: element.start_col,
                    end_col: element.end_col,
                    signature: element.signature.clone(),
                    return_type: element.return_type.clone(),
                    decorators: element.decorators.iter().map(|d| d.name.clone()).collect(),
                    framework_role: element.framework_role.as_ref().map(|r| format!("{:?}", r)),
                });

                // Create containment edges
                match element.kind {
                    ElementKind::File => {}
                    ElementKind::Class
                    | ElementKind::Struct
                    | ElementKind::Enum
                    | ElementKind::Interface
                    | ElementKind::Controller
                    | ElementKind::Service
                    | ElementKind::Repository
                    | ElementKind::Type => {
                        // Check for inheritance markers emitted by language walkers:
                        //   "Type::impl::Trait"      → Rust trait impl  → IMPLEMENTS
                        //   "Type::implements::Iface" → OOP implements   → IMPLEMENTS
                        //   "Type::extends::Parent"   → OOP extends      → EXTENDS
                        if element.name.contains("::impl::") && !element.references.is_empty() {
                            // Rust: Create IMPLEMENTS edge: Type → Trait
                            if let Some(parent) = &element.parent {
                                let parent_id = self.make_element_id(
                                    &result.file_path,
                                    parent,
                                    ElementKind::Struct,
                                );
                                let trait_name = &element.references[0];
                                // Target is the trait — may be in another file, use name-based resolution
                                edges.push(GraphEdge {
                                    source_id: parent_id,
                                    target_id: format!("trait_{}", trait_name.to_lowercase()),
                                    relation: EdgeRelation::Implements,
                                    target_name: Some(trait_name.clone()),
                                    call_line: 0,
                                });
                            }
                        } else if element.name.contains("::implements::")
                            && !element.references.is_empty()
                        {
                            // OOP languages: Create IMPLEMENTS edge: Class/Struct → Interface
                            if let Some(parent) = &element.parent {
                                let parent_kind =
                                    self.resolve_parent_kind(parent, &result.elements);
                                let parent_id =
                                    self.make_element_id(&result.file_path, parent, parent_kind);
                                let iface_name = &element.references[0];
                                edges.push(GraphEdge {
                                    source_id: parent_id,
                                    target_id: format!("interface_{}", iface_name.to_lowercase()),
                                    relation: EdgeRelation::Implements,
                                    target_name: Some(iface_name.clone()),
                                    call_line: 0,
                                });
                            }
                        } else if element.name.contains("::extends::")
                            && !element.references.is_empty()
                        {
                            // OOP/Go languages: Create EXTENDS edge: Class/Struct → Superclass/embedded struct
                            if let Some(parent) = &element.parent {
                                let parent_kind =
                                    self.resolve_parent_kind(parent, &result.elements);
                                let parent_id =
                                    self.make_element_id(&result.file_path, parent, parent_kind);
                                let super_name = &element.references[0];
                                // Target prefix mirrors the actual kind of the supertype; for Go
                                // embedded structs the target is also a struct, not a class.
                                let target_prefix = parent_kind.as_str().to_lowercase();
                                edges.push(GraphEdge {
                                    source_id: parent_id,
                                    target_id: format!(
                                        "{}_{}",
                                        target_prefix,
                                        super_name.to_lowercase()
                                    ),
                                    relation: EdgeRelation::Extends,
                                    target_name: Some(super_name.clone()),
                                    call_line: 0,
                                });
                            }
                        } else {
                            // File contains class/struct/enum/interface/controller/service/etc
                            edges.push(GraphEdge {
                                source_id: file_id.clone(),
                                target_id: node_id.clone(),
                                relation: EdgeRelation::Contains,
                                target_name: None,
                                call_line: 0,
                            });
                        }
                    }
                    ElementKind::Function => {
                        if let Some(parent) = &element.parent {
                            let parent_id =
                                self.make_element_id(&result.file_path, parent, ElementKind::Class);
                            edges.push(GraphEdge {
                                source_id: parent_id,
                                target_id: node_id.clone(),
                                relation: EdgeRelation::HasMethod,
                                target_name: None,
                                call_line: 0,
                            });
                        } else {
                            edges.push(GraphEdge {
                                source_id: file_id.clone(),
                                target_id: node_id.clone(),
                                relation: EdgeRelation::Contains,
                                target_name: None,
                                call_line: 0,
                            });
                        }
                    }
                    ElementKind::Method | ElementKind::Route => {
                        if let Some(parent) = &element.parent {
                            // A nested function/closure is parsed as a Method whose parent
                            // is the *enclosing function* (e.g. the `app` closure returned
                            // by `get_request_handler`). Parking it under a synthesized
                            // class left the real function with no outgoing edge, so
                            // down-traces and route-traces (which follow CALLS) dead-ended
                            // at the closure boundary. The enclosing scope can be a top-level
                            // function OR a class method (e.g. the `decorator` factory
                            // nested in the `api_route` method). When the parent is a
                            // callable, emit a CALLS edge enclosing -> closure so
                            // traversals descend; otherwise keep class HAS_METHOD.
                            if matches!(
                                self.resolve_parent_kind(parent, &result.elements),
                                ElementKind::Function | ElementKind::Method
                            ) {
                                let parent_id = self.enclosing_callable_id(
                                    &result.file_path,
                                    parent,
                                    element.start_line,
                                    &result.elements,
                                );
                                edges.push(GraphEdge {
                                    source_id: parent_id,
                                    target_id: node_id.clone(),
                                    relation: EdgeRelation::Calls,
                                    target_name: Some(element.name.clone()),
                                    call_line: element.start_line,
                                });
                            } else {
                                let parent_id = self.make_element_id(
                                    &result.file_path,
                                    parent,
                                    ElementKind::Class,
                                );
                                edges.push(GraphEdge {
                                    source_id: parent_id,
                                    target_id: node_id.clone(),
                                    relation: EdgeRelation::HasMethod,
                                    target_name: None,
                                    call_line: 0,
                                });
                            }
                        }
                        // Route elements carry their handler name in
                        // references[0] (see parser.rs::detect_js_route_call).
                        // Empty string = inline arrow / unresolved handler →
                        // point at the file node so render_route_map still
                        // draws an edge from the route to *something*.
                        if element.kind == ElementKind::Route {
                            let handler =
                                element.references.first().map(|s| s.as_str()).unwrap_or("");
                            let handler_id = if handler.is_empty() {
                                file_id.clone()
                            } else {
                                self.resolve_callee_id(&result.file_path, handler, &result.elements)
                            };
                            edges.push(GraphEdge {
                                source_id: node_id.clone(),
                                target_id: handler_id,
                                relation: EdgeRelation::HandlesRoute,
                                target_name: Some(handler.to_string()),
                                call_line: 0,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        // Create call edges — resolve callees against known elements
        for c in &result.calls {
            let caller_id =
                self.find_caller_id(&result.file_path, &c.caller, &result.elements, c.line);
            let callee_id = self.resolve_callee_id(&result.file_path, &c.callee, &result.elements);

            edges.push(GraphEdge {
                source_id: caller_id,
                target_id: callee_id,
                relation: EdgeRelation::Calls,
                target_name: Some(c.callee.clone()),
                call_line: c.line,
            });
        }

        // Create import edges
        for import in &result.imports {
            let import_id = self.make_import_id(import);

            // Strip embedded quotes/newlines from the displayed name. The
            // raw tree-sitter node text for a Go import statement is
            // `import "fmt"` — the embedded quotes break Cozo's string
            // parser even when JSON-escaped. Same for multi-line imports.
            let display_name: String = import
                .chars()
                .map(|c| match c {
                    '"' | '\'' | '`' => ' ',
                    c if c.is_control() => ' ',
                    c => c,
                })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");

            // Only create import node if it's meaningful
            if !import.is_empty() {
                nodes.push(GraphNode {
                    id: import_id.clone(),
                    name: display_name,
                    kind: "IMPORT".to_string(),
                    file_path: result.file_path.clone(),
                    start_line: 0,
                    end_line: 0,
                    ..Default::default()
                });

                edges.push(GraphEdge {
                    source_id: file_id.clone(),
                    target_id: import_id,
                    relation: EdgeRelation::Imports,
                    target_name: None,
                    call_line: 0,
                });
            }
        }

        // File-based routing: Astro + Next.js app router. The renderer keys
        // on (ROUTE node, HANDLES_ROUTE → handler) — for these frameworks
        // the "handler" is the file itself, so we point the edge at file_id.
        if let Some((method, route_path)) = derive_file_route(&result.file_path) {
            let route_name = format!("{} {}", method, route_path);
            let route_id = format!(
                "fileroute_{}_{}",
                method.to_lowercase(),
                self.make_id(&format!("{}{}", route_path, result.file_path))
            );
            nodes.push(GraphNode {
                id: route_id.clone(),
                name: route_name,
                kind: "ROUTE".to_string(),
                file_path: result.file_path.clone(),
                start_line: 0,
                end_line: 0,
                framework_role: Some("FileRoute".to_string()),
                ..Default::default()
            });
            edges.push(GraphEdge {
                source_id: route_id,
                target_id: file_id.clone(),
                relation: EdgeRelation::HandlesRoute,
                target_name: None,
                call_line: 0,
            });
        }

        GraphChanges {
            file_path: result.file_path.clone(),
            nodes,
            edges,
        }
    }

    fn make_id(&self, path: &str) -> String {
        // Create a clean ID from path
        path.replace(['/', '\\', '.', '-', ' '], "_").to_lowercase()
    }

    /// Node id for an element, disambiguated when its `(name, kind)` is not unique
    /// within the file. Unique names keep the legacy `<file>_<kind>_<name>` id so
    /// existing edges and name-based queries are unaffected; a collision appends
    /// `__l<start_line>` so each definition becomes a distinct node instead of
    /// collapsing (which dropped real callers/callsites — see find_caller_id).
    /// Node id of the function or method that lexically encloses a nested
    /// definition starting at `child_line`. Picks the same-named enclosing
    /// callable with the greatest start line at or before the child, so a
    /// closure (e.g. the `decorator` factory inside the `api_route` method) is
    /// attributed to its real enclosing scope instead of a synthesized class.
    fn enclosing_callable_id(
        &self,
        file_path: &str,
        parent: &str,
        child_line: usize,
        elements: &[CodeElement],
    ) -> String {
        let is_callable = |k: ElementKind| matches!(k, ElementKind::Function | ElementKind::Method);
        elements
            .iter()
            .filter(|e| e.name == parent && is_callable(e.kind) && e.start_line <= child_line)
            .max_by_key(|e| e.start_line)
            .or_else(|| {
                elements
                    .iter()
                    .find(|e| e.name == parent && is_callable(e.kind))
            })
            .map(|pe| self.element_node_id(file_path, pe, elements))
            .unwrap_or_else(|| self.make_element_id(file_path, parent, ElementKind::Function))
    }

    fn element_node_id(
        &self,
        file_path: &str,
        element: &CodeElement,
        all: &[CodeElement],
    ) -> String {
        let base = self.make_element_id(file_path, &element.name, element.kind);
        let collides = all
            .iter()
            .filter(|e| e.kind == element.kind && e.name == element.name)
            .count()
            > 1;
        if collides {
            format!("{}__l{}", base, element.start_line)
        } else {
            base
        }
    }

    fn make_element_id(&self, file_path: &str, name: &str, kind: ElementKind) -> String {
        let file_id = self.make_id(file_path);
        let clean_name = name.replace(['/', '\\', '.', '-', ' '], "_").to_lowercase();
        format!(
            "{}_{}_{}",
            file_id,
            kind.as_str().to_lowercase(),
            clean_name
        )
    }

    /// Look up the actual ElementKind of a named parent element from the current
    /// file's parsed elements.  Falls back to ElementKind::Class so that OOP
    /// languages (Python, Java, JS/TS) are unaffected when no match is found.
    fn resolve_parent_kind(&self, parent_name: &str, elements: &[CodeElement]) -> ElementKind {
        elements
            .iter()
            .find(|e| e.name == parent_name)
            .map(|e| e.kind)
            .unwrap_or(ElementKind::Class)
    }

    fn find_caller_id(
        &self,
        file_path: &str,
        caller: &str,
        elements: &[CodeElement],
        call_line: usize,
    ) -> String {
        // Among elements that share the caller name, pick the one that encloses
        // the call site (greatest start line at or before the call). Same-named
        // methods/closures in one file — `__init__` across several classes, or two
        // closures both named `app` — would otherwise collapse onto a single node
        // and silently drop every callsite after the first.
        let enclosing = elements
            .iter()
            .filter(|e| e.name == caller && e.start_line <= call_line)
            .max_by_key(|e| e.start_line);
        match enclosing.or_else(|| elements.iter().find(|e| e.name == caller)) {
            Some(elem) => self.element_node_id(file_path, elem, elements),
            // Fall back to file if caller not found
            None => self.make_id(file_path),
        }
    }

    /// Resolve a callee to an existing element ID if possible.
    /// Tries: exact name match → method name after :: → fallback to generic call ID.
    fn resolve_callee_id(&self, file_path: &str, callee: &str, elements: &[CodeElement]) -> String {
        // 1. Exact match against element names
        for elem in elements {
            if elem.name == callee {
                return self.element_node_id(file_path, elem, elements);
            }
        }

        // 2. For qualified names like "Type::method", try matching just the method name
        if let Some(method) = callee.split("::").last() {
            for elem in elements {
                if elem.name == method {
                    return self.element_node_id(file_path, elem, elements);
                }
            }
        }

        // 3. For chained calls, try partial match
        let base_name = callee.split(&['.', ':'][..]).next_back().unwrap_or(callee);
        for elem in elements {
            if elem.name == base_name {
                return self.element_node_id(file_path, elem, elements);
            }
        }

        // 4. Fallback: create an unresolved reference ID (cross-file calls).
        // Keep only [a-z0-9_]; collapse runs of separators. Multi-line method
        // chains can otherwise smuggle newlines + quotes into the ID, which
        // breaks the downstream Datalog escape.
        let clean: String = callee
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        let mut compact = String::with_capacity(clean.len());
        let mut prev_us = false;
        for c in clean.chars() {
            if c == '_' {
                if !prev_us {
                    compact.push(c);
                }
                prev_us = true;
            } else {
                compact.push(c);
                prev_us = false;
            }
        }
        format!("call_{}", compact.trim_matches('_'))
    }

    /// Public accessor: node id for an element within its file's element set.
    /// Used by `config_resolver` to attribute config/env reads to the enclosing
    /// function/method node using the exact same id scheme as CALLS edges.
    pub fn node_id_for(
        &self,
        file_path: &str,
        element: &CodeElement,
        all: &[CodeElement],
    ) -> String {
        self.element_node_id(file_path, element, all)
    }

    /// Public accessor: the file node id for a path (fallback attribution target
    /// for module-level config reads with no enclosing function).
    pub fn file_node_id(&self, file_path: &str) -> String {
        self.make_element_id(file_path, file_path, ElementKind::File)
    }

    fn make_import_id(&self, import: &str) -> String {
        let clean = import
            .replace(['/', '\\', '.', '-', ' ', '\'', '"', ';'], "_")
            .to_lowercase();
        format!("import_{}", clean)
    }
}

impl Default for GraphBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Path-based route derivation for file-based routers (Astro + Next.js app).
/// Returns ("GET", "/dashboard") for `src/pages/dashboard/index.astro`, etc.
/// None for files that don't sit under a recognised routing directory.
fn derive_file_route(file_path: &str) -> Option<(&'static str, String)> {
    let norm = file_path.replace('\\', "/");
    let lower = norm.to_lowercase();

    // Decide framework by file convention. Astro: any `.astro` file under
    // `pages/`. Next.js app router: a file literally named `page.{ts,tsx,js,jsx}`
    // under `app/`. Next.js pages router: any file under `pages/` with a JS/TS
    // extension (excluding `_app`, `_document`, `_error`, `api/`-handled-elsewhere).
    let is_astro = lower.ends_with(".astro");
    let file_name = norm.rsplit('/').next().unwrap_or("");
    let is_next_app_page = matches!(file_name, "page.tsx" | "page.ts" | "page.jsx" | "page.js");
    if !is_astro && !is_next_app_page {
        return None;
    }

    // Find the routing directory anchor and slice forward.
    let anchors: &[&str] = if is_astro {
        &["/pages/", "pages/"]
    } else {
        &["/app/", "app/"]
    };
    let mut after = None;
    for a in anchors {
        if let Some(idx) = norm.find(a) {
            after = Some(&norm[idx + a.len()..]);
            break;
        }
    }
    let rest = after?;

    // Strip the filename. For Next app router we drop `page.tsx` etc; for
    // Astro we drop the extension only.
    let route_body = if is_next_app_page {
        match rest.rfind('/') {
            Some(slash) => &rest[..slash],
            None => "",
        }
    } else {
        match rest.rfind('.') {
            Some(dot) => &rest[..dot],
            None => rest,
        }
    };

    // Translate routing tokens:
    //   `index`            → "" (collapses to parent)
    //   `[id]`             → ":id"
    //   `[...slug]`        → "*"
    //   `(group)`          → "" (Next.js route groups don't appear in URL)
    let segments: Vec<String> = route_body
        .split('/')
        .filter_map(|seg| {
            if seg.is_empty() || seg == "index" {
                return None;
            }
            if seg.starts_with('(') && seg.ends_with(')') {
                return None;
            }
            if let Some(inner) = seg.strip_prefix("[...").and_then(|s| s.strip_suffix(']')) {
                let _ = inner;
                return Some("*".to_string());
            }
            if let Some(inner) = seg.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                return Some(format!(":{}", inner));
            }
            Some(seg.to_string())
        })
        .collect();

    let path = if segments.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", segments.join("/"))
    };
    Some(("GET", path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::CallSite;

    #[test]
    fn authored_by_relation_serializes() {
        assert_eq!(EdgeRelation::AuthoredBy.as_str(), "AUTHORED_BY");
    }

    #[test]
    fn taints_relation_serializes() {
        assert_eq!(EdgeRelation::Taints.as_str(), "TAINTS");
    }
    use crate::parser::{CodeElement, ElementKind};

    fn make_element(name: &str, kind: ElementKind) -> CodeElement {
        CodeElement {
            name: name.to_string(),
            kind,
            start_line: 0,
            end_line: 10,
            parent: None,
            ..Default::default()
        }
    }

    #[test]
    fn test_resolve_callee_exact_match() {
        let builder = GraphBuilder::new();
        let elements = vec![
            make_element("compress", ElementKind::Method),
            make_element("new", ElementKind::Function),
        ];
        let id = builder.resolve_callee_id("src/test.rs", "compress", &elements);
        assert!(
            id.contains("compress"),
            "Should resolve exact match: {}",
            id
        );
        assert!(!id.starts_with("call_"), "Should not be unresolved: {}", id);
    }

    #[test]
    fn test_resolve_callee_qualified_name() {
        let builder = GraphBuilder::new();
        let elements = vec![make_element("compress", ElementKind::Method)];
        // "Compressor::compress" should resolve to the "compress" element
        let id = builder.resolve_callee_id("src/test.rs", "Compressor::compress", &elements);
        assert!(
            id.contains("compress"),
            "Should resolve qualified name: {}",
            id
        );
        assert!(!id.starts_with("call_"), "Should not be unresolved: {}", id);
    }

    #[test]
    fn test_resolve_callee_unresolved_fallback() {
        let builder = GraphBuilder::new();
        let elements = vec![make_element("something_else", ElementKind::Function)];
        let id = builder.resolve_callee_id("src/test.rs", "nonexistent", &elements);
        assert!(
            id.starts_with("call_"),
            "Unresolved should start with call_: {}",
            id
        );
    }

    #[test]
    fn test_graph_edge_has_target_name() {
        let edge = GraphEdge {
            source_id: "a".to_string(),
            target_id: "b".to_string(),
            relation: EdgeRelation::Calls,
            target_name: Some("compress".to_string()),
            call_line: 0,
        };
        assert_eq!(edge.target_name.as_deref(), Some("compress"));
    }

    #[test]
    fn test_build_creates_calls_with_target_name() {
        let builder = GraphBuilder::new();
        let result = crate::parser::ParseResult {
            file_path: "src/test.rs".to_string(),
            language: crate::config::Language::Rust,
            elements: vec![
                make_element("src/test.rs", ElementKind::File),
                make_element("caller_fn", ElementKind::Function),
            ],
            imports: vec![],
            calls: vec![CallSite::new(
                "caller_fn".to_string(),
                "callee_fn".to_string(),
                42,
            )],
        };
        let changes = builder.build(&result);
        let calls_edge = changes
            .edges
            .iter()
            .find(|e| e.relation == EdgeRelation::Calls);
        assert!(calls_edge.is_some(), "Should have a CALLS edge");
        assert!(
            calls_edge.unwrap().target_name.is_some(),
            "CALLS edge should have target_name"
        );
    }

    #[test]
    fn test_same_named_methods_do_not_collapse_callers() {
        // Two classes each define `init`, both calling the same unique `target`.
        // Before scope-disambiguation these collapsed to one caller node and the
        // second callsite was lost; now each must be a distinct caller.
        let builder = GraphBuilder::new();
        let mut m1 = make_element("init", ElementKind::Method);
        m1.start_line = 10;
        m1.end_line = 20;
        let mut m2 = make_element("init", ElementKind::Method);
        m2.start_line = 30;
        m2.end_line = 40;
        let target = make_element("target", ElementKind::Function);
        let result = crate::parser::ParseResult {
            file_path: "src/routing.py".to_string(),
            language: crate::config::Language::Python,
            elements: vec![
                make_element("src/routing.py", ElementKind::File),
                m1,
                m2,
                target,
            ],
            imports: vec![],
            calls: vec![
                CallSite::new("init".to_string(), "target".to_string(), 15),
                CallSite::new("init".to_string(), "target".to_string(), 35),
            ],
        };
        let changes = builder.build(&result);
        let callers: std::collections::HashSet<_> = changes
            .edges
            .iter()
            .filter(|e| e.relation == EdgeRelation::Calls)
            .map(|e| e.source_id.clone())
            .collect();
        assert_eq!(
            callers.len(),
            2,
            "both `init` methods must be distinct callers, got: {:?}",
            callers
        );
        // And both caller nodes must exist (no collapse via seen_nodes).
        let init_nodes = changes.nodes.iter().filter(|n| n.name == "init").count();
        assert_eq!(init_nodes, 2, "expected two distinct `init` nodes");
    }

    #[test]
    fn test_nested_function_links_to_enclosing_function_not_phantom_class() {
        // A closure (`inner`) parsed as a Method whose parent is the function
        // `outer` must be reachable from `outer` via CALLS — not parked under a
        // synthesized `outer` class — so down-traces descend into the closure body
        // (the FastAPI request-path `get_request_handler` -> `app` case).
        let builder = GraphBuilder::new();
        let mut outer = make_element("outer", ElementKind::Function);
        outer.start_line = 0;
        outer.end_line = 50;
        let mut inner = make_element("inner", ElementKind::Method);
        inner.parent = Some("outer".to_string());
        inner.start_line = 10;
        inner.end_line = 40;
        let leaf = make_element("leaf", ElementKind::Function);
        let result = crate::parser::ParseResult {
            file_path: "src/x.py".to_string(),
            language: crate::config::Language::Python,
            elements: vec![
                make_element("src/x.py", ElementKind::File),
                outer,
                inner,
                leaf,
            ],
            imports: vec![],
            calls: vec![CallSite::new("inner".to_string(), "leaf".to_string(), 20)],
        };
        let changes = builder.build(&result);
        let outer_id = builder.make_element_id("src/x.py", "outer", ElementKind::Function);
        let inner_id = builder.make_element_id("src/x.py", "inner", ElementKind::Method);
        assert!(
            changes
                .edges
                .iter()
                .any(|e| e.relation == EdgeRelation::Calls
                    && e.source_id == outer_id
                    && e.target_id == inner_id),
            "enclosing function must reach the closure via CALLS, edges: {:?}",
            changes.edges
        );
        assert!(
            !changes
                .edges
                .iter()
                .any(|e| e.source_id.contains("_class_outer")),
            "must not synthesize a phantom class node for a function"
        );
    }

    #[test]
    fn test_decorator_factory_in_method_links_to_method_not_phantom_class() {
        // `decorator` is a closure nested in the `api_route` *method* (the
        // FastAPI decorator-factory pattern). It must be reachable from
        // `api_route` via CALLS, with no phantom `api_route` class node.
        let builder = GraphBuilder::new();
        let mut cls = make_element("Router", ElementKind::Class);
        cls.start_line = 0;
        cls.end_line = 80;
        let mut api_route = make_element("api_route", ElementKind::Method);
        api_route.parent = Some("Router".to_string());
        api_route.start_line = 10;
        api_route.end_line = 50;
        let mut decorator = make_element("decorator", ElementKind::Method);
        decorator.parent = Some("api_route".to_string());
        decorator.start_line = 20;
        decorator.end_line = 40;
        let add_api_route = make_element("add_api_route", ElementKind::Function);
        let result = crate::parser::ParseResult {
            file_path: "src/routing.py".to_string(),
            language: crate::config::Language::Python,
            elements: vec![
                make_element("src/routing.py", ElementKind::File),
                cls,
                api_route,
                decorator,
                add_api_route,
            ],
            imports: vec![],
            calls: vec![CallSite::new(
                "decorator".to_string(),
                "add_api_route".to_string(),
                30,
            )],
        };
        let changes = builder.build(&result);
        let api_route_id =
            builder.make_element_id("src/routing.py", "api_route", ElementKind::Method);
        let decorator_id =
            builder.make_element_id("src/routing.py", "decorator", ElementKind::Method);
        assert!(
            changes
                .edges
                .iter()
                .any(|e| e.relation == EdgeRelation::Calls
                    && e.source_id == api_route_id
                    && e.target_id == decorator_id),
            "method must reach its nested closure via CALLS, edges: {:?}",
            changes.edges
        );
        assert!(
            !changes
                .edges
                .iter()
                .any(|e| e.source_id.contains("_class_api_route")),
            "must not synthesize a phantom class for the api_route method"
        );
    }

    #[test]
    fn test_route_element_emits_handles_route_edge_to_handler() {
        let builder = GraphBuilder::new();
        let mut route = make_element("GET /users/:id", ElementKind::Route);
        route.references = vec!["getUser".to_string()];
        let result = crate::parser::ParseResult {
            file_path: "src/server.ts".to_string(),
            language: crate::config::Language::TypeScript,
            elements: vec![
                make_element("src/server.ts", ElementKind::File),
                make_element("getUser", ElementKind::Function),
                route,
            ],
            imports: vec![],
            calls: vec![],
        };
        let changes = builder.build(&result);
        let route_edge = changes
            .edges
            .iter()
            .find(|e| e.relation == EdgeRelation::HandlesRoute);
        assert!(
            route_edge.is_some(),
            "Expected a HANDLES_ROUTE edge, got: {:?}",
            changes
                .edges
                .iter()
                .map(|e| format!("{:?}", e.relation))
                .collect::<Vec<_>>()
        );
        let e = route_edge.unwrap();
        assert!(
            e.target_id.contains("getuser"),
            "HANDLES_ROUTE target should resolve to getUser, got: {}",
            e.target_id
        );
    }

    #[test]
    fn test_astro_file_produces_file_route_node_and_edge() {
        let builder = GraphBuilder::new();
        let result = crate::parser::ParseResult {
            file_path: "landing/src/pages/dashboard.astro".to_string(),
            language: crate::config::Language::Astro,
            elements: vec![make_element(
                "landing/src/pages/dashboard.astro",
                ElementKind::File,
            )],
            imports: vec![],
            calls: vec![],
        };
        let changes = builder.build(&result);
        let route_node = changes
            .nodes
            .iter()
            .find(|n| n.kind == "ROUTE")
            .expect("expected a ROUTE node for .astro file");
        assert_eq!(route_node.name, "GET /dashboard");
        let route_edge = changes
            .edges
            .iter()
            .find(|e| e.relation == EdgeRelation::HandlesRoute);
        assert!(route_edge.is_some(), "expected HANDLES_ROUTE edge");
    }

    #[test]
    fn test_astro_index_collapses_to_root() {
        let builder = GraphBuilder::new();
        let result = crate::parser::ParseResult {
            file_path: "src/pages/index.astro".to_string(),
            language: crate::config::Language::Astro,
            elements: vec![make_element("src/pages/index.astro", ElementKind::File)],
            imports: vec![],
            calls: vec![],
        };
        let changes = builder.build(&result);
        let route_node = changes.nodes.iter().find(|n| n.kind == "ROUTE").unwrap();
        assert_eq!(route_node.name, "GET /");
    }

    #[test]
    fn test_astro_dynamic_param_translates_to_colon() {
        let builder = GraphBuilder::new();
        let result = crate::parser::ParseResult {
            file_path: "src/pages/posts/[slug].astro".to_string(),
            language: crate::config::Language::Astro,
            elements: vec![make_element(
                "src/pages/posts/[slug].astro",
                ElementKind::File,
            )],
            imports: vec![],
            calls: vec![],
        };
        let changes = builder.build(&result);
        let route_node = changes.nodes.iter().find(|n| n.kind == "ROUTE").unwrap();
        assert_eq!(route_node.name, "GET /posts/:slug");
    }

    #[test]
    fn test_next_app_router_page_tsx_produces_route() {
        let builder = GraphBuilder::new();
        let result = crate::parser::ParseResult {
            file_path: "app/blog/[...slug]/page.tsx".to_string(),
            language: crate::config::Language::Tsx,
            elements: vec![make_element(
                "app/blog/[...slug]/page.tsx",
                ElementKind::File,
            )],
            imports: vec![],
            calls: vec![],
        };
        let changes = builder.build(&result);
        let route_node = changes
            .nodes
            .iter()
            .find(|n| n.kind == "ROUTE")
            .expect("expected a ROUTE node for Next.js page.tsx");
        assert_eq!(route_node.name, "GET /blog/*");
    }

    fn make_inheritance_element(name: &str, parent: &str, reference: &str) -> CodeElement {
        CodeElement {
            name: name.to_string(),
            kind: ElementKind::Type,
            start_line: 0,
            end_line: 5,
            parent: Some(parent.to_string()),
            references: vec![reference.to_string()],
            ..Default::default()
        }
    }

    fn make_parse_result(file: &str, elements: Vec<CodeElement>) -> crate::parser::ParseResult {
        crate::parser::ParseResult {
            file_path: file.to_string(),
            language: crate::config::Language::Python,
            elements,
            imports: vec![],
            calls: vec![],
        }
    }

    #[test]
    fn test_extends_marker_produces_extends_edge() {
        let builder = GraphBuilder::new();
        let result = make_parse_result(
            "test.py",
            vec![
                make_element("test.py", ElementKind::File),
                make_element("Dog", ElementKind::Class),
                make_inheritance_element("Dog::extends::Animal", "Dog", "Animal"),
            ],
        );
        let changes = builder.build(&result);
        let ext = changes
            .edges
            .iter()
            .find(|e| e.relation == EdgeRelation::Extends);
        assert!(
            ext.is_some(),
            "Expected an EXTENDS edge, got: {:?}",
            changes
                .edges
                .iter()
                .map(|e| format!("{:?}", e.relation))
                .collect::<Vec<_>>()
        );
        let e = ext.unwrap();
        assert_eq!(e.target_name.as_deref(), Some("Animal"));
    }

    #[test]
    fn test_implements_marker_produces_implements_edge() {
        let builder = GraphBuilder::new();
        let result = make_parse_result(
            "test.ts",
            vec![
                make_element("test.ts", ElementKind::File),
                make_element("Dog", ElementKind::Class),
                make_inheritance_element("Dog::implements::Runnable", "Dog", "Runnable"),
            ],
        );
        let changes = builder.build(&result);
        let imp = changes
            .edges
            .iter()
            .find(|e| e.relation == EdgeRelation::Implements);
        assert!(
            imp.is_some(),
            "Expected an IMPLEMENTS edge, got: {:?}",
            changes
                .edges
                .iter()
                .map(|e| format!("{:?}", e.relation))
                .collect::<Vec<_>>()
        );
        let e = imp.unwrap();
        assert_eq!(e.target_name.as_deref(), Some("Runnable"));
    }

    #[test]
    fn test_extends_and_implements_markers_both_present() {
        let builder = GraphBuilder::new();
        let result = make_parse_result(
            "test.java",
            vec![
                make_element("test.java", ElementKind::File),
                make_element("Dog", ElementKind::Class),
                make_inheritance_element("Dog::extends::Animal", "Dog", "Animal"),
                make_inheritance_element("Dog::implements::Runnable", "Dog", "Runnable"),
                make_inheritance_element("Dog::implements::Swimmer", "Dog", "Swimmer"),
            ],
        );
        let changes = builder.build(&result);
        let extends: Vec<_> = changes
            .edges
            .iter()
            .filter(|e| e.relation == EdgeRelation::Extends)
            .collect();
        let implements: Vec<_> = changes
            .edges
            .iter()
            .filter(|e| e.relation == EdgeRelation::Implements)
            .collect();
        assert_eq!(extends.len(), 1, "expected 1 EXTENDS edge");
        assert_eq!(implements.len(), 2, "expected 2 IMPLEMENTS edges");
        assert_eq!(extends[0].target_name.as_deref(), Some("Animal"));
        let impl_targets: Vec<_> = implements
            .iter()
            .map(|e| e.target_name.as_deref().unwrap_or(""))
            .collect();
        assert!(
            impl_targets.contains(&"Runnable"),
            "missing Runnable: {:?}",
            impl_targets
        );
        assert!(
            impl_targets.contains(&"Swimmer"),
            "missing Swimmer: {:?}",
            impl_targets
        );
    }

    #[test]
    fn test_rust_impl_marker_still_produces_implements_edge() {
        // Verify existing Rust ::impl:: convention still works after builder changes.
        let builder = GraphBuilder::new();
        let result = make_parse_result(
            "test.rs",
            vec![
                make_element("test.rs", ElementKind::File),
                make_element("MyStruct", ElementKind::Struct),
                make_inheritance_element("MyStruct::impl::Display", "MyStruct", "Display"),
            ],
        );
        let changes = builder.build(&result);
        let imp = changes
            .edges
            .iter()
            .find(|e| e.relation == EdgeRelation::Implements);
        assert!(
            imp.is_some(),
            "Rust ::impl:: should still produce IMPLEMENTS edge"
        );
        assert_eq!(imp.unwrap().target_name.as_deref(), Some("Display"));
    }

    #[test]
    fn test_go_struct_embedding_extends_source_id_uses_struct_prefix() {
        // Regression test: before this fix the EXTENDS edge source_id was built
        // with ElementKind::Class (producing `…_class_dog`) even though the
        // embedding node was indexed as ElementKind::Struct (`…_struct_dog`).
        // The builder must look up the parent's actual kind and use it.
        let builder = GraphBuilder::new();
        let result = make_parse_result(
            "animal/dog.go",
            vec![
                make_element("animal/dog.go", ElementKind::File),
                make_element("Dog", ElementKind::Struct),
                make_inheritance_element("Dog::extends::Animal", "Dog", "Animal"),
            ],
        );
        let changes = builder.build(&result);

        let ext = changes
            .edges
            .iter()
            .find(|e| e.relation == EdgeRelation::Extends)
            .expect("Expected an EXTENDS edge");

        // The Dog node ID — used as source — must have the struct_ prefix.
        let dog_node_id = builder.make_element_id("animal/dog.go", "Dog", ElementKind::Struct);
        assert_eq!(
            ext.source_id, dog_node_id,
            "EXTENDS source_id should use struct_ prefix, not class_. got: {}",
            ext.source_id
        );
        assert!(
            !ext.source_id.contains("_class_"),
            "source_id must not contain '_class_' for a Go struct: {}",
            ext.source_id
        );
        assert_eq!(ext.target_name.as_deref(), Some("Animal"));
    }

    #[test]
    fn test_csharp_service_extends_source_id_uses_service_prefix() {
        // Regression test for the C# framework-promotion bug: the C# parser
        // calls classify_csharp_class() and promotes classes whose names end in
        // "Service" to ElementKind::Service before the element is pushed.  The
        // graph builder must use the real kind (service_) when building the
        // source_id of EXTENDS/IMPLEMENTS edges, not hardcode class_.
        //
        // Reproduces the jellyfin pattern: 75 dangling EXTENDS/IMPLEMENTS edges
        // where source_id was class_<name> but the node was indexed as
        // service_<name> or controller_<name>.
        let builder = GraphBuilder::new();
        let result = make_parse_result(
            "Services/DtoService.cs",
            vec![
                make_element("Services/DtoService.cs", ElementKind::File),
                // Parser promotes this class to Service because name ends with "Service"
                make_element("DtoService", ElementKind::Service),
                make_inheritance_element(
                    "DtoService::extends::BaseService",
                    "DtoService",
                    "BaseService",
                ),
                make_inheritance_element(
                    "DtoService::implements::IDtoService",
                    "DtoService",
                    "IDtoService",
                ),
            ],
        );
        let changes = builder.build(&result);

        let ext = changes
            .edges
            .iter()
            .find(|e| e.relation == EdgeRelation::Extends)
            .expect("Expected an EXTENDS edge for DtoService");
        let imp = changes
            .edges
            .iter()
            .find(|e| e.relation == EdgeRelation::Implements)
            .expect("Expected an IMPLEMENTS edge for DtoService");

        // The canonical node_id for DtoService uses service_ prefix.
        let service_node_id =
            builder.make_element_id("Services/DtoService.cs", "DtoService", ElementKind::Service);
        assert_eq!(
            ext.source_id, service_node_id,
            "EXTENDS source_id must match the service_ node_id, not class_. got: {}",
            ext.source_id,
        );
        assert_eq!(
            imp.source_id, service_node_id,
            "IMPLEMENTS source_id must match the service_ node_id, not class_. got: {}",
            imp.source_id,
        );
        assert!(
            !ext.source_id.contains("_class_"),
            "EXTENDS source_id must not contain '_class_' for a promoted service: {}",
            ext.source_id,
        );
    }

    #[test]
    fn test_csharp_controller_extends_source_id_uses_controller_prefix() {
        // Same regression test as above, but for the Controller promotion path.
        let builder = GraphBuilder::new();
        let result = make_parse_result(
            "Controllers/WeatherController.cs",
            vec![
                make_element("Controllers/WeatherController.cs", ElementKind::File),
                // Parser promotes this class to Controller because name ends with "Controller"
                make_element("WeatherController", ElementKind::Controller),
                make_inheritance_element(
                    "WeatherController::extends::ControllerBase",
                    "WeatherController",
                    "ControllerBase",
                ),
                make_inheritance_element(
                    "WeatherController::implements::IWeatherService",
                    "WeatherController",
                    "IWeatherService",
                ),
            ],
        );
        let changes = builder.build(&result);

        let ext = changes
            .edges
            .iter()
            .find(|e| e.relation == EdgeRelation::Extends)
            .expect("Expected an EXTENDS edge for WeatherController");
        let imp = changes
            .edges
            .iter()
            .find(|e| e.relation == EdgeRelation::Implements)
            .expect("Expected an IMPLEMENTS edge for WeatherController");

        let controller_node_id = builder.make_element_id(
            "Controllers/WeatherController.cs",
            "WeatherController",
            ElementKind::Controller,
        );
        assert_eq!(
            ext.source_id, controller_node_id,
            "EXTENDS source_id must match the controller_ node_id, not class_. got: {}",
            ext.source_id,
        );
        assert_eq!(
            imp.source_id, controller_node_id,
            "IMPLEMENTS source_id must match the controller_ node_id, not class_. got: {}",
            imp.source_id,
        );
        assert!(
            !ext.source_id.contains("_class_"),
            "EXTENDS source_id must not contain '_class_' for a promoted controller: {}",
            ext.source_id,
        );
    }
}
